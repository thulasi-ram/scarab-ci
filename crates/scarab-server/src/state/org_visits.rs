//! Who opened an org: a person signed in through the browser who reads the
//! org's repositories, a repository's Runs or a Run is recorded for the
//! org's admins, who list the people among them that hold no role
//! (`GET /v1/orgs/{org}/visitors`). Opening an org grants nothing.
//!
//! The page that polls a Run asks every second or so, so each replica tries
//! a person and org at most once every [`ORG_VISIT_WINDOW_MS`] and answers
//! every other request from memory without touching the store.
//!
//! The org comes from the URL, so any name can arrive. Each replica keeps
//! the server's org list, read at most once every [`KNOWN_ORGS_TTL_MS`], and
//! a name not on it is dropped before anything is held for it: what the
//! replica holds is bounded by people times real orgs.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use scarab_forge::ForgeConnectionStore;
use scarab_identity::Role;

use crate::auth::Caller;
use crate::state::AppState;

/// How long a replica waits before it tries again to record the same person
/// opening the same org: 15 minutes, so a listed time can be up to 15
/// minutes early.
pub(crate) const ORG_VISIT_WINDOW_MS: i64 = 15 * 60 * 1000;

/// How long reading the org list, or the visit's write, may take before the
/// request goes on without it: a slow store must not hold up the page.
const ORG_VISIT_STORE_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a replica answers from its copy of the server's org list before
/// it reads the list again: 60 seconds, so an org added since is recorded
/// up to a minute late.
const KNOWN_ORGS_TTL_MS: i64 = 60 * 1000;

/// When this replica last tried to record each (Principal id, org), in
/// milliseconds, and its copy of the server's org list. Entries older than
/// the window are dropped whenever one is added, so the map holds only the
/// pairs tried in the last 15 minutes, and only for orgs on the list.
#[derive(Default)]
pub(crate) struct OrgVisits {
    noted: Mutex<HashMap<(String, String), i64>>,
    known: RwLock<KnownOrgs>,
}

/// The server's org list as last read, and when a read last began (`None`
/// until the first).
#[derive(Default)]
struct KnownOrgs {
    names: Arc<HashSet<String>>,
    read_at: Option<i64>,
}

impl OrgVisits {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(String, String), i64>> {
        self.noted.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Take the pair's turn at `now_ms`: `true` when no request took it in
    /// the window before, and then it is taken, under one lock, so of two
    /// requests at once only one goes on. Drops every entry past the window.
    fn claim(&self, key: (String, String), now_ms: i64) -> bool {
        let mut noted = self.lock();
        if noted
            .get(&key)
            .is_some_and(|at| now_ms - at < ORG_VISIT_WINDOW_MS)
        {
            return false;
        }
        noted.retain(|_, at| now_ms - *at < ORG_VISIT_WINDOW_MS);
        noted.insert(key, now_ms);
        true
    }

    /// Whether `org`, spelled exactly, is on the server's org list as this
    /// replica read it at most [`KNOWN_ORGS_TTL_MS`] before `now_ms`.
    ///
    /// The request that finds the copy stale reads the list (`read`, for at
    /// most 2 seconds) and answers from what it read; it marks the read
    /// begun first, so of the requests in that window only it reads. Every
    /// other request answers at once from the copy it finds, so before the
    /// first read finishes every org is unknown, and a visit then is
    /// recorded on a later one. No lock is held while the list is read. A
    /// failed or slow read is logged and keeps the old copy until the next
    /// window, so a failing store is not asked on every request.
    async fn is_known<E: std::fmt::Display>(
        &self,
        org: &str,
        now_ms: i64,
        read: impl std::future::Future<Output = Result<Vec<String>, E>>,
    ) -> bool {
        let names = {
            let mut known = self.known.write().unwrap_or_else(|e| e.into_inner());
            let stale = known
                .read_at
                .is_none_or(|at| now_ms - at >= KNOWN_ORGS_TTL_MS);
            if !stale {
                return known.names.contains(org);
            }
            known.read_at = Some(now_ms);
            known.names.clone()
        };
        let names = match tokio::time::timeout(ORG_VISIT_STORE_TIMEOUT, read).await {
            Ok(Ok(read)) => {
                let read = Arc::new(read.into_iter().collect::<HashSet<_>>());
                self.known.write().unwrap_or_else(|e| e.into_inner()).names = read.clone();
                read
            }
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "listing orgs to record visits");
                names
            }
            Err(_) => {
                tracing::warn!("listing orgs to record visits took over 2 seconds");
                names
            }
        };
        names.contains(org)
    }

    /// The turn to record `subject` opening `org` at `now_ms`: the pair, when
    /// `org` is a known org and the pair was not tried in the window before.
    /// An unknown org takes nothing.
    async fn take_turn(
        &self,
        connections: &dyn ForgeConnectionStore,
        subject: &str,
        org: &str,
        now_ms: i64,
    ) -> Option<(String, String)> {
        if !self.is_known(org, now_ms, connections.list_orgs()).await {
            return None;
        }
        let key = (subject.to_string(), org.to_string());
        self.claim(key.clone(), now_ms).then_some(key)
    }

    /// Give back the turn taken at `at_ms`, so the next request tries
    /// again; a turn taken since is kept.
    fn release(&self, key: &(String, String), at_ms: i64) {
        let mut noted = self.lock();
        if noted.get(key) == Some(&at_ms) {
            noted.remove(key);
        }
    }
}

impl AppState {
    /// Record that `caller` opened `org`, when the caller is a person in a
    /// browser session whose server-wide role is at most Viewer (everyone
    /// who signs in is a Viewer; a configured owner is not listed) and `org`
    /// is an org this server knows, spelled exactly. A token, a Bearer
    /// session or the dev-insecure caller records nothing.
    ///
    /// An org not on this replica's copy of the server's org list (read at
    /// most once a minute) is dropped first. Each (person, known org) is
    /// tried at most once every 15 minutes on this replica. A failed or slow
    /// write (over 2 seconds) is logged and gives the turn back, so a later
    /// request tries again; the request goes on either way.
    pub(crate) async fn note_org_visit(&self, caller: &Caller, org: &str) {
        if !caller.is_browser_session() || caller.principal.roles.iter().any(|r| *r > Role::Viewer)
        {
            return;
        }
        let (Some(identities), Some(connections)) =
            (self.identities.as_deref(), self.connections.as_deref())
        else {
            return;
        };
        let now_ms = self.clock.now().await.0;
        let Some(key) = self
            .org_visits
            .take_turn(connections, &caller.principal.subject, org, now_ms)
            .await
        else {
            return;
        };
        let write = identities.record_org_visit(org, &caller.principal.subject, now_ms);
        match tokio::time::timeout(ORG_VISIT_STORE_TIMEOUT, write).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, org, "recording an org visit");
                self.org_visits.release(&key, now_ms);
            }
            Err(_) => {
                tracing::warn!(org, "recording an org visit took over 2 seconds");
                self.org_visits.release(&key, now_ms);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_testkit::InMemoryDb;

    /// A thousand org names the server does not know take nothing: the
    /// pairs held stay at zero. An org added later is taken once the
    /// replica's copy of the list is a minute old, not before.
    /// Kills: a throttle that holds a pair before it checks the org (a
    /// session looping over random names grows the map), and a list copy
    /// that is never read again.
    #[tokio::test]
    async fn unknown_orgs_take_nothing_and_a_new_org_counts_after_a_minute() {
        let db = InMemoryDb::new();
        db.record_org("acme").await.unwrap();
        let visits = OrgVisits::default();

        for i in 0..1000 {
            let org = format!("org-{i}");
            assert_eq!(visits.take_turn(&db, "ada", &org, 1_000).await, None);
        }
        assert_eq!(visits.take_turn(&db, "ada", "ACME", 1_000).await, None);
        assert_eq!(visits.lock().len(), 0);

        db.record_org("initech").await.unwrap();
        assert_eq!(
            visits
                .take_turn(&db, "ada", "initech", 1_000 + KNOWN_ORGS_TTL_MS - 1)
                .await,
            None
        );
        assert_eq!(
            visits
                .take_turn(&db, "ada", "initech", 1_000 + KNOWN_ORGS_TTL_MS)
                .await,
            Some(("ada".to_string(), "initech".to_string()))
        );
        assert!(visits
            .take_turn(&db, "ada", "acme", 1_000 + KNOWN_ORGS_TTL_MS)
            .await
            .is_some());
        assert_eq!(visits.lock().len(), 2);
    }

    /// A request that must not read the org list.
    async fn no_read() -> Result<Vec<String>, String> {
        panic!("read the org list again")
    }

    /// While one request reads the org list, another in the same window
    /// answers at once from the copy it finds, without reading: before the
    /// first read, every org is unknown. The reader answers from what it
    /// read, and so does every request after it.
    /// Kills: a lock held across the read, which queues every page request
    /// behind it, and a refresh that more than one request starts.
    #[tokio::test]
    async fn a_read_in_flight_holds_up_no_other_request() {
        let visits = OrgVisits::default();
        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
        let first = visits.is_known("acme", 1_000, async { Ok::<_, String>(rx.await.unwrap()) });
        futures::pin_mut!(first);
        assert!(
            futures::poll!(&mut first).is_pending(),
            "the read is in flight"
        );

        assert!(!visits.is_known("acme", 1_001, no_read()).await);

        tx.send(vec!["acme".into()]).unwrap();
        assert!(first.await);
        assert!(visits.is_known("acme", 1_002, no_read()).await);
    }
}
