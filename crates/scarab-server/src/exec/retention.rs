//! The retention sweeper (ADR-0050): a leader-gated loop that prunes expired
//! **log** blobs + their Postgres index by class TTL. Eligibility is keyed on
//! run *lifecycle*, never wall-clock alone — the Db port only ever returns
//! TERMINAL runs past the cutoff, so a run suspended on a gate for weeks is
//! untouchable regardless of age. Run metadata (state row, event log) is
//! retained for audit even after its blobs are pruned.
//!
//! A Rerun can reopen a Run after the sweep listed it. So each Run is looked at
//! again with its row locked, which a Rerun waits for, and only the objects listed
//! under that lock are deleted. An Attempt of a Rerun right after it writes to
//! other keys, as the Attempt is part of each.
//!
//! Artifacts go before their index (at-least-once): a crash between the two
//! leaves the index behind, and the next sweep retries. Logs go after theirs, and
//! once more on a later pass.

use std::collections::HashSet;
use std::sync::Arc;

use scarab_engine::ports::RetentionPeriods;
use scarab_engine::stores::{LeaseStore, RetentionStore};
use scarab_engine::{Clock, Db, LogStreamId, RunId, Timestamp};
use scarab_storage::ObjectStore;

use crate::logs::stream_of_body;

mod credentials;
pub use credentials::{
    sweep_ended_tokens, sweep_expired_sessions, CREDENTIAL_SWEEP_BATCH, ENDED_TOKEN_KEPT_MS,
};
mod depot_wait;
use depot_wait::wait_for_depot;
mod file_deletions;
pub use file_deletions::sweep_file_deletions;
mod gc_key;
use gc_key::GcKey;
pub mod ledger_sweep;
mod run_expiry;
pub use run_expiry::{report_run_expiry, spawn_run_expiry};
mod secret_inputs;
pub use secret_inputs::sweep_secret_inputs;
mod sent_outbox;
pub use sent_outbox::{sweep_sent_outbox, SENT_OUTBOX_BATCH, SENT_OUTBOX_KEPT_MS};
mod uploads;
pub use uploads::{sweep_uploads, UPLOAD_SWEEP_BATCH};

/// The per-class TTLs (ADR-0030 defaults; env-overridable, ADR-0048).
#[derive(Debug, Clone)]
pub struct RetentionConfig {
    /// How long a terminal run's LOGS are kept.
    pub logs: RetentionPeriods,
    /// How long a terminal run's ARTIFACTS are kept (ADR-0052: independent
    /// class, ~90d default).
    pub artifacts: RetentionPeriods,
    /// How long a Run keeps the secrets typed for it: as long as its file
    /// inputs (ADR 0108 §4).
    pub secret_inputs: RetentionPeriods,
    /// How long a webhook delivery and its recorded outcomes are kept, in
    /// milliseconds (ADR-0083 §8; 30d default, never under 7d).
    pub webhook_delivery_ttl_ms: i64,
}

/// The lease name gating the sweeper to one replica at a time.
pub const RETENTION_LEASE: &str = "retention-sweeper";
pub const RETENTION_LEASE_TTL_MS: i64 = 5 * 60 * 1000;
/// Runs pruned per sweep pass — bounds one pass's work; the loop catches up.
const SWEEP_BATCH: u32 = 100;

/// One sweep pass. Returns the number of runs whose logs were pruned and of those
/// whose artifacts were, added up.
/// A non-leader replica returns 0 without touching anything.
pub async fn sweep_retention(
    db: &(impl LeaseStore + RetentionStore + ?Sized),
    store: &Arc<dyn ObjectStore>,
    clock: &Arc<dyn scarab_engine::Clock>,
    owner: &str,
    cfg: &RetentionConfig,
) -> Result<u32, String> {
    // Leader gate (like admission): only the lease holder sweeps.
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }

    let now = clock.now().await;
    let runs = db
        .prunable_log_runs(now, &cfg.logs, SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    let mut pruned = 0u32;
    for run in runs {
        pruned += u32::from(prune_run_logs(db, store, &run, now, &cfg.logs).await?);
    }
    redelete_pruned_logs(db, store, now).await?;

    // The artifact class (ADR-0052): same lifecycle key, its own periods.
    let runs = db
        .prunable_artifact_runs(now, &cfg.artifacts, SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    for run in runs {
        pruned += u32::from(prune_run_artifacts(db, store, &run, now, &cfg.artifacts).await?);
    }
    Ok(pruned)
}

/// Webhook deliveries pruned per sweep pass (ADR-0083 §8): the first passes
/// on a database that never pruned them work through the backlog this many
/// at a time.
pub const WEBHOOK_DELIVERY_SWEEP_BATCH: u32 = 1_000;

/// Prune webhook deliveries that arrived more than `ttl_ms` ago, each with
/// every outcome it recorded, in one transaction per pass (ADR-0083 §8), at
/// most [`WEBHOOK_DELIVERY_SWEEP_BATCH`] per pass, under the same leader
/// lease as the log sweep. A delivery and its outcomes go together, so no
/// later try of a delivery finds some of its outcomes and not others.
pub async fn sweep_webhook_deliveries(
    db: &(impl LeaseStore + RetentionStore + ?Sized),
    clock: &Arc<dyn Clock>,
    owner: &str,
    ttl_ms: i64,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    let cutoff = Timestamp(clock.now().await.0 - ttl_ms);
    db.prune_webhook_deliveries(cutoff, WEBHOOK_DELIVERY_SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())
}

/// Prune CredentialBroker journal entries older than
/// [`BROKER_JOURNAL_RETENTION_MS`](scarab_plugin::BROKER_JOURNAL_RETENTION_MS)
/// (ADR-0072 §5; owner default 9: 14 days), under the same leader lease as
/// the log sweep.
pub async fn sweep_plugin_broker_journal(
    db: &dyn LeaseStore,
    plugins: &dyn scarab_plugin::PluginStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    plugins
        .expire_broker_journal(clock.now().await.0)
        .await
        .map_err(|e| e.to_string())
}

/// Delete expired DelegatedCallerHandles, and delegated-call journal rows
/// older than [`scarab_plugin::DELEGATED_CALL_JOURNAL_RETENTION_MS`]
/// (ADR-0086 §4), under the same leader lease as the log sweep. Returns how
/// many rows went.
pub async fn sweep_delegated_calls(
    db: &dyn LeaseStore,
    store: &dyn scarab_plugin::DelegatedCallStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    store
        .expire(clock.now().await.0)
        .await
        .map_err(|e| e.to_string())
}

/// Delete the Plugin frame sessions no longer live: past their whole life,
/// or unused for [`scarab_plugin::FRAME_SESSION_IDLE_MS`]. Under the same
/// leader lease as the log sweep. Returns how many went.
pub async fn sweep_frame_sessions(
    db: &dyn LeaseStore,
    store: &dyn scarab_plugin::PluginFrameSessionStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    store
        .delete_expired_frame_sessions(clock.now().await.0)
        .await
        .map_err(|e| e.to_string())
}

/// Delete expired OAuth authorization codes (ADR-0086 §7): a code lives two
/// minutes and is never read after, spent or not.
pub async fn sweep_oauth_authorization_codes(
    db: &dyn LeaseStore,
    store: &dyn scarab_identity::OAuthStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    let now = clock.now().await.0;
    store
        .delete_expired_authorization_codes(now)
        .await
        .map_err(|e| e.to_string())
}

/// The sign-in log, and how long a record in it is kept.
pub struct SignInRetention {
    pub log: Arc<dyn scarab_identity::SignInLog>,
    pub ttl_ms: i64,
}

/// How many of the oldest sign-in records one statement of
/// [`sweep_sign_ins`] reads.
const SIGN_IN_BATCH: u32 = 1000;

/// Delete the records of sign-ins older than `ttl_ms`
/// (`SCARAB_RETENTION_SIGN_IN_DAYS`), in batches until a batch is not all
/// old. Returns how many.
pub async fn sweep_sign_ins(
    db: &dyn LeaseStore,
    log: &dyn scarab_identity::SignInLog,
    clock: &Arc<dyn Clock>,
    owner: &str,
    ttl_ms: i64,
) -> Result<u64, String> {
    in_batches(db, clock, owner, SIGN_IN_BATCH, |now, limit| {
        log.delete_sign_ins_before(now - ttl_ms, limit)
    })
    .await
}

/// Run `delete`, which gets the time now and `batch`, until it deletes less than
/// a batch. The lease is asked for before each one: another replica may hold it
/// by then. Returns how many rows went.
async fn in_batches<F>(
    db: &dyn LeaseStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
    batch: u32,
    delete: impl Fn(i64, u32) -> F,
) -> Result<u64, String>
where
    F: std::future::Future<Output = Result<u64, scarab_identity::IdentityError>>,
{
    let mut deleted = 0;
    loop {
        let lease = db
            .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
            .await
            .map_err(|e| e.to_string())?;
        if lease.owner != owner {
            return Ok(deleted);
        }
        let n = delete(clock.now().await.0, batch)
            .await
            .map_err(|e| e.to_string())?;
        deleted += n;
        if n < u64::from(batch) {
            return Ok(deleted);
        }
    }
}

/// How long a `pc-*` connection credential must stay unreferenced before
/// [`sweep_orphaned_connection_secrets`] deletes it: far longer than a bind
/// takes between writing the secret and writing the binding that names it.
pub const ORPHANED_CONNECTION_SECRET_GRACE_MS: i64 = 10 * 60 * 1000;

/// The `pc-*` keys a sweep found unreferenced, each with when it was first
/// found so. Kept by the sweeper loop from one pass to the next.
#[derive(Debug, Default)]
pub struct OrphanedConnectionSecrets {
    first_seen: std::collections::HashMap<String, i64>,
}

/// Delete PluginConnection credentials no binding names (git-bug 4711823):
/// a crash between a bind's secret write and its binding, or between an
/// unbind, re-bind or uninstall and its secret delete, leaves one in the
/// secret store for good. A key is deleted only once it has been
/// unreferenced on every pass for [`ORPHANED_CONNECTION_SECRET_GRACE_MS`],
/// so a bind in progress (secret written, binding not yet) is never
/// touched. Under the same leader lease as the log sweep; returns how many
/// it deleted.
pub async fn sweep_orphaned_connection_secrets(
    db: &dyn LeaseStore,
    plugins: &dyn scarab_plugin::PluginStore,
    secrets: &dyn scarab_secrets::SecretProvider,
    clock: &Arc<dyn Clock>,
    owner: &str,
    seen: &mut OrphanedConnectionSecrets,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        // Another replica sweeps; what this one saw may be stale by the
        // time it leads again.
        seen.first_seen.clear();
        return Ok(0);
    }
    let scope = crate::plugin::store::plugin_connection_secret_scope();
    // The keys first, then the bindings: a bind that lands between the two
    // reads is seen bound.
    let keys = secrets
        .list_scoped(&scope)
        .await
        .map_err(|e| e.to_string())?;
    // Whatever the installation: the credentials of one this server cannot
    // read are bound too.
    let bound: std::collections::HashSet<String> = plugins
        .bound_credentials(None)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|b| b.credential_ref)
        .collect();
    let orphans: std::collections::HashSet<String> = keys
        .into_iter()
        .filter(|k| k.starts_with("pc-") && !bound.contains(k))
        .collect();
    seen.first_seen.retain(|k, _| orphans.contains(k));
    let now = clock.now().await.0;
    let mut deleted = 0u64;
    for key in orphans {
        let first = *seen.first_seen.entry(key.clone()).or_insert(now);
        if now - first < ORPHANED_CONNECTION_SECRET_GRACE_MS {
            continue;
        }
        match secrets.delete(&scope, &key).await {
            Ok(()) | Err(scarab_secrets::SecretError::NotFound) => {
                seen.first_seen.remove(&key);
                deleted += 1;
                tracing::info!(credential_ref = %key, "retention: deleted an orphaned plugin connection credential");
            }
            Err(e) => tracing::warn!(credential_ref = %key, error = %e,
                "retention: could not delete an orphaned plugin connection credential"),
        }
    }
    Ok(deleted)
}

/// How long a GitHub App id must have secrets and no registration before
/// [`sweep_orphaned_github_app_secrets`] removes them: as for plugin
/// connection credentials, far longer than a registration takes between
/// its row and its secrets.
pub const ORPHANED_APP_SECRET_GRACE_MS: i64 = ORPHANED_CONNECTION_SECRET_GRACE_MS;

/// The GitHub App ids a sweep found with secrets and no registration, each
/// with when it was first found so. Kept by the sweeper loop from one pass
/// to the next.
#[derive(Debug, Default)]
pub struct OrphanedAppSecrets {
    first_seen: std::collections::HashMap<u64, i64>,
}

/// Remove the secrets of GitHub App ids no registration has (red team B6),
/// under the same leader lease as the log sweep: a removed App's secrets
/// whose delete failed, or a failed registration's. An id's secrets go only
/// once it has had no registration on every pass for
/// [`ORPHANED_APP_SECRET_GRACE_MS`], and none just before they are removed
/// ([`delete_orphaned_app_secrets`](crate::base::forge::github_apps::delete_orphaned_app_secrets)).
/// Returns how many Apps' secrets it removed.
pub async fn sweep_orphaned_github_app_secrets(
    db: &dyn LeaseStore,
    apps: &dyn scarab_forge::GithubAppStore,
    secrets: &dyn scarab_secrets::SecretProvider,
    clock: &Arc<dyn Clock>,
    owner: &str,
    seen: &mut OrphanedAppSecrets,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        // Another replica sweeps; what this one saw may be stale by the
        // time it leads again.
        seen.first_seen.clear();
        return Ok(0);
    }
    let now = clock.now().await.0;
    crate::base::forge::github_apps::delete_orphaned_app_secrets(
        secrets,
        apps,
        &mut seen.first_seen,
        now,
        ORPHANED_APP_SECRET_GRACE_MS,
    )
    .await
}

/// How long a settled — or expired — StepUpConfirmationRequest row is kept
/// (ADR-0073 §6). Its evidence lives on in the OrgSecurityEventLog, which no
/// sweep ever touches.
pub const STEP_UP_REQUEST_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Step-up housekeeping (ADR-0073), under the same leader lease as the log
/// sweep: expired WebAuthn challenges and StepUpConfirmations go (they can
/// never be answered or stand for anything again), an expired request's
/// sealed body goes at once, and requests settled or expired more than
/// [`STEP_UP_REQUEST_RETENTION_MS`] ago go. **Never the event log**: the
/// sweep deletes nothing from it.
///
/// Before the reap, a request left `executing` (its handler was dropped
/// mid-replay) is settled as failed and `request.failed` is appended to
/// `events`
/// ([`StepUpService::settle_interrupted_requests`](crate::step_up::StepUpService::settle_interrupted_requests)).
/// A failure there is logged and the reap still runs. The count returned is
/// the rows reaped, as before.
pub async fn sweep_step_up(
    db: &dyn LeaseStore,
    challenges: &dyn scarab_identity::ChallengeStore,
    step_up: &dyn scarab_identity::StepUpStore,
    events: &dyn scarab_identity::OrgSecurityEventLog,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    let now = clock.now().await.0;
    match crate::step_up::StepUpService::settle_interrupted_requests(step_up, events, now).await {
        Ok(0) => {}
        Ok(n) => tracing::warn!(
            requests = n,
            "retention: settled step-up requests left executing as failed"
        ),
        Err(e) => tracing::warn!(error = %e, "settling interrupted step-up requests failed"),
    }
    let challenges = challenges
        .reap_expired(now)
        .await
        .map_err(|e| e.to_string())?;
    let rows = step_up
        .reap(now, now - STEP_UP_REQUEST_RETENTION_MS)
        .await
        .map_err(|e| e.to_string())?;
    Ok(challenges + rows)
}

/// The step-up stores the sweeper reaps (ADR-0073), and the event log it
/// appends `request.failed` to for a request left executing.
pub struct StepUpStores {
    pub challenges: Arc<dyn scarab_identity::ChallengeStore>,
    pub confirmations: Arc<dyn scarab_identity::StepUpStore>,
    pub events: Arc<dyn scarab_identity::OrgSecurityEventLog>,
}

/// Prune one run's logs: in one transaction the store tombstones every
/// stream of the run (a late append is refused), purges its units' value
/// ledgers and deletes its index; then the bodies that the index named are
/// deleted. A writer refused after its PUT can leave a body that no index
/// names, so those under `logs/{run}/` are deleted once more on a later pass
/// ([`redelete_pruned_logs`]). `false`, and nothing is deleted, when the run is
/// no longer due.
async fn prune_run_logs(
    db: &(impl RetentionStore + ?Sized),
    store: &Arc<dyn ObjectStore>,
    run: &RunId,
    now: Timestamp,
    periods: &RetentionPeriods,
) -> Result<bool, String> {
    let files = db.prune_log_run(run, now, periods).await;
    let Some(files) = files.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    delete_objects(store, run, &files.object_keys).await?;
    tracing::info!(
        run = %run.0,
        blobs = files.object_keys.len(),
        profile = files.profile.as_deref(),
        kept_days = files.kept_days(),
        "retention: pruned run logs (metadata retained)"
    );
    Ok(true)
}

/// Prune one run's artifacts, the objects first. `false`, and nothing is
/// deleted, when the run is no longer due.
async fn prune_run_artifacts(
    db: &(impl RetentionStore + ?Sized),
    store: &Arc<dyn ObjectStore>,
    run: &RunId,
    now: Timestamp,
    periods: &RetentionPeriods,
) -> Result<bool, String> {
    let files = db.artifacts_due(run, now, periods).await;
    let Some(files) = files.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    delete_objects(store, run, &files.object_keys).await?;
    db.delete_artifacts_of_run(run, &files.object_keys)
        .await
        .map_err(|e| e.to_string())?;
    tracing::info!(
        run = %run.0,
        artifacts = files.object_keys.len(),
        profile = files.profile.as_deref(),
        kept_days = files.kept_days(),
        "retention: pruned run artifacts"
    );
    Ok(true)
}

async fn delete_objects(
    store: &Arc<dyn ObjectStore>,
    run: &RunId,
    keys: &[String],
) -> Result<(), String> {
    for key in keys {
        if let Err(e) = store.delete(key).await {
            tracing::warn!(run = %run.0, key = %key, error = %e, "retention: blob delete failed (will re-sweep)");
            return Err(format!("delete {key}: {e}"));
        }
    }
    Ok(())
}

/// How long after a run's log index is pruned its bodies are deleted a second
/// time.
const REDELETE_AFTER_MS: i64 = 10 * 60 * 1000;

/// How old a prune of an older server is before this one takes the Run over, and the Run
/// stores logs again. That server deletes the Run's bodies by prefix 10 minutes after the
/// prune, and may still be at it with a lease that ran out.
const ADOPT_AFTER_MS: i64 = 30 * 60 * 1000;

/// The second delete of the bodies of runs pruned more than
/// [`REDELETE_AFTER_MS`] ago: those under `logs/{run}/` of a stream that was
/// pruned. An Attempt of a later Rerun or Retry has its own stream, and its bodies
/// stay, also one that no index names yet.
async fn redelete_pruned_logs(
    db: &(impl RetentionStore + ?Sized),
    store: &Arc<dyn ObjectStore>,
    now: Timestamp,
) -> Result<(), String> {
    db.adopt_old_log_prunes(Timestamp(now.0 - ADOPT_AFTER_MS), SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    let runs = db
        .log_runs_to_redelete(Timestamp(now.0 - REDELETE_AFTER_MS), SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    for run in runs {
        let keys = pruned_bodies(db, store, &run).await?;
        delete_objects(store, &run, &keys).await?;
        db.forget_log_run_redelete(&run)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The keys under `logs/{run}/` of a stream that was pruned, or of a sidecar
/// stream whose Attempt was.
async fn pruned_bodies(
    db: &(impl RetentionStore + ?Sized),
    store: &Arc<dyn ObjectStore>,
    run: &RunId,
) -> Result<Vec<String>, String> {
    let pruned = db.pruned_log_streams(run).await;
    let pruned: HashSet<LogStreamId> = pruned.map_err(|e| e.to_string())?.into_iter().collect();
    let prefix = format!("logs/{}/", run.0);
    let bodies = store.list_objects(&prefix).await;
    let bodies = bodies.map_err(|e| format!("list {prefix}: {e}"))?;
    Ok(bodies
        .into_iter()
        .map(|body| body.key)
        .filter(|key| {
            stream_of_body(key).is_some_and(|s| pruned.contains(&s) || pruned.contains(&s.unit()))
        })
        .collect())
}

/// The [`WorkspaceSnapshots`](scarab_engine::WorkspaceSnapshots) adapter over the
/// workspace CAS (ADR-0061 s5): the one bit of truth the pure engine needs about
/// the cold tier — *can this Workspace Snapshot still be materialised?*
///
/// The check is the presence of the **root tree object**, not a full walk. That is
/// sound under mark-sweep (ADR-0050) rather than merely cheap: the sweep deletes
/// unmarked objects, and a root is unmarked exactly when nothing reachable
/// references it — in which case its exclusive subtree is unmarked too and goes
/// with it, while anything that survived did so because something else marked it.
/// So "root present" and "tree materialisable" coincide, except in a genuinely
/// torn CAS — which the executor's own input-missing fail-fast still catches. A
/// transitive walk would cost one round-trip per tree on a path a human is
/// waiting on, to defend against a case that is already covered.
///
/// **This must stay a COLD-tier question.** Behind a tiered `Cas`
/// (`scarab_storage::tiered`) `tree_entries` reads warm, falls back to cold, and
/// reports `NotFound` only when *both* miss — which is exactly the semantics this
/// needs. A warm miss alone must never widen a rerun: the warm tier is bounded by
/// space and evicts LRU, so a miss there is slower and never wrong, and widening
/// on one would turn ordinary cache pressure into surprise full-pipeline re-runs.
/// If anything ever gives this a warm-only view of the store, that is a bug here,
/// not a behaviour change.
pub struct CasSnapshots(pub Arc<dyn scarab_storage::Cas>);

#[async_trait::async_trait]
impl scarab_engine::WorkspaceSnapshots for CasSnapshots {
    async fn snapshot_present(&self, root: &str) -> bool {
        match self
            .0
            .tree_entries(&scarab_storage::TreeHash(root.to_string()))
            .await
        {
            Ok(_) => true,
            Err(scarab_storage::StorageError::NotFound) => false,
            // NOT proof of absence. Only a definitive not-found may widen a
            // rerun; treating a store blip as an expiry would re-run a whole
            // pipeline from `clone` because of one bad TCP connection. Assume
            // present, say so loudly, and let the executor's input-missing
            // fail-fast be the backstop if it really is gone.
            Err(e) => {
                tracing::warn!(
                    root = %root,
                    error = %e,
                    "workspace snapshot presence check failed — assuming PRESENT (a transient \
                     error is not proof of expiry)"
                );
                true
            }
        }
    }

    /// The blob hash of `path` inside the snapshot at `root` (ADR-0065 s1):
    /// a component-by-component tree walk — the hash is IN the tree entries,
    /// so no blob content is ever read. `Ok(None)` only on definitive absence
    /// (`NotFound` anywhere on the walk, a missing entry, or a non-blob at the
    /// leaf); any other storage error is `Err`, which the engine treats as
    /// "cannot key — disable", never as absence.
    async fn file_blob_hash(&self, root: &str, path: &str) -> Result<Option<String>, String> {
        let mut tree = scarab_storage::TreeHash(root.to_string());
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        let Some((leaf, dirs)) = components.split_last() else {
            return Ok(None);
        };
        for dir in dirs {
            let entries = match self.0.tree_entries(&tree).await {
                Ok(entries) => entries,
                Err(scarab_storage::StorageError::NotFound) => return Ok(None),
                Err(e) => return Err(e.to_string()),
            };
            match entries.into_iter().find(|e| e.name == *dir) {
                Some(scarab_storage::TreeEntry {
                    target: scarab_storage::TreeTarget::Tree(sub),
                    ..
                }) => tree = sub,
                // Absent, or a file where a directory was expected.
                _ => return Ok(None),
            }
        }
        let entries = match self.0.tree_entries(&tree).await {
            Ok(entries) => entries,
            Err(scarab_storage::StorageError::NotFound) => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        Ok(entries
            .into_iter()
            .find(|e| e.name == *leaf)
            .and_then(|e| match e.target {
                scarab_storage::TreeTarget::Blob(b) => Some(b.0),
                scarab_storage::TreeTarget::Tree(_) => None,
            }))
    }
}

/// The workspace-CAS GC configuration (ADR-0050).
#[derive(Debug, Clone, Copy)]
pub struct GcConfig {
    /// How long a TERMINAL run's workspace stays reachable, in ms.
    pub workspace_ttl_ms: i64,
    /// Objects younger than this are never swept even when unmarked — the
    /// window protecting an in-flight ingest whose root is not yet recorded.
    pub grace_ms: i64,
    /// How long one read waits for a Depot that does not answer, in ms, before
    /// its error counts.
    pub depot_wait_ms: u64,
}

const GC_LEASE: &str = "cas-gc";
const GC_LEASE_TTL_MS: i64 = 5 * 60 * 1000;

/// How the CAS sweep asks the Depot which marked addresses are already
/// **durable in the pack index** (ADR-0067 parts 4 and 9) — the `/have`
/// durable answer, over whatever client the composition root holds. A seam
/// rather than a `WorkspaceClient` dependency so the sweeper (and its tests)
/// can be driven by anything real-shaped that answers the question.
///
/// The sweep consults it once per pass, for exactly one decision: a durable
/// drain writes PACKS, not loose `blobs/`/`trees/` objects, so the loose cold
/// listing alone would flag every packed object as torn-cold residue — a
/// permanent, growing false alarm that trains operators to ignore the one
/// detector that matters. Errors do NOT excuse anything: on a probe failure
/// the detector stays on (a torn cold must not be maskable by breaking the
/// Depot) and the probe-failed gauge says the alarms may be pack-durable
/// false positives.
#[async_trait::async_trait]
pub trait DepotDurableIndex: Send + Sync {
    /// Which of these bare-hex addresses are NOT durable in the pack index —
    /// blobs and trees, answered separately (the two CAS namespaces).
    async fn durable_missing(
        &self,
        blobs: Vec<String>,
        trees: Vec<String>,
    ) -> Result<
        (
            std::collections::HashSet<String>,
            std::collections::HashSet<String>,
        ),
        scarab_storage::StorageError,
    >;
}

/// One reachable object the mark walk could read (through the tiered handle —
/// which may have been served by the WARM tier) that the cold listing does not
/// contain: the torn-cold detection of ticket d4d3b95. Every one of these is a
/// live object one warm-volume failure away from being unrecoverable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdResidue {
    /// The missing object's cold key (`trees/<hash>` or `blobs/<hash>`).
    pub key: String,
    /// The FIRST root whose walk reached the object — where an operator
    /// starts looking. First-writer-wins is exactly the order the walk's
    /// shared-subtree short-circuit already imposes, so recording it is free.
    pub root: String,
    /// When that root was recorded — the suppression clock.
    pub root_recorded_at: Timestamp,
}

/// What one CAS GC pass did — and what it found missing.
#[derive(Debug, Default)]
pub struct CasSweepReport {
    /// Unmarked cold objects deleted.
    pub swept: u32,
    /// Marked objects ABSENT from the cold listing, alarmed at error level:
    /// cold is silently missing reachable data. A TREE here is still held by
    /// warm (the mark walk read every tree through the tiered handle); a BLOB
    /// is only known *referenced* — the walk never reads blob bodies — so it
    /// may be missing from BOTH tiers. The alarm probes warm for logged blob
    /// entries and says which case it found.
    pub residue: Vec<ColdResidue>,
    /// Residue whose first-marking root is younger than the grace window: an
    /// ADR-0064 cold flush may still be in flight, so it is counted and
    /// logged at debug level, never alarmed.
    pub suppressed_residue: Vec<ColdResidue>,
    /// Trees absent from BOTH tiers under a parent that exists, alarmed at
    /// error level.
    pub torn_trees: Vec<ColdResidue>,
    /// Missing objects, trees and blobs, whose first-marking root the Db no
    /// longer lists: Depot expiry deleted that snapshot during the pass. Never
    /// alarmed. Another root may reach such an object too; the next pass then
    /// records it under that one.
    pub expired_residue: Vec<ColdResidue>,
}

/// Bound on per-object residue error lines in one pass — the alarm must not
/// become a thousand-line spam when a whole volume tears.
const RESIDUE_LOG_CAP: usize = 50;

/// How many addresses one durable-index probe call carries. The probe covers
/// nearly every marked object (a durable drain writes packs, not loose
/// objects), so asking for the whole set at once held several copies of it
/// for the length of the pass, on top of the mark set itself.
const DURABLE_PROBE_CHUNK: usize = 5_000;

/// Ask `depot` which marked keys the loose cold listing did not vouch for
/// (not in `in_cold`) and the walk did not prove absent (not in
/// `walk_missing`) are NOT durable in the pack index, [`DURABLE_PROBE_CHUNK`]
/// addresses at a time. Returns those keys; any
/// other probed key is durable in packs. One failed call fails the probe: a
/// partial answer is no answer.
async fn probe_durable(
    depot: &dyn DepotDurableIndex,
    clock: &dyn Clock,
    depot_wait_ms: u64,
    marked: &std::collections::HashMap<GcKey, usize>,
    in_cold: &std::collections::HashSet<GcKey>,
    walk_missing: &std::collections::HashSet<GcKey>,
) -> Result<std::collections::HashSet<GcKey>, scarab_storage::StorageError> {
    let mut missing = std::collections::HashSet::new();
    let mut blobs = Vec::new();
    let mut trees = Vec::new();
    let mut keys = marked.keys();
    loop {
        let key = keys.next();
        if let Some(key) = key {
            if in_cold.contains(key) || walk_missing.contains(key) {
                continue;
            }
            if key.is_blob() {
                blobs.push(key.hash());
            } else {
                trees.push(key.hash());
            }
        }
        let full = blobs.len() + trees.len() >= DURABLE_PROBE_CHUNK;
        let last = key.is_none() && !(blobs.is_empty() && trees.is_empty());
        if full || last {
            let (missing_blobs, missing_trees) = wait_for_depot(clock, depot_wait_ms, || {
                depot.durable_missing(blobs.clone(), trees.clone())
            })
            .await?;
            blobs.clear();
            trees.clear();
            missing.extend(missing_blobs.iter().map(|h| GcKey::blob(h)));
            missing.extend(missing_trees.iter().map(|h| GcKey::tree(h)));
        }
        if key.is_none() {
            return Ok(missing);
        }
    }
}

/// The roots the Db lists now, for a pass that found something missing: an
/// entry whose root is gone from the list belonged to a snapshot that Depot
/// expiry deleted after the pass read its roots (git-bug 59b1ec1). `cutoff` is
/// the one the pass read them with, so that only a deletion takes a root off
/// the list. `None` when the Db does not answer: every entry then stays an
/// alarm.
async fn listed_roots(
    db: &(impl RetentionStore + ?Sized),
    cutoff: Timestamp,
) -> Option<std::collections::HashSet<String>> {
    match db.gc_workspace_roots(cutoff).await {
        Ok(roots) => Some(roots.into_iter().map(|(root, _)| root).collect()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "cas gc: could not read the workspace roots again — a missing object \
                 reported below may belong to a snapshot that expired during this pass"
            );
            None
        }
    }
}

/// One mark-sweep pass over the workspace CAS (ADR-0050). Returns what it did
/// and what it found missing ([`CasSweepReport`]). Leader-gated on its own
/// lease; a non-leader replica returns an empty report.
///
/// - **Mark**: walk every root the Db reports reachable (all non-terminal
///   runs + terminal runs within TTL), collecting `trees/<h>` + `blobs/<h>`.
///   A transient walk error aborts the pass — robust over precise: a missed
///   mark must never become a deleted live object. A MISSING root (dangling
///   reference to a wiped tree) is skipped instead, so one lost object can't
///   wedge GC forever, and the Db then FORGETS that root so the skip is
///   reported once rather than on every pass forever.
/// - **Sweep**: delete unmarked objects older than the grace window.
/// - **Torn-cold detection** (ticket d4d3b95): the mark walk reads through
///   the TIERED handle, so an object the warm tier still holds marks clean
///   even when cold silently lost it. The residue diff `marked − cold
///   listing` (the sweep already lists all of cold) is exactly that hole;
///   each entry is alarmed with its address and first-marking root — and, for
///   blobs (whose bodies the walk never reads), a bounded warm probe decides
///   whether the alarm says "warm still holds it" or "gone from both tiers",
///   so the operator is not sent to recover from a tier that has nothing.
///   Detection only — the objects stay marked (so the sweep cannot delete
///   them) and re-upload-from-warm is a filed follow-up, not this slice.
/// - **Expiry during the pass**: a walk can take hours, and Depot expiry
///   deletes snapshots meanwhile. What is missing is therefore alarmed only
///   when its root is still listed at the end ([`listed_roots`]).
///
/// A Depot that does not answer is waited for, up to `cfg.depot_wait_ms` for
/// each read.
///
/// `depot` is the durable-index probe (ADR-0067): `None` = no Depot
/// configured (a drain-less / pre-0061 deployment, where nothing packs) —
/// the residue detector runs on the loose listing alone, status quo. See
/// [`DepotDurableIndex`] for the one decision it drives.
pub async fn sweep_cas(
    db: &(impl LeaseStore + RetentionStore + ?Sized),
    cas: &Arc<dyn scarab_storage::Cas>,
    store: &Arc<dyn ObjectStore>,
    clock: &Arc<dyn Clock>,
    owner: &str,
    cfg: GcConfig,
    depot: Option<&dyn DepotDurableIndex>,
) -> Result<CasSweepReport, String> {
    let lease = db
        .lease(GC_LEASE, owner, GC_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        // A non-leader asserts nothing: zero the residue gauges so a replica
        // that LOST the lease stops exporting its last leader-era residue
        // forever — a phantom tear to whoever scrapes it (ticket 231040a).
        // This hides nothing: the current leader re-reports on its own next
        // pass, and an operator aggregates `max` across replicas.
        crate::base::metrics::set_cas_gc_cold_residue(0, 0);
        crate::base::metrics::set_cas_gc_depot_probe_failed(false);
        crate::base::metrics::set_cas_gc_leader(false);
        return Ok(CasSweepReport::default());
    }
    crate::base::metrics::set_cas_gc_leader(true);
    let now = clock.now().await;
    let started = std::time::Instant::now();
    let read_tree = |hash: String| async move {
        let tree = scarab_storage::TreeHash(hash);
        wait_for_depot(clock.as_ref(), cfg.depot_wait_ms, || {
            cas.tree_entries(&tree)
        })
        .await
    };

    // --- Mark. ---------------------------------------------------------
    let cutoff = Timestamp(now.0 - cfg.workspace_ttl_ms);
    let roots = db
        .gc_workspace_roots(cutoff)
        .await
        .map_err(|e| e.to_string())?;
    // Which hashes came straight from the Db, as opposed to being discovered
    // under a parent tree: only a ROOT is a reference the Db can forget.
    let root_set: std::collections::HashSet<String> =
        roots.iter().map(|(h, _)| h.clone()).collect();
    // Marked key → index (into `roots`) of the FIRST root whose walk reached
    // it. Walking per-root and recording provenance only on first insertion
    // keeps the shared-subtree short-circuit — and thus the walk cost —
    // exactly what it was; the provenance is the order the dedup already chose.
    let mut marked: std::collections::HashMap<GcKey, usize> = std::collections::HashMap::new();
    // Keys the walk itself proved absent from BOTH tiers (dangling roots, torn
    // inner trees). Each is reported on its own path below and must not ALSO
    // surface as cold residue: residue means "warm still has it, cold does
    // not", and these have neither.
    let mut walk_missing: std::collections::HashSet<GcKey> = std::collections::HashSet::new();
    let mut dangling_roots: Vec<String> = Vec::new();
    let mut torn_trees: Vec<ColdResidue> = Vec::new();
    for (root_idx, (root, recorded_at)) in roots.iter().enumerate() {
        let mut frontier: Vec<String> = vec![root.clone()];
        while let Some(hash) = frontier.pop() {
            let key = GcKey::tree(&hash);
            if marked.contains_key(&key) {
                continue; // shared subtree already walked (the dedup win)
            }
            marked.insert(key.clone(), root_idx);
            let entries = match read_tree(hash.clone()).await {
                Ok(entries) => entries,
                // A MISSING tree is a dangling reference (e.g. a run recorded before
                // the object store was switched, whose blobs were wiped): the
                // subtree doesn't exist, so there is nothing under it to mark and
                // skipping it cannot endanger the sweep — anything it would have
                // referenced is itself absent (and thus already garbage). Log and
                // continue, so one lost object can't wedge GC forever. ANY OTHER
                // error may be transient over a tree that DOES exist, where an
                // unmarked-but-live blob could then be swept — stay conservative
                // and abort the pass (a missed mark must never delete a live object).
                //
                // NOTE this NotFound came through the TIERED read: it means BOTH
                // tiers miss the tree. A root that cold lost but warm still holds
                // reads fine here, is never pushed to `dangling_roots`, and so is
                // never forgotten — it surfaces as residue below instead.
                Err(scarab_storage::StorageError::NotFound) if root_set.contains(&hash) => {
                    walk_missing.insert(key);
                    dangling_roots.push(hash);
                    continue;
                }
                Err(scarab_storage::StorageError::NotFound) => {
                    // NOT a root: a parent tree that DOES exist referenced this
                    // subtree, so the CAS is partially torn rather than merely
                    // stale. There is nothing under it to mark (so the sweep stays
                    // safe) and no Db reference to forget — but unlike a stale root
                    // this is real corruption, reported below at a louder level
                    // once the root is known to be listed still.
                    torn_trees.push(ColdResidue {
                        key: key.to_string(),
                        root: root.clone(),
                        root_recorded_at: *recorded_at,
                    });
                    walk_missing.insert(key);
                    continue;
                }
                Err(e) => return Err(format!("mark walk of tree {hash}: {e} — aborting pass")),
            };
            for entry in entries {
                match entry.target {
                    scarab_storage::TreeTarget::Blob(b) => {
                        marked.entry(GcKey::blob(&b.0)).or_insert(root_idx);
                    }
                    scarab_storage::TreeTarget::Tree(t) => frontier.push(t.0),
                }
            }
        }
    }

    // --- Self-heal. ----------------------------------------------------
    // Drop the references the walk PROVED dead, so each lost root is reported
    // once instead of re-walked and re-warned every pass forever. Deliberately
    // after the walk: an aborted walk must never mutate run history, and only
    // a definitive NotFound over a root gets here. Read each once more first:
    // the walk may have seen it missing hours ago, and a Run that made the same
    // content since then has recorded the same root, which is now good.
    for root in &dangling_roots {
        match read_tree(root.clone()).await {
            Err(scarab_storage::StorageError::NotFound) => {}
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(
                    tree = %root,
                    error = %e,
                    "cas gc: could not read a missing root again — keeping its reference"
                );
                continue;
            }
        }
        match db.forget_workspace_root(root).await {
            // Nothing recorded it any more: its snapshot expired during the walk.
            Ok(0) => {}
            Ok(cleared) => {
                tracing::warn!(
                    tree = %root,
                    cleared,
                    "cas gc: root tree missing (dangling reference) — forgot it"
                )
            }
            // Non-fatal: the sweep below is still correct (the root's subtree is
            // absent either way) and the next pass retries the forget.
            Err(e) => {
                tracing::warn!(tree = %root, error = %e, "cas gc: could not forget dangling root")
            }
        }
    }

    // --- Sweep. --------------------------------------------------------
    // The listing is COLD's, and it is complete (`S3Storage::list_objects`
    // collects the full paginated stream) — so it doubles as the durable-set
    // census the residue diff below needs.
    let mut swept = 0u32;
    let mut in_cold: std::collections::HashSet<GcKey> = std::collections::HashSet::new();
    for prefix in ["trees/", "blobs/"] {
        let objects = store
            .list_objects(prefix)
            .await
            .map_err(|e| e.to_string())?;
        for obj in objects {
            if let Some(key) = GcKey::from_cold_key(&obj.key).filter(|k| marked.contains_key(k)) {
                in_cold.insert(key);
                continue;
            }
            if now.0 - obj.modified_ms < cfg.grace_ms {
                continue; // too young — possibly an in-flight ingest
            }
            if let Err(e) = store.delete(&obj.key).await {
                tracing::warn!(key = %obj.key, error = %e, "cas gc: delete failed (next pass retries)");
                continue;
            }
            swept += 1;
        }
    }

    // --- Torn-durability detection (ticket d4d3b95, amended by ADR-0067). --
    // A durable drain writes PACKS, not loose objects, so absence from the
    // loose cold listing no longer means "not durable": the pack index is
    // consulted for exactly the keys the loose listing could not vouch for,
    // and a pack-durable key is no residue. RULING preserved from the
    // tier-probe era: a probe ERROR does not suppress — the detector stays
    // on, the failure is logged, and the probe-failed gauge (set per leader
    // pass, like the residue gauges) tells the scraper these alarms may be
    // pack-durable false positives rather than real torn cold.
    crate::base::metrics::set_cas_gc_depot_probe_failed(false);
    // Every marked key the loose listing could not vouch for is probed, so a
    // probed key is durable in packs exactly when the probe did not name it
    // missing. Only the missing keys are kept (few, on a healthy store), and
    // the keys go out in chunks: the pass holds one chunk's copies at a time,
    // never a second and third copy of the whole marked set.
    let probe = match depot {
        Some(depot) => match probe_durable(
            depot,
            clock.as_ref(),
            cfg.depot_wait_ms,
            &marked,
            &in_cold,
            &walk_missing,
        )
        .await
        {
            Ok(missing) => Some(missing),
            Err(e) => {
                crate::base::metrics::set_cas_gc_depot_probe_failed(true);
                tracing::warn!(
                    error = %e,
                    "cas gc: depot durable-index probe failed — torn-durability detection \
                     stays ON (an unreachable Depot is not evidence the content is durable); \
                     residue alarmed this pass may be durable in packs (false positives) — \
                     fix the probe before trusting or dismissing the alarms"
                );
                None
            }
        },
        None => None,
    };
    let durable_in_packs =
        |key: &GcKey| probe.as_ref().is_some_and(|missing| !missing.contains(key));
    // Residue is `marked − cold listing`, and ONLY that direction: cold-extra
    // objects are the ordinary sweep candidates above, never residue. Every
    // entry here read fine through the tiered handle (i.e. warm still holds
    // it) yet is absent from the durable tier — one warm-volume failure from
    // unrecoverable. The objects stay marked, so the sweep above cannot have
    // deleted them, and their roots were never proven dead, so the self-heal
    // above cannot have forgotten them. Detection only in this slice.
    let mut residue: Vec<ColdResidue> = Vec::new();
    let mut suppressed_residue: Vec<ColdResidue> = Vec::new();
    for (key, root_idx) in &marked {
        if in_cold.contains(key) || walk_missing.contains(key) || durable_in_packs(key) {
            continue;
        }
        let (root, recorded_at) = &roots[*root_idx];
        let item = ColdResidue {
            key: key.to_string(),
            root: root.clone(),
            root_recorded_at: *recorded_at,
        };
        // A root recorded moments ago may have its cold flush still in flight
        // (ADR-0064): count it, but do not cry wolf. Deliberately the SAME
        // window the sweep already trusts for in-flight ingests — no new knob.
        if now.0 - recorded_at.0 < cfg.grace_ms {
            suppressed_residue.push(item);
        } else {
            residue.push(item);
        }
    }
    // Read the roots again only after the probe: whatever expired before the
    // probe answered is off the list by now, because expiry clears the root in
    // the transaction that deletes the pack rows.
    let listed = if residue.is_empty() && torn_trees.is_empty() {
        None
    } else {
        listed_roots(db, cutoff).await
    };
    let is_listed = |m: &ColdResidue| listed.as_ref().is_none_or(|roots| roots.contains(&m.root));
    let (mut residue, mut expired_residue): (Vec<_>, Vec<_>) =
        residue.into_iter().partition(is_listed);
    let (torn_trees, expired_trees): (Vec<_>, Vec<_>) = torn_trees.into_iter().partition(is_listed);
    expired_residue.extend(expired_trees);
    residue.sort_by(|a, b| a.key.cmp(&b.key));
    expired_residue.sort_by(|a, b| a.key.cmp(&b.key));
    suppressed_residue.sort_by(|a, b| a.key.cmp(&b.key));
    for t in torn_trees.iter().take(RESIDUE_LOG_CAP) {
        tracing::error!(
            object = %t.key,
            root = %t.root,
            "cas gc: inner tree missing under a live parent (torn CAS)"
        );
    }
    if torn_trees.len() > RESIDUE_LOG_CAP {
        tracing::error!(
            total = torn_trees.len(),
            logged = RESIDUE_LOG_CAP,
            "cas gc: more missing inner trees than the per-pass log cap"
        );
    }
    for r in residue.iter().take(RESIDUE_LOG_CAP) {
        // Say WHERE the object still is, not just where it is not. Trees are
        // warm-confirmed by construction — the mark walk read every tree
        // through the tiered handle to get here — but blob keys were marked
        // off their parent's entries without ever reading bodies, so a blob in
        // this list may be missing from BOTH tiers, and an operator sent to
        // "re-upload from warm" would find nothing there. Probe warm before
        // alarming (bounded: this loop is already capped at RESIDUE_LOG_CAP).
        // The probe goes through the tiered handle — a hit is answered by warm
        // without touching cold, and cold cannot answer for a key its own
        // listing just said is absent.
        let warm_holds_it = match r.key.strip_prefix("blobs/") {
            Some(hash) => cas
                .get_blob(&scarab_storage::BlobHash(hash.to_string()))
                .await
                .is_ok(),
            None => true, // trees/<h>: the walk itself just read it
        };
        if warm_holds_it {
            tracing::error!(
                object = %r.key,
                root = %r.root,
                "cas gc: reachable object MISSING from cold storage (torn cold tier) — \
                 the warm tier still holds it, and it becomes unrecoverable if that \
                 volume dies; re-upload from warm is a filed follow-up, not automated \
                 here"
            );
        } else {
            tracing::error!(
                object = %r.key,
                root = %r.root,
                "cas gc: reachable blob MISSING from cold storage and NOT readable \
                 from warm either (evicted, lost, or the warm tier is unreachable) — \
                 if warm truly lacks it this is data loss with nothing left to \
                 re-upload, and snapshots under this root cannot fully materialize"
            );
        }
    }
    if residue.len() > RESIDUE_LOG_CAP {
        tracing::error!(
            total = residue.len(),
            logged = RESIDUE_LOG_CAP,
            "cas gc: more torn-cold residue than the per-pass log cap"
        );
    }
    for r in &suppressed_residue {
        tracing::debug!(
            object = %r.key,
            root = %r.root,
            root_recorded_at = r.root_recorded_at.0,
            "cas gc: cold residue under a root younger than the grace window — possibly \
             an ADR-0064 flush still in flight; suppressed"
        );
    }
    if !expired_residue.is_empty() {
        tracing::info!(
            objects = expired_residue.len(),
            "cas gc: missing objects of snapshots that expired during this pass — not an \
             alarm; the next pass checks those that another snapshot holds too"
        );
    }
    // Gauge-like, SET per pass rather than accumulated, so a repaired cold
    // tier is visible as the value returning to zero.
    crate::base::metrics::set_cas_gc_cold_residue(
        residue.len() as u64,
        suppressed_residue.len() as u64,
    );

    // Always, not only when something was deleted: a pass can take hours, and
    // without this line a finished one looks like one that still walks.
    tracing::info!(
        swept,
        marked = marked.len(),
        took_secs = started.elapsed().as_secs(),
        "cas gc pass complete"
    );
    Ok(CasSweepReport {
        swept,
        residue,
        suppressed_residue,
        torn_trees,
        expired_residue,
    })
}

/// The background sweeper: what it prunes, and how long each thing is kept.
pub struct Sweeper {
    pub db: Arc<dyn Db>,
    pub cas: Arc<dyn scarab_storage::Cas>,
    pub store: Arc<dyn ObjectStore>,
    /// The early deletions of files of one Run.
    pub file_deletions: Arc<scarab_db_postgres::PostgresDb>,
    pub clock: Arc<dyn Clock>,
    /// This replica, as the holder of the sweep's lease.
    pub owner: String,
    pub cfg: RetentionConfig,
    pub gc: GcConfig,
    /// The Depot's durable-index probe; `None` without a Depot.
    pub depot: Option<Arc<dyn DepotDurableIndex>>,
    /// The CredentialBroker journal, and the connections whose credentials
    /// are kept.
    pub plugins: Arc<dyn scarab_plugin::PluginStore>,
    /// PluginApi's expired handles and its journal.
    pub delegated_calls: Arc<dyn scarab_plugin::DelegatedCallStore>,
    /// Plugin frame sessions no longer live.
    pub frame_sessions: Arc<dyn scarab_plugin::PluginFrameSessionStore>,
    /// Where the credentials of plugin connections and the secrets of GitHub
    /// Apps are, some of them orphaned.
    pub connection_secrets: Arc<dyn scarab_secrets::SecretProvider>,
    pub step_up: StepUpStores,
    /// The leftover step Pods of finished Runs ([`crate::exec::step_pods`]);
    /// `None` when the executor is not the k8s one.
    pub step_pods: Option<crate::exec::step_pods::StepPodSweep>,
    /// Expired authorization codes; `None` when the OAuth authorization
    /// server is off.
    pub oauth: Option<Arc<dyn scarab_identity::OAuthStore>>,
    /// The registered GitHub Apps, whose secrets are kept.
    pub github_apps: Arc<dyn scarab_forge::GithubAppStore>,
    pub sign_ins: SignInRetention,
    /// Login sessions that have expired.
    pub sessions: Arc<dyn scarab_identity::SessionStore>,
    /// API tokens that expired or were revoked a while ago.
    pub api_tokens: Arc<dyn scarab_identity::ApiTokenStore>,
}

impl Sweeper {
    /// One retention pass and one CAS GC pass every `interval`, forever.
    pub fn spawn(self, interval: std::time::Duration) -> tokio::task::JoinHandle<()> {
        let Self {
            db,
            cas,
            store,
            file_deletions,
            clock,
            owner,
            cfg,
            gc,
            depot,
            plugins,
            delegated_calls,
            frame_sessions,
            connection_secrets,
            step_up,
            step_pods,
            oauth,
            github_apps,
            sign_ins,
            sessions,
            api_tokens,
        } = self;
        tokio::spawn(async move {
            let mut orphans = OrphanedConnectionSecrets::default();
            let mut app_orphans = OrphanedAppSecrets::default();
            loop {
                match sweep_retention(db.as_ref(), &store, &clock, &owner, &cfg).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(runs = n, "retention sweep pass complete"),
                    Err(e) => tracing::warn!(error = %e, "retention sweep pass failed"),
                }
                match sweep_file_deletions(
                    &file_deletions,
                    &store,
                    &clock,
                    &owner,
                    // Kept as long as the outputs.
                    &cfg.secret_inputs,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(finished = n, "retention: files deleted early"),
                    Err(e) => tracing::warn!(error = %e, "early file deletion pass failed"),
                }
                match sweep_webhook_deliveries(
                    db.as_ref(),
                    &clock,
                    &owner,
                    cfg.webhook_delivery_ttl_ms,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(deliveries = n, "retention: pruned webhook deliveries"),
                    Err(e) => tracing::warn!(error = %e, "webhook delivery prune failed"),
                }
                match sweep_uploads(db.as_ref(), &store, &clock, &owner).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(uploads = n, "retention: deleted expired uploads"),
                    Err(e) => tracing::warn!(error = %e, "upload sweep failed"),
                }
                match sweep_secret_inputs(db.as_ref(), &clock, &owner, &cfg.secret_inputs).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(values = n, "retention: deleted secret inputs"),
                    Err(e) => tracing::warn!(error = %e, "secret input sweep failed"),
                }
                match sweep_sent_outbox(db.as_ref(), &clock, &owner).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(messages = n, "retention: deleted sent messages"),
                    Err(e) => tracing::warn!(error = %e, "sent message sweep failed"),
                }
                match sweep_delegated_calls(db.as_ref(), delegated_calls.as_ref(), &clock, &owner)
                    .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(rows = n, "retention: pruned delegated calls"),
                    Err(e) => tracing::warn!(error = %e, "delegated call prune failed"),
                }
                match sweep_frame_sessions(db.as_ref(), frame_sessions.as_ref(), &clock, &owner)
                    .await
                {
                    Ok(0) => {}
                    Ok(n) => {
                        tracing::info!(sessions = n, "retention: pruned plugin frame sessions")
                    }
                    Err(e) => tracing::warn!(error = %e, "plugin frame session prune failed"),
                }
                if let Some(oauth) = &oauth {
                    match sweep_oauth_authorization_codes(
                        db.as_ref(),
                        oauth.as_ref(),
                        &clock,
                        &owner,
                    )
                    .await
                    {
                        Ok(0) => {}
                        Ok(n) => {
                            tracing::info!(codes = n, "retention: pruned OAuth authorization codes")
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "OAuth authorization code prune failed")
                        }
                    }
                }
                match sweep_sign_ins(
                    db.as_ref(),
                    sign_ins.log.as_ref(),
                    &clock,
                    &owner,
                    sign_ins.ttl_ms,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(rows = n, "retention: pruned sign-in records"),
                    Err(e) => tracing::warn!(error = %e, "sign-in record prune failed"),
                }
                match sweep_expired_sessions(db.as_ref(), sessions.as_ref(), &clock, &owner).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(sessions = n, "retention: deleted expired sessions"),
                    Err(e) => tracing::warn!(error = %e, "expired session sweep failed"),
                }
                match sweep_ended_tokens(db.as_ref(), api_tokens.as_ref(), &clock, &owner).await {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(tokens = n, "retention: deleted ended API tokens"),
                    Err(e) => tracing::warn!(error = %e, "ended API token sweep failed"),
                }
                match sweep_plugin_broker_journal(db.as_ref(), plugins.as_ref(), &clock, &owner)
                    .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(entries = n, "retention: pruned broker journal"),
                    Err(e) => tracing::warn!(error = %e, "broker journal prune failed"),
                }
                match sweep_orphaned_connection_secrets(
                    db.as_ref(),
                    plugins.as_ref(),
                    connection_secrets.as_ref(),
                    &clock,
                    &owner,
                    &mut orphans,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        credentials = n,
                        "retention: deleted orphaned plugin connection credentials"
                    ),
                    Err(e) => {
                        tracing::warn!(error = %e, "plugin connection credential sweep failed")
                    }
                }
                match sweep_orphaned_github_app_secrets(
                    db.as_ref(),
                    github_apps.as_ref(),
                    connection_secrets.as_ref(),
                    &clock,
                    &owner,
                    &mut app_orphans,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        apps = n,
                        "retention: removed the secrets of GitHub Apps no longer registered"
                    ),
                    Err(e) => tracing::warn!(error = %e, "GitHub App secret sweep failed"),
                }
                match sweep_step_up(
                    db.as_ref(),
                    step_up.challenges.as_ref(),
                    step_up.confirmations.as_ref(),
                    step_up.events.as_ref(),
                    &clock,
                    &owner,
                )
                .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(rows = n, "retention: reaped step-up rows"),
                    Err(e) => tracing::warn!(error = %e, "step-up reap failed"),
                }

                // Leftover step Pods of finished Runs (git-bug 986542a); `None`
                // when the executor is not the k8s one.
                if let Some(sweep) = &step_pods {
                    if let Err(e) = crate::exec::step_pods::sweep_step_pods(
                        &db,
                        sweep.cluster.as_ref(),
                        &clock,
                        RETENTION_LEASE,
                        RETENTION_LEASE_TTL_MS,
                        &owner,
                        sweep.grace_ms,
                    )
                    .await
                    {
                        tracing::warn!(error = %e, "step pod sweep failed");
                    }
                }
                if let Err(e) = sweep_cas(
                    db.as_ref(),
                    &cas,
                    &store,
                    &clock,
                    &owner,
                    gc,
                    depot.as_deref(),
                )
                .await
                {
                    tracing::warn!(error = %e, "cas gc pass failed");
                }
                // The pass freed its mark set: hand those pages back rather than
                // keep them until the next pass.
                crate::base::process::malloc::return_freed();
                tokio::time::sleep(interval).await;
            }
        })
    }
}
