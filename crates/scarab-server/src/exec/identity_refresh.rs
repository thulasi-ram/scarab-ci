//! Renewing the cloud identity credentials of running Steps (ADR-0090).
//!
//! A token lives 10 minutes, a `certificate` identity's credential document
//! as long as its cloud says; a Step may run for hours. While an Attempt
//! runs, the credential of each identity it holds is replaced at half its
//! remaining life ([`next_refresh_in_ms`]) through
//! [`Executor::refresh_identity_tokens`], which passes the same layers a
//! launch does: the launch decorator decides each identity again and signs
//! a new token or runs a new exchange with the plugin, the ledger layer
//! records it, and the backend replaces the Pod's identity Secret (never
//! creating it).
//!
//! # Which Attempts
//!
//! Read from durable state every pass, never from memory, so a restarted
//! server resumes: every Running Attempt of a Running Step whose stored
//! spec asks for identities and whose launch landed (it has a handle).
//! Which identities the unit holds a token for is read from its value
//! ledger by the launch decorator. A stored spec never changes, so an Attempt
//! whose spec asks for no identity is remembered while it runs and its spec is
//! read once per replica, not on every pass.
//!
//! # The first refresh
//!
//! A replica that knows nothing of an Attempt reads, once, when the
//! credentials its launch recorded in the unit's value ledger expire, and
//! counts the first refresh from the Attempt's start at half that life
//! ([`next_refresh_in_ms`]): a credential document shorter than a token is
//! renewed in time, one longer is renewed no later than the bound. A ledger
//! that records none yet (the launch has not landed) gives a token's
//! [`REFRESH_EVERY_MS`], and is read again next pass.
//!
//! # One replica per Attempt
//!
//! An Attempt's refresh is owned by one lease, `identity-refresh:<run>:
//! <step>:<attempt>`, taken only when a refresh is due and renewed by each
//! refresh. Its TTL ([`LEASE_TTL_MS`]) is longer than the refresh interval
//! and shorter than a token's life less a pass, so a holder that stops is
//! replaced by a peer, at a new term, before the last token it wrote
//! expires; the peer does not know when the holder last refreshed, and
//! refreshes at once. The write to the cluster cannot join a Postgres
//! transaction, so the term does not fence it: a holder paused past its TTL
//! may write once more after a peer took over. Both tokens are valid and
//! both are in the ledger before they are written, so the overlap costs a
//! token, not a leak.
//!
//! # One task per Attempt
//!
//! Each pass refreshes each Attempt in a task of its own, at most
//! [`MAX_CONCURRENT_REFRESHES`] at once, and waits for them all. A plugin
//! that does not answer holds one of those tasks for at most
//! [`REFRESH_EXCHANGE_TIMEOUT`](crate::exec::step_credential::REFRESH_EXCHANGE_TIMEOUT)
//! per identity, while the other Attempts' refreshes go on.
//!
//! # A Run of a newer server
//!
//! A Run whose IR version this server does not know may hold a condition on
//! its identities that this server cannot read. It renews nothing for it, as
//! it launches nothing of it, and takes no lease, so a replica that knows the
//! version renews it. The version is read once per Attempt and replica.
//!
//! # Failures
//!
//! A refresh that writes nothing is retried [`RETRY_AFTER_MS`] after it
//! ends, so one that took long is not due again at once. The
//! first failure of a run of them is recorded on the Run's event log with
//! the time the tokens the Step holds expire, as a `Raw` entry with a
//! `note` (the activity log shows it as a warning on the Step), and with what
//! the broker saw of the cloud's answer when a plugin's exchange gave no
//! credential; the error itself is only logged, as a store's error may say
//! more than a Run's viewers may read.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scarab_cloud_identity::signing::TOKEN_LIFETIME_SECS;
use scarab_engine::ports::IdentityRefresh;
use scarab_engine::{
    Attempt, AttemptOutcome, Clock, Db, DbError, EventKind, EventPayload, Executor, StepRun,
    StepSpec, StepStatus, Timestamp,
};

use crate::logs::LogService;

/// How long after a token is written the next one is: half its life. Also
/// when an Attempt's first refresh is due, counted from its start, when
/// its value ledger records no credential yet.
pub const REFRESH_EVERY_MS: i64 = TOKEN_LIFETIME_SECS * 1000 / 2;

/// The shortest time between two refreshes of one Attempt.
pub const MIN_REFRESH_EVERY_MS: i64 = 60_000;

/// The longest time between two refreshes of one Attempt: within its
/// lease's TTL less two passes, so the holder renews the lease before a
/// peer may take it.
pub const MAX_REFRESH_EVERY_MS: i64 = LEASE_TTL_MS - 2 * (PASS_EVERY.as_secs() as i64) * 1000;

/// How long after a refresh at `now` (unix ms) that wrote credentials of
/// which the first expires at `expires_at` (unix seconds) the next one is
/// due: half their remaining life, at least [`MIN_REFRESH_EVERY_MS`] and at
/// most [`MAX_REFRESH_EVERY_MS`]. A token's is [`REFRESH_EVERY_MS`].
pub fn next_refresh_in_ms(now: i64, expires_at: i64) -> i64 {
    ((expires_at.saturating_mul(1000) - now) / 2).clamp(MIN_REFRESH_EVERY_MS, MAX_REFRESH_EVERY_MS)
}

/// How long after a refresh that wrote nothing the next try is.
pub const RETRY_AFTER_MS: i64 = 60_000;

/// How often the refresher looks for refreshes that are due.
pub const PASS_EVERY: Duration = Duration::from_secs(15);

/// How many Attempts one pass refreshes at once. Each refresh makes at most
/// one plugin exchange per identity (bounded by
/// [`REFRESH_EXCHANGE_TIMEOUT`](crate::exec::step_credential::REFRESH_EXCHANGE_TIMEOUT))
/// and one Secret write to the cluster. Eight keeps a burst of due
/// refreshes from loading the cluster's API server and the plugins, and
/// leaves room for other Attempts while a few wait on a plugin that does
/// not answer. With every slot held by such Attempts, a pass still gets
/// through eight of them per timeout; a token has five minutes left when
/// its refresh is due.
pub const MAX_CONCURRENT_REFRESHES: usize = 8;

/// The TTL of an Attempt's refresh lease: more than [`REFRESH_EVERY_MS`],
/// so a live holder keeps it, and less than a token's life less the
/// refresh interval and a pass, so a peer replaces a stopped holder before
/// its last token expires.
pub const LEASE_TTL_MS: i64 = 7 * 60_000;

const _: () = assert!(LEASE_TTL_MS > REFRESH_EVERY_MS);
const _: () = assert!(
    REFRESH_EVERY_MS + LEASE_TTL_MS + 2 * (PASS_EVERY.as_secs() as i64) * 1000
        < 2 * TOKEN_LIFETIME_SECS * 1000
);

/// The `event` of the Run event log entry a failed refresh writes.
pub const IDENTITY_REFRESH_FAILED: &str = "CloudIdentityRefreshFailed";

/// The schema version stamped on appended events, matching the engine's.
const EVENT_VERSION: u32 = 1;

/// One Attempt: `(run, step, attempt)`.
type Fence = (String, String, String);

/// What this replica knows of one Attempt's refresh. A cache: lost on a
/// restart, rebuilt from the Attempt's start and its lease.
#[derive(Debug, Clone, Default)]
struct Known {
    /// When the next refresh is due, or the lease may be free again (unix
    /// ms).
    next_at: i64,
    /// When the tokens this replica last wrote expire (unix seconds).
    expires_at: Option<i64>,
    /// The refreshes since the last one that wrote have all failed, and the
    /// first is recorded.
    failing: bool,
    /// Nothing more is refreshed for this Attempt: its spec asks for no
    /// identity, its identities are all withheld, its Secret is gone, or
    /// this server does not know its Run's IR version.
    stopped: bool,
    /// Its Run's IR version is one this server knows.
    version_known: bool,
}

/// Renews the cloud identity tokens of running Steps. See the module docs.
pub struct IdentityRefresher {
    executor: Arc<dyn Executor>,
    db: Arc<dyn Db>,
    logs: Arc<LogService>,
    clock: Arc<dyn Clock>,
    owner: String,
    known: Mutex<HashMap<Fence, Known>>,
}

impl IdentityRefresher {
    pub fn new(
        executor: Arc<dyn Executor>,
        db: Arc<dyn Db>,
        logs: Arc<LogService>,
        clock: Arc<dyn Clock>,
        owner: String,
    ) -> Self {
        Self {
            executor,
            db,
            logs,
            clock,
            owner,
            known: Mutex::new(HashMap::new()),
        }
    }

    /// Refresh every Attempt whose refresh is due, each in a task of its
    /// own, at most [`MAX_CONCURRENT_REFRESHES`] at once, and forget the
    /// Attempts that no longer run. Returns once every refresh it started
    /// has ended. A store error while listing the Attempts ends the pass;
    /// an error of one Attempt is logged and the others go on.
    pub async fn pass(self: &Arc<Self>) -> Result<(), DbError> {
        let runs = self.db.active_runs().await?;
        let steps = self.db.steps_of_runs(&runs).await?;
        let mut live = HashSet::new();
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REFRESHES));
        let mut tasks = tokio::task::JoinSet::new();
        for step in steps.into_values().flatten() {
            if step.status != StepStatus::Running {
                continue;
            }
            let Some(attempt) = step
                .current_attempt()
                .filter(|a| a.outcome == AttemptOutcome::Running)
                .cloned()
            else {
                continue;
            };
            let fence = (
                step.run.0.clone(),
                step.step.0.clone(),
                attempt.id.0.clone(),
            );
            live.insert(fence.clone());
            let stopped = self
                .known
                .lock()
                .unwrap()
                .get(&fence)
                .is_some_and(|k| k.stopped);
            if stopped {
                continue;
            }
            let Some(spec) = self.db.step_spec(&step.run, &step.step).await? else {
                continue;
            };
            if spec.identities.is_empty() {
                self.known.lock().unwrap().insert(
                    fence,
                    Known {
                        stopped: true,
                        ..Known::default()
                    },
                );
                continue;
            }
            let this = self.clone();
            let slots = slots.clone();
            tasks.spawn(async move {
                // Never closed, so the permit always comes.
                let _slot = slots.acquire_owned().await;
                if let Err(e) = this.refresh_one(&step, attempt, &spec, fence).await {
                    tracing::warn!(
                        run = %step.run.0, step = %step.step.0, error = %e,
                        "cloud identity refresh: the store failed; tried again next pass"
                    );
                }
            });
        }
        while let Some(ended) = tasks.join_next().await {
            if let Err(e) = ended {
                tracing::warn!(error = %e, "cloud identity refresh: a refresh task ended early; tried again next pass");
            }
        }
        self.known.lock().unwrap().retain(|f, _| live.contains(f));
        Ok(())
    }

    /// Refresh one Attempt if it is due and this replica holds its lease.
    async fn refresh_one(
        &self,
        step: &StepRun,
        attempt: Attempt,
        spec: &StepSpec,
        fence: Fence,
    ) -> Result<(), DbError> {
        let now = self.clock.now().await.0;
        let mut known = self.known.lock().unwrap().get(&fence).cloned();
        if known.is_none() {
            known = self.first_refresh(step, &attempt, &fence).await;
        }
        let due_at = known
            .as_ref()
            .map_or(attempt.started_at.0 + REFRESH_EVERY_MS, |k| k.next_at);
        if known.as_ref().is_some_and(|k| k.stopped) || now < due_at {
            return Ok(());
        }
        // The launch has not landed: nothing to replace yet.
        if self
            .db
            .attempt_handle(&step.run, &step.step, &attempt.id)
            .await?
            .is_none()
        {
            return Ok(());
        }
        if !known.as_ref().is_some_and(|k| k.version_known) {
            let ir = self.db.run_ir(&step.run).await?;
            if let Err(why) = scarab_engine::render::known_ir_version(ir.as_ref()) {
                tracing::warn!(
                    run = %step.run.0, step = %step.step.0, attempt = %attempt.id.0,
                    "cloud identity refresh: {why}; this server does not renew its identities"
                );
                self.known.lock().unwrap().insert(
                    fence,
                    Known {
                        stopped: true,
                        ..Known::default()
                    },
                );
                return Ok(());
            }
        }
        let resource = format!("identity-refresh:{}:{}:{}", fence.0, fence.1, fence.2);
        let lease = self.db.lease(&resource, &self.owner, LEASE_TTL_MS).await?;
        if lease.held_by(&resource, &self.owner).is_none() {
            // A peer refreshes it: look again once its lease may be free
            // (no later than a TTL from now, whatever the store says).
            self.known.lock().unwrap().insert(
                fence,
                Known {
                    next_at: lease.expires_at.0.clamp(now, now + LEASE_TTL_MS),
                    version_known: true,
                    ..Known::default()
                },
            );
            return Ok(());
        }
        let mut known = known.unwrap_or_default();
        known.version_known = true;
        let fenced = StepRun {
            attempts: vec![attempt.clone()],
            ..step.clone()
        };
        let outcome = self.executor.refresh_identity_tokens(&fenced, spec).await;
        // A refresh may take as long as a plugin's exchange: a retry counts
        // from when this one ended. The next refresh after a success counts
        // from `now`, read before the lease was taken, so it is due within
        // [`MAX_REFRESH_EVERY_MS`] of the lease's start and the holder
        // renews the lease before its TTL lets a peer take it.
        let ended = self.clock.now().await.0;
        match outcome {
            Ok(IdentityRefresh::Replaced { expires_at }) => {
                known.next_at = now + next_refresh_in_ms(now, expires_at);
                known.expires_at = Some(expires_at);
                known.failing = false;
            }
            Ok(IdentityRefresh::Stopped) | Ok(IdentityRefresh::Gone) => {
                known.stopped = true;
            }
            Ok(IdentityRefresh::Failed {
                error,
                reason,
                expires_at,
            }) => {
                // What this replica wrote is exact; the ledger's expiry may
                // name a token an earlier failed refresh recorded and never
                // wrote.
                let expires_at = known.expires_at.or(expires_at);
                let why = (error.as_str(), reason.as_deref());
                self.failed(&fenced, &attempt, &mut known, why, expires_at, ended)
                    .await?;
            }
            Err(e) => {
                let expires_at = known.expires_at;
                self.failed(
                    &fenced,
                    &attempt,
                    &mut known,
                    (&e.to_string(), None),
                    expires_at,
                    ended,
                )
                .await?;
            }
        }
        self.known.lock().unwrap().insert(fence, known);
        Ok(())
    }

    /// When `attempt`'s first refresh is due, from the expiry of the
    /// credentials its launch recorded in the unit's value ledger, cached
    /// for `fence`. `None`, cached nowhere, when the ledger records none yet
    /// or cannot be read: the caller falls back to [`REFRESH_EVERY_MS`] from
    /// the Attempt's start and this is asked again next pass.
    async fn first_refresh(
        &self,
        step: &StepRun,
        attempt: &Attempt,
        fence: &Fence,
    ) -> Option<Known> {
        let unit = scarab_engine::LogStreamId::new(&step.run, &step.step, &attempt.id);
        let held = match self.logs.held_identity_tokens(&unit).await {
            Ok(held) => held,
            Err(e) => {
                tracing::warn!(
                    run = %step.run.0, step = %step.step.0, attempt = %attempt.id.0, error = %e,
                    "cloud identity refresh: the unit's value ledger could not be read; \
                     the first refresh is counted as a token's"
                );
                return None;
            }
        };
        let expires_at = held.iter().map(|h| h.identity.expires_at).min()?;
        let start = attempt.started_at.0;
        let known = Known {
            next_at: start + next_refresh_in_ms(start, expires_at),
            ..Known::default()
        };
        self.known
            .lock()
            .unwrap()
            .insert(fence.clone(), known.clone());
        Some(known)
    }

    /// Note a refresh of `step`'s `attempt` that wrote nothing: logged, and
    /// recorded on the Run's event log at the first of a run of failures,
    /// with `expires_at`, when the tokens the Step holds expire (unix
    /// seconds) if known, and `reason`, what the Run's viewers may read of
    /// why. `error` is logged only. The next try is after [`RETRY_AFTER_MS`].
    async fn failed(
        &self,
        step: &StepRun,
        attempt: &Attempt,
        known: &mut Known,
        (error, reason): (&str, Option<&str>),
        expires_at: Option<i64>,
        now: i64,
    ) -> Result<(), DbError> {
        tracing::warn!(
            run = %step.run.0, step = %step.step.0, attempt = %attempt.id.0,
            expires_at = ?expires_at, error = %error,
            "cloud identity refresh failed; tried again shortly"
        );
        known.next_at = now + RETRY_AFTER_MS;
        if known.failing {
            return Ok(());
        }
        let when = expires_at
            .and_then(crate::exec::cloud_identity::expiry_words)
            .unwrap_or_else(|| "within 10 minutes of the last renewal".to_string());
        let reason = reason.map(|r| format!(". Reason: {r}")).unwrap_or_default();
        self.db
            .append_event(&EventKind {
                version: EVENT_VERSION,
                run: step.run.clone(),
                kind: EventPayload::Raw(serde_json::json!({
                    "event": IDENTITY_REFRESH_FAILED,
                    "step": step.step.0,
                    "attempt": attempt.id.0,
                    "expires_at": expires_at,
                    "note": format!(
                        "the tokens of this step's cloud identities could not be renewed; \
                         Scarab tries again every minute, and the ones the step holds expire \
                         {when}{reason}"
                    ),
                })),
                at: Timestamp(now),
            })
            .await?;
        known.failing = true;
        Ok(())
    }
}

const _: () = assert!(MIN_REFRESH_EVERY_MS <= REFRESH_EVERY_MS);
const _: () = assert!(REFRESH_EVERY_MS <= MAX_REFRESH_EVERY_MS);

/// Run [`IdentityRefresher::pass`] every [`PASS_EVERY`] until `stop`
/// resolves: a task of its own, so a cluster that does not answer never
/// holds the driver's cycle.
pub fn spawn_identity_refresher(
    refresher: IdentityRefresher,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    let refresher = Arc::new(refresher);
    tokio::spawn(async move {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                _ = &mut stop => break,
                result = refresher.pass() => {
                    if let Err(e) = result {
                        tracing::warn!(error = %e, "cloud identity refresh pass failed; tried again next pass");
                    }
                }
            }
            tokio::select! {
                _ = &mut stop => break,
                () = tokio::time::sleep(PASS_EVERY) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_refresh_is_at_half_the_remaining_life_within_bounds() {
        let now = 1_000_000_000;
        // A token written now: half its 10 minutes.
        assert_eq!(
            next_refresh_in_ms(now, now / 1000 + TOKEN_LIFETIME_SECS),
            REFRESH_EVERY_MS
        );
        // A 15-minute credential document: capped below the lease's TTL.
        assert_eq!(
            next_refresh_in_ms(now, now / 1000 + 900),
            MAX_REFRESH_EVERY_MS
        );
        // Nearly expired, or expired: no sooner than a minute.
        assert_eq!(
            next_refresh_in_ms(now, now / 1000 + 30),
            MIN_REFRESH_EVERY_MS
        );
        assert_eq!(
            next_refresh_in_ms(now, now / 1000 - 30),
            MIN_REFRESH_EVERY_MS
        );
        // Four minutes left: two.
        assert_eq!(next_refresh_in_ms(now, now / 1000 + 240), 120_000);
    }
}
