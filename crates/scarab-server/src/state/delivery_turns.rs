//! The turns webhook deliveries take (git-bug 23e3a09, red team G2 M2 and
//! B4): how many run at once on this replica, how the registered GitHub
//! Apps' deliveries share them, and how the shutdown path waits for them.
//! Which try of a delivery runs is decided by the database, on every
//! replica (the try lease, ADR-0083 §7).
//!
//! ```text
//!   server pool (64) ─── every delivery takes one
//!     └─ registered Apps' share (16) ─── a registered App's delivery also takes one
//!          └─ per Org (4) ─── and one of its App's Org
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::base::error::ApiError;

/// How many webhook deliveries run at once (git-bug 23e3a09): each one holds
/// a turn from the moment before its id is recorded until its task ends.
pub const WEBHOOK_DELIVERY_SLOTS: u32 = 64;

/// How long a delivery waits for a turn before it is answered 503 with
/// nothing recorded: GitHub's delivery timeout.
pub const WEBHOOK_DELIVERY_SLOT_WAIT: Duration = Duration::from_secs(10);

/// How many of the [`WEBHOOK_DELIVERY_SLOTS`] turns deliveries of registered
/// GitHub Apps hold at once: whoever holds a registered App's key can sign
/// deliveries for it, so the server App's and Forgejo's deliveries keep the
/// rest.
pub const REGISTERED_APP_DELIVERY_SLOTS: u32 = 16;

/// How many of the [`REGISTERED_APP_DELIVERY_SLOTS`] the deliveries of one
/// Org's Apps hold at once, however many Apps the Org registered, so one
/// Org cannot keep another's out.
pub const DELIVERY_SLOTS_PER_ORG: u32 = 4;

/// Orgs whose turns are tracked at most; past it the idle ones are dropped.
const TRACKED_ORGS: usize = 1024;

/// Permits, and how long a delivery waits for one.
#[derive(Clone)]
struct Pool {
    permits: Arc<Semaphore>,
    count: u32,
    wait: Duration,
}

impl Pool {
    fn new(count: u32, wait: Duration) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(count as usize)),
            count,
            wait,
        }
    }

    /// One permit, waited for at most the pool's wait; else 503 with `busy`.
    async fn take(&self, busy: impl FnOnce() -> String) -> Result<OwnedSemaphorePermit, ApiError> {
        match tokio::time::timeout(self.wait, self.permits.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            Ok(Err(_)) | Err(_) => Err(ApiError::Unavailable(busy())),
        }
    }
}

/// The turns one delivery holds, given back together when its task ends.
pub(crate) struct Turn {
    _permits: Vec<OwnedSemaphorePermit>,
}

/// The turns webhook deliveries take on this replica.
#[derive(Clone)]
pub(crate) struct DeliveryTurns {
    server: Pool,
    apps: Pool,
    per_org: u32,
    orgs: Arc<Mutex<HashMap<String, Arc<Semaphore>>>>,
}

impl Default for DeliveryTurns {
    fn default() -> Self {
        Self {
            server: Pool::new(WEBHOOK_DELIVERY_SLOTS, WEBHOOK_DELIVERY_SLOT_WAIT),
            apps: Pool::new(REGISTERED_APP_DELIVERY_SLOTS, WEBHOOK_DELIVERY_SLOT_WAIT),
            per_org: DELIVERY_SLOTS_PER_ORG,
            orgs: Default::default(),
        }
    }
}

impl DeliveryTurns {
    /// `count` deliveries at once, each waiting at most `wait` for a turn.
    pub(crate) fn with_server(mut self, count: u32, wait: Duration) -> Self {
        self.server = Pool::new(count, wait);
        self
    }

    /// Registered Apps' deliveries hold at most `count` turns at once, one
    /// Org's at most `per_org`, each waiting at most `wait` for one.
    pub(crate) fn with_app_share(mut self, count: u32, per_org: u32, wait: Duration) -> Self {
        self.apps = Pool::new(count, wait);
        self.per_org = per_org;
        self.orgs = Default::default();
        self
    }

    fn org_permits(&self, org: &str) -> Arc<Semaphore> {
        let mut orgs = self.orgs.lock().unwrap_or_else(|e| e.into_inner());
        if orgs.len() >= TRACKED_ORGS && !orgs.contains_key(org) {
            // A held turn keeps its semaphore alive: only idle ones go.
            orgs.retain(|_, s| Arc::strong_count(s) > 1);
        }
        orgs.entry(org.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.per_org as usize)))
            .clone()
    }

    /// A turn for one delivery, taken before its id is recorded. Waits at
    /// most [`WEBHOOK_DELIVERY_SLOT_WAIT`], then answers 503 with nothing
    /// recorded, so the forge's redelivery is processed. A sender that goes
    /// away while this waits has recorded nothing either.
    pub(crate) async fn server(&self) -> Result<Turn, ApiError> {
        let server = self
            .server
            .take(|| "too many webhook deliveries are running; redeliver later".into())
            .await?;
        Ok(Turn {
            _permits: vec![server],
        })
    }

    /// A turn for a delivery of a registered App that serves `org`: one of
    /// the Org's, one of the registered Apps' share, then one of the
    /// server's. 503 when one cannot be had in time, with nothing recorded.
    pub(crate) async fn app(&self, org: &str) -> Result<Turn, ApiError> {
        let busy = || {
            format!("too many deliveries of org `{org}`'s GitHub Apps are running; redeliver later")
        };
        let org_turn =
            match tokio::time::timeout(self.apps.wait, self.org_permits(org).acquire_owned()).await
            {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) | Err(_) => return Err(ApiError::Unavailable(busy())),
            };
        let share = self
            .apps
            .take(|| {
                "too many deliveries of registered GitHub Apps are running; redeliver later".into()
            })
            .await?;
        let mut turn = self.server().await?;
        turn._permits.extend([org_turn, share]);
        Ok(turn)
    }

    /// Wait, at most `wait`, for every delivery's turn to be given back, and
    /// return how many were still held when the wait ended.
    pub(crate) async fn drain(&self, wait: Duration) -> usize {
        let all = self.server.permits.acquire_many(self.server.count);
        match tokio::time::timeout(wait, all).await {
            Ok(_) => 0,
            Err(_) => {
                (self.server.count as usize).saturating_sub(self.server.permits.available_permits())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Apps of one Org that hold all its turns keep no other Org's App
    /// out, and take no more of the share (red team B4). An Org's two Apps
    /// draw on one cap: the turn is the Org's, not the App's.
    #[tokio::test]
    async fn one_org_holds_at_most_its_own_turns() {
        let turns = DeliveryTurns::default()
            .with_server(64, Duration::ZERO)
            .with_app_share(16, 2, Duration::ZERO);
        let first_app = turns.app("acme").await.ok().expect("acme's first turn");
        let second_app = turns.app("acme").await.ok().expect("acme's second turn");
        assert!(matches!(
            turns.app("acme").await,
            Err(ApiError::Unavailable(why)) if why.contains("`acme`")
        ));
        let _other = turns
            .app("globex")
            .await
            .ok()
            .expect("globex is not kept out");
        assert_eq!(turns.apps.permits.available_permits(), 13);
        assert_eq!(turns.server.permits.available_permits(), 61);
        drop((first_app, second_app));
        let _again = turns.app("acme").await.ok().expect("acme's turn is back");
    }
}
