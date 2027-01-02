//! Log pipeline (ADR-0013): step stdout/stderr → chunked, **compressed**
//! object-store blobs + a per-stream byte-offset **index in Postgres** (never
//! the bodies) → live SSE tail + full replay.
//!
//! [`LogService`] composes the two ports — `ObjectStore` (blobs) and `Db`
//! (index, stream state, value ledger) — so it lives in the server, not a
//! pure crate.
//!
//! **Writes** are fenced (git-bug 511a769): every row is appended through
//! [`LogStore::append_log_row`] under the writer's lease for that stream (the
//! store derives its resource from the stream id), and an output
//! row commits only while the ledger generation its bytes were redacted
//! with is the unit's current one. A body's object key is its content
//! address, so no PUT rewrites a committed body.
//!
//! **Redaction** (git-bug 2d78464): a unit's secret values are sealed in its
//! **value ledger** in Postgres before any of them is written where the unit
//! can read them ([`LogService::record_launch_values`]). Every replica reads
//! the ledger, all of it or nothing ([`LogService::load_values`]); a unit
//! with no ledger, or a purged one, is not ledger-complete and its source is
//! never read. The process keeps a cache of loaded ledgers, evicted after
//! [`VALUES_TTL`]: the ledger is the source.
//!
//! [`LogStore::append_log_row`]: scarab_engine::stores::LogStore::append_log_row

mod redact;
mod values;

pub(crate) use redact::redact_text_with;
pub use redact::{StreamRedactor, MIN_SUFFIX};
pub(crate) use values::AutomataLimits;
pub use values::{
    HeldIdentity, LedgerGeneration, PrepareError, ValueSet, ValuesTooLarge, CONCURRENT_BUILDS,
    MAX_VALUE_BYTES,
};

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use futures::stream::{self, BoxStream, StreamExt};

use scarab_engine::stores::LogStore;
use scarab_engine::{
    AttemptId, Db, DbError, LogAppendError, LogBody, LogChunkMeta, LogLease, LogRowKind,
    LogStreamId, LogStreamState, LogWriter, MountedValue, NewLogRow, NotStoredReason, RunId,
    StepId, Timestamp,
};
use scarab_secrets::Sealer;
use scarab_storage::ObjectStore;

use crate::base::config::AUTOMATA_BUDGET_BYTES;
use crate::base::error::ApiError;

/// Replay and live tail of a stored log as one stream, for the SSE routes.
pub mod log_stream;

/// Errors from the log pipeline's reads.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    #[error("db error: {0}")]
    Db(#[from] scarab_engine::DbError),
    #[error("object store error: {0}")]
    Store(#[from] scarab_storage::StorageError),
    #[error("gzip error: {0}")]
    Gzip(String),
    #[error(transparent)]
    Redactor(#[from] PrepareError),
}

impl From<LogError> for ApiError {
    fn from(e: LogError) -> Self {
        ApiError::LogRead(e.to_string())
    }
}

/// Why a unit's values could not be loaded.
#[derive(Debug, Clone, thiserror::Error)]
pub enum LedgerError {
    /// The unit is not ledger-complete, for a reason every replica finds:
    /// it has no `log_units` row, or its ledger was purged. Its log is not
    /// stored.
    #[error("the unit is not ledger-complete ({})", .0.as_str())]
    NotLedgerComplete(NotStoredReason),
    /// This replica could not load it (a seal it cannot open, a missing
    /// generation, a database error). Never a reason to close a stream.
    #[error("the unit's values could not be loaded here: {0}")]
    Local(String),
}

/// How long a loaded value set is kept in the process cache.
pub const VALUES_TTL: Duration = Duration::from_secs(600);

/// The text a failure cause is replaced with when the unit it is about has
/// no ledger this replica can load.
pub const CAUSE_NOT_STORED: &str =
    "the cause was not stored: it may quote secret values that could not be checked";

/// A unit's key in the process cache.
type StreamKey = (String, String, String);

/// The unit a launch of `step` creates: its current attempt.
pub fn step_unit(step: &scarab_engine::StepRun) -> Option<LogStreamId> {
    step.current_attempt()
        .map(|a| LogStreamId::new(&step.run, &step.step, &a.id))
}

fn unit_key(unit: &LogStreamId) -> StreamKey {
    (
        unit.run.0.clone(),
        unit.step.0.clone(),
        unit.attempt.0.clone(),
    )
}

/// The AEAD associated data of generation `gen` of `unit`'s ledger: a seal
/// opens only under its own unit and generation.
pub fn ledger_aad(unit: &LogStreamId, gen: i64) -> Vec<u8> {
    format!(
        "scarab-log-values/v1:{}:{}:{}:{gen}",
        unit.run.0, unit.step.0, unit.attempt.0
    )
    .into_bytes()
}

/// A body's object key: its content address, so a PUT to a key always
/// carries the same bytes and a committed body is never rewritten.
fn object_key(stream: &LogStreamId, sha256: &[u8]) -> String {
    let hex: String = sha256.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "logs/{}/{}/{}/{hex}.gz",
        stream.run.0, stream.step.0, stream.attempt.0
    )
}

/// The stream whose body is at `key`, for a key of [`object_key`].
pub(crate) fn stream_of_body(key: &str) -> Option<LogStreamId> {
    let (stream, _body) = key.strip_prefix("logs/")?.rsplit_once('/')?;
    let (step, attempt) = stream.rsplit_once('/')?;
    let (run, step) = step.split_once('/')?;
    Some(LogStreamId {
        run: RunId(run.into()),
        step: StepId(step.into()),
        attempt: AttemptId(attempt.into()),
    })
}

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    sha2::Sha256::digest(data).to_vec()
}

/// Map a **shared-service** instance `{run, take, name}` (ADR-0058) onto the log
/// pipeline's `(StepId, AttemptId)` stream key. A shared service is not a DAG
/// step, but ADR-0058 says its logs are the same best-effort tail (ADR-0013) as
/// step logs — so instead of a second pipeline it reuses this one under a stable
/// synthetic key: the `service:` prefix cannot collide with a real step id (step
/// ids are validated identifiers, no colon), and the Take maps to the attempt
/// slot so a Rerun's fresh instance keeps its own stream. Kept in one place so
/// the tail source and the read endpoint agree on the key.
pub fn service_stream_key(name: &str, take: i64) -> (StepId, AttemptId) {
    (
        StepId(format!("service:{name}")),
        AttemptId(format!("t{take}")),
    )
}

/// Map a **step sidecar** service (ADR-0058) — the `index`-th entry of a step's
/// authored `services:`, co-located in the step's Pod as container
/// `service-{index}` — onto the log pipeline's stream key. Like
/// [`service_stream_key`] this reuses the one pipeline via a synthetic step id
/// instead of a second channel: `{step}::service-{index}` cannot collide with a
/// real step id (validated identifiers carry no `:`), and the sidecar's logs are
/// stored under the step's REAL attempt id (a sidecar dies with + is re-created
/// alongside the step's Pod on every Attempt), so a per-attempt read scopes them
/// exactly like the step's own. Kept beside the step key so the tail source and
/// the read endpoint agree.
pub fn sidecar_stream_key(step: &StepId, index: usize) -> StepId {
    StepId(format!("{}::service-{index}", step.0))
}

/// The tail lease a 0.6.x server took for the same stream; a reader of a
/// stream with rows from 0.6.x checks it too.
pub fn legacy_tail_lease_resource(run: &RunId, step: &StepId, attempt: &AttemptId) -> String {
    match step.0.rsplit_once("::service-") {
        Some((owner, index)) => format!("tail:{}:{owner}:sidecar-{index}:{}", run.0, attempt.0),
        None => format!("tail:{}:{}:{}", run.0, step.0, attempt.0),
    }
}

/// How many stored value-ledger generations are sealed under a master key
/// other than `keys`' active one (git-bug 2d78464). They cannot be
/// rewrapped (the AAD binds unit and generation) and live at most a day;
/// key rotation adds them to the rows under a non-active key, so an old
/// key is not removed while a ledger still needs it.
pub async fn ledger_rows_under_nonactive_key(
    db: &dyn LogStore,
    keys: &scarab_secrets_postgres::KeySealer,
) -> Result<u64, DbError> {
    db.count_log_values_not_sealed_with(&keys.active_seal_prefix())
        .await
}

/// A loaded value set and when it was loaded.
struct Cached {
    set: Arc<ValueSet>,
    at: Instant,
}

/// Persists and streams step logs.
pub struct LogService {
    store: Arc<dyn ObjectStore>,
    db: Arc<dyn Db>,
    /// Seals and opens ledger generations: the deployment's master keys.
    sealer: Arc<dyn Sealer>,
    /// Loaded value sets by unit, evicted after [`VALUES_TTL`].
    cache: Mutex<HashMap<StreamKey, Cached>>,
    /// The lease owner of [`append`](Self::append), the test writer.
    owner: String,
    /// The process's budget and build slots for redaction automata: one
    /// `LogService` per server process.
    limits: Arc<AutomataLimits>,
    /// What a cloud identity credential's expiry is compared with: the
    /// clock that signed it.
    clock: Arc<dyn scarab_engine::Clock>,
}

impl LogService {
    /// A log service whose ledger seals under a fresh random key: what it
    /// seals opens only in this process. A server sets the deployment's
    /// sealer ([`with_sealer`](Self::with_sealer)).
    pub fn new(store: Arc<dyn ObjectStore>, db: Arc<dyn Db>) -> Self {
        Self {
            store,
            db,
            sealer: Arc::new(scarab_secrets_postgres::KeySealer::ephemeral()),
            cache: Mutex::new(HashMap::new()),
            owner: format!("logsvc-{}", uuid::Uuid::new_v4()),
            limits: Arc::new(AutomataLimits::new(AUTOMATA_BUDGET_BYTES)),
            clock: Arc::new(crate::base::clock::SystemClock),
        }
    }

    /// Judge credential expiries by `clock` (default the wall clock): the
    /// server's clock, which signs the cloud identity tokens.
    pub fn with_clock(mut self, clock: Arc<dyn scarab_engine::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Keep at most `bytes` of built redaction automata in this process
    /// (default [`AUTOMATA_BUDGET_BYTES`]). A read whose automata do not
    /// fit waits until a reader ends; it is never read without them.
    pub fn with_automata_budget(mut self, bytes: usize) -> Self {
        self.limits = Arc::new(AutomataLimits::new(bytes));
        self
    }

    /// Seal and open ledger generations with `sealer` (the master keys):
    /// every replica must use the same keys, or a replica that cannot open
    /// a seal never reads that unit's log (a local error, never a close).
    pub fn with_sealer(mut self, sealer: Arc<dyn Sealer>) -> Self {
        self.sealer = sealer;
        self
    }

    // -- value ledger ------------------------------------------------------

    /// The unit's value set: from the cache, else loaded from its ledger.
    pub async fn load_values(&self, unit: &LogStreamId) -> Result<Arc<ValueSet>, LedgerError> {
        {
            let key = unit_key(unit);
            let mut cache = self.cache.lock().unwrap();
            // An expired entry of this unit stays until the reload, which
            // keeps its automata when the generation has not moved.
            cache.retain(|k, c| *k == key || c.at.elapsed() < VALUES_TTL);
            if let Some(c) = cache.get(&key) {
                if c.at.elapsed() < VALUES_TTL {
                    return Ok(c.set.clone());
                }
            }
        }
        self.reload_values(unit).await
    }

    /// Load the unit's value set from its ledger, all of it or nothing:
    /// every generation `1..=gen` present and opened here. A unit with no
    /// row, or a purged one, is not ledger-complete (every replica finds
    /// the same); anything else that fails is local to this replica.
    pub async fn reload_values(&self, unit: &LogStreamId) -> Result<Arc<ValueSet>, LedgerError> {
        let rows = self
            .db
            .log_unit_ledger(unit)
            .await
            .map_err(|e| LedgerError::Local(e.to_string()))?;
        let Some(rows) = rows else {
            return Err(LedgerError::NotLedgerComplete(NotStoredReason::NoLedger));
        };
        if rows.unit.purged {
            self.cache.lock().unwrap().remove(&unit_key(unit));
            return Err(LedgerError::NotLedgerComplete(
                NotStoredReason::LedgerPurged,
            ));
        }
        let gen = rows.unit.gen;
        let gens: Vec<i64> = rows.generations.iter().map(|g| g.gen).collect();
        if gens != (1..=gen).collect::<Vec<_>>() {
            return Err(LedgerError::Local(format!(
                "the ledger of {}/{}/{} is at generation {gen} and holds {gens:?}",
                unit.run.0, unit.step.0, unit.attempt.0
            )));
        }
        let mut generations = Vec::new();
        for g in &rows.generations {
            let plain = self
                .sealer
                .open(&g.sealed, &ledger_aad(unit, g.gen))
                .map_err(|e| LedgerError::Local(format!("opening generation {}: {e}", g.gen)))?;
            let entries: Vec<MountedValue> = serde_json::from_slice(&plain)
                .map_err(|e| LedgerError::Local(format!("generation {}: {e}", g.gen)))?;
            generations.push(LedgerGeneration {
                gen: g.gen,
                revoked_at: g.revoked_at,
                entries,
            });
        }
        let now = self.clock.now().await.0.div_euclid(1000);
        let mut set = ValueSet::from_generations(gen, generations, self.limits.clone(), now);
        let mut cache = self.cache.lock().unwrap();
        if let Some(c) = cache.get(&unit_key(unit)) {
            set.keep_automata_of(&c.set);
        }
        let set = Arc::new(set);
        cache.insert(
            unit_key(unit),
            Cached {
                set: set.clone(),
                at: Instant::now(),
            },
        );
        drop(cache);
        Ok(set)
    }

    /// The cloud identities `unit` holds a token for (ADR-0090), as its
    /// ledger records them at its current generation, never from the cache:
    /// a peer may have refreshed them since this replica loaded the unit.
    /// A unit with no ledger holds none.
    pub async fn held_identity_tokens(
        &self,
        unit: &LogStreamId,
    ) -> Result<Vec<HeldIdentity>, LedgerError> {
        match self.reload_values(unit).await {
            Ok(set) => Ok(set.newest_identity_tokens()),
            Err(LedgerError::NotLedgerComplete(NotStoredReason::NoLedger)) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Record in `unit`'s ledger that a refresh stopped renewing each of
    /// `stopped` for the rest of the Attempt, as one generation of
    /// [`MountedValueKind::CloudIdentityStopped`](scarab_engine::MountedValueKind::CloudIdentityStopped)
    /// entries with no value: [`held_identity_tokens`](Self::held_identity_tokens)
    /// leaves them out from then on, on every replica. Nothing to record
    /// writes nothing.
    pub async fn record_identity_stops(
        &self,
        unit: &LogStreamId,
        stopped: &[scarab_engine::MountedIdentity],
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        if stopped.is_empty() {
            return Ok(());
        }
        let entries = stopped
            .iter()
            .map(|identity| MountedValue {
                kind: scarab_engine::MountedValueKind::CloudIdentityStopped,
                value: Vec::new(),
                repo: None,
                minted: None,
                identity: Some(identity.clone()),
            })
            .collect();
        self.record_launch_values(unit, None, entries, now).await?;
        Ok(())
    }

    /// Record the values a launch of `unit` mounts, or a refresh of its
    /// cloud identity tokens writes, before any of them is written where
    /// the unit can read them (I7): upsert the unit's row
    /// (with `handle`), and when `values` adds anything to the ledger's
    /// union, seal `values` as the next generation. Returns the set the
    /// unit has after it. A purged unit or a ledger this replica cannot
    /// load fails the launch.
    pub async fn record_launch_values(
        &self,
        unit: &LogStreamId,
        handle: Option<&str>,
        values: Vec<MountedValue>,
        now: Timestamp,
    ) -> Result<Arc<ValueSet>, LedgerError> {
        for _ in 0..4 {
            let current = match self.reload_values(unit).await {
                Ok(set) => Some(set),
                Err(LedgerError::NotLedgerComplete(NotStoredReason::NoLedger)) => None,
                Err(e) => return Err(e),
            };
            let gen = current.as_ref().map_or(0, |c| c.gen);
            let adds = values.iter().any(|v| {
                !current
                    .as_ref()
                    .is_some_and(|c| c.values.contains(&v.value))
            });
            let sealed = if adds {
                let json =
                    serde_json::to_vec(&values).map_err(|e| LedgerError::Local(e.to_string()))?;
                Some(
                    self.sealer
                        .seal(&json, &ledger_aad(unit, gen + 1))
                        .map_err(|e| LedgerError::Local(format!("sealing: {e}")))?,
                )
            } else {
                None
            };
            match self
                .db
                .write_log_unit(unit, handle, gen, sealed.as_deref(), now)
                .await
            {
                Ok(_) => return self.reload_values(unit).await,
                // Another launch wrote a generation since the load: again.
                Err(DbError::Conflict) => continue,
                Err(e) => return Err(LedgerError::Local(e.to_string())),
            }
        }
        Err(LedgerError::Local(
            "the ledger kept changing under this launch".into(),
        ))
    }

    /// Redact a failure cause or infra message about the unit behind
    /// `handle` with that unit's ledger (I10), read at its current
    /// generation, never from the cache: a peer may have recorded a token
    /// since this replica loaded the unit. A unit with no ledger this
    /// replica can load gets [`CAUSE_NOT_STORED`] in place of the text.
    /// Lossy on invalid UTF-8: a diagnostic is for reading.
    pub async fn redact_text_for_handle(&self, handle: &str, text: &str) -> String {
        let unit = match self.db.log_unit_by_handle(handle).await {
            Ok(Some(unit)) => unit,
            _ => return CAUSE_NOT_STORED.to_string(),
        };
        self.redact_text_for_unit(&unit, text).await
    }

    /// [`redact_text_for_handle`](Self::redact_text_for_handle) for a unit
    /// whose handle is not known, as after a failed launch.
    pub async fn redact_text_for_unit(&self, unit: &LogStreamId, text: &str) -> String {
        match self.reload_values(unit).await {
            Ok(set) => match set.text_automaton().await {
                Ok(trie) => redact_text_with(&trie, text),
                Err(_) => CAUSE_NOT_STORED.to_string(),
            },
            Err(_) => CAUSE_NOT_STORED.to_string(),
        }
    }

    /// Purge `unit`'s ledger if every one of its `stream_count` streams is
    /// terminal (a stream that has stored nothing yet is not), it has
    /// settled, and every minted token in it was revoked (or it holds none:
    /// `values`, when it is the ledger's current generation). The purge
    /// happens only at the generation read here, so one a late launch
    /// writes meanwhile is kept and revoked later. Best-effort: the purge
    /// sweep covers what this misses.
    pub async fn purge_if_done(&self, unit: &LogStreamId, values: Option<&ValueSet>) {
        let Ok(Some(rows)) = self.db.log_unit_ledger(unit).await else {
            return;
        };
        let revoked = rows.unit.revoke_attempted_at.is_some()
            || values
                .is_some_and(|v| v.gen() == rows.unit.gen && v.minted_forge_tokens().is_empty());
        if rows.unit.purged || rows.unit.settled_at.is_none() || !revoked {
            return;
        }
        if !matches!(self.db.log_unit_streams_all_terminal(unit).await, Ok(true)) {
            return;
        }
        match self.purge_unit(unit, rows.unit.gen).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!("log ledger: a generation was written since the purge was decided; the sweep revokes and purges it");
            }
            Err(e) => {
                tracing::debug!(error = %e, "log ledger: purge after the last stream closed failed; the sweep retries");
            }
        }
    }

    /// Drop `unit` from the process cache.
    pub fn forget_values(&self, unit: &LogStreamId) {
        self.cache.lock().unwrap().remove(&unit_key(unit));
    }

    // -- log units: launch, revocation, purge -----------------------------

    /// Record how many streams `unit` has (its main stream and one per
    /// sidecar service), before its launch writes anything the unit can
    /// read: its ledger is purged only once each of them is terminal.
    pub async fn record_unit_streams(&self, unit: &LogStreamId, count: i32) -> Result<(), DbError> {
        self.db.set_log_unit_stream_count(unit, count).await
    }

    /// Record `handle` as the handle of `unit`, once the backend launched it
    /// under a handle its launch did not know beforehand.
    pub async fn record_unit_handle(
        &self,
        unit: &LogStreamId,
        handle: &str,
        now: Timestamp,
    ) -> Result<(), DbError> {
        self.db
            .write_log_unit(unit, Some(handle), 0, None, now)
            .await
            .map(|_| ())
    }

    /// Record that the unit behind `handle` started (first write wins). A
    /// handle with no unit row (an earlier version launched it) has nothing
    /// to record.
    pub async fn record_unit_started(&self, handle: &str, at: Timestamp) -> Result<(), DbError> {
        match self.db.log_unit_by_handle(handle).await? {
            Some(unit) => self.db.mark_log_unit_started(&unit, at).await,
            None => Ok(()),
        }
    }

    /// The unit behind `handle` while its revocation is not recorded yet:
    /// `None` when the handle has no unit, a replica recorded the unit
    /// revoked already, or the store could not be read.
    pub async fn unit_to_revoke(&self, handle: &str) -> Option<LogStreamId> {
        let unit = self.db.log_unit_by_handle(handle).await.ok()??;
        let revoked = matches!(
            self.db.log_unit_ledger(&unit).await,
            Ok(Some(l)) if l.unit.revoke_attempted_at.is_some()
        );
        (!revoked).then_some(unit)
    }

    /// Record that every revocation of `unit`'s minted tokens succeeded.
    pub async fn mark_unit_revoked(
        &self,
        unit: &LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.db.mark_log_unit_revoked(unit, at).await
    }

    /// Record that every minted token of generation `gen` of `unit`'s
    /// ledger ended, so it is never revoked again.
    pub async fn mark_generation_revoked(
        &self,
        unit: &LogStreamId,
        gen: i64,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.db.mark_log_generation_revoked(unit, gen, at).await
    }

    /// Record a failed revocation of `unit`'s tokens by the ledger sweep: it
    /// backs off before it is tried again.
    pub async fn record_revoke_failure(
        &self,
        unit: &LogStreamId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        self.db.record_log_unit_revoke_failure(unit, now).await
    }

    /// Up to `limit` units the ledger sweep may purge at `now`, oldest
    /// first; a unit whose revocation is backing off is left out unless its
    /// oldest generation is older than `hard_cap_ms`.
    pub async fn units_to_purge(
        &self,
        now: Timestamp,
        hard_cap_ms: i64,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PurgeCandidate>, DbError> {
        self.db.log_units_to_purge(now, hard_cap_ms, limit).await
    }

    /// Purge `unit`'s ledger through generation `through_gen` and drop it
    /// from the process cache. `false` when nothing was purged: a later
    /// generation was written since (a late launch), or the unit has no
    /// ledger left.
    pub async fn purge_unit(&self, unit: &LogStreamId, through_gen: i64) -> Result<bool, DbError> {
        let purged = self.db.purge_log_unit(unit, through_gen).await?;
        if purged {
            self.forget_values(unit);
        }
        Ok(purged)
    }

    /// A redactor for one read of a part of `values`' unit. Its automata
    /// are built within the process budget, waiting for room, off the
    /// async workers when large. A set over [`MAX_VALUE_BYTES`] gets none
    /// (its log is not stored); a build that fails is an error (the read
    /// fails and is retried).
    pub async fn stream_redactor(
        &self,
        values: Arc<ValueSet>,
    ) -> Result<StreamRedactor, PrepareError> {
        StreamRedactor::prepared(values, MIN_SUFFIX).await
    }

    // -- fenced writes -----------------------------------------------------

    /// Store `bytes` (already redacted with generation `values_gen`) as one
    /// output row of `stream`, fenced on `writer`: compress → object store
    /// under its content address, then the index row. `then` sets the
    /// stream's state in the same transaction.
    pub async fn append_output(
        &self,
        stream: &LogStreamId,
        bytes: &[u8],
        values_gen: i64,
        writer: &LogWriter,
        then: Option<LogStreamState>,
        now: Timestamp,
    ) -> Result<LogChunkMeta, LogAppendError> {
        let digest = sha256(bytes);
        let key = object_key(stream, &digest);
        let compressed =
            gzip(bytes).map_err(|e| LogAppendError::Db(DbError::Other(format!("gzip: {e}"))))?;
        self.store
            .put(&key, compressed)
            .await
            .map_err(|e| LogAppendError::Db(DbError::Other(format!("object store: {e}"))))?;
        let mut row = NewLogRow::output(
            LogBody {
                object_key: key,
                len: bytes.len() as u64,
                sha256: digest,
            },
            values_gen,
        );
        row.then = then;
        self.db.append_log_row(stream, &row, writer, now).await
    }

    /// Append a marker row to `stream`, fenced on `writer`.
    pub async fn append_marker(
        &self,
        stream: &LogStreamId,
        kind: LogRowKind,
        reason: Option<NotStoredReason>,
        writer: &LogWriter,
        then: Option<LogStreamState>,
        now: Timestamp,
    ) -> Result<LogChunkMeta, LogAppendError> {
        let mut row = NewLogRow::marker(kind, reason);
        row.then = then;
        self.db.append_log_row(stream, &row, writer, now).await
    }

    /// Append one chunk the way a tail does, for tests and tools that feed
    /// the pipeline directly: under the stream's append lease (not its tail
    /// lease), taken for the one write and let go after it, after
    /// giving the stream's unit a ledger (with no values) if it has none,
    /// redacted with the unit's current values. Not a production path.
    pub async fn append(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        chunk: &[u8],
    ) -> Result<LogChunkMeta, LogError> {
        let stream = LogStreamId::new(run, step, attempt);
        let unit = stream.unit();
        let other = |e: String| LogError::Db(DbError::Other(e));
        let values = match self.load_values(&unit).await {
            Ok(v) => v,
            Err(LedgerError::NotLedgerComplete(NotStoredReason::NoLedger)) => self
                .record_launch_values(&unit, None, Vec::new(), Timestamp(0))
                .await
                .map_err(|e| other(e.to_string()))?,
            Err(e) => return Err(other(e.to_string())),
        };
        // Its own lease, not the tail lease: a reader of the log takes a
        // live tail lease to mean the log is still being stored.
        let resource = LogLease::Append.resource(&stream);
        let lease = self.db.lease(&resource, &self.owner, 45_000).await?;
        let writer = LogWriter::holding(
            LogLease::Append,
            &lease
                .held_by(&resource, &self.owner)
                .ok_or(LogError::Db(DbError::NotLeader))?,
        );
        let mut redactor = self.stream_redactor(values.clone()).await?;
        let mut out = redactor.push(chunk);
        out.extend(redactor.finish_confirmed());
        let appended = self
            .append_output(&stream, &out, values.gen, &writer, None, Timestamp(0))
            .await
            .map_err(|e| other(e.to_string()));
        // A one-shot writer: let the lease go (owner and term stay, so a
        // concurrent call of this service still appends), so another
        // writer of the stream (a test's `seed_log_row`) can take it.
        let _ = self.db.release_lease(&resource, &self.owner).await;
        appended
    }

    // -- reads -------------------------------------------------------------

    /// Whether any output row of the stream is stored, by any replica.
    pub async fn has_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<bool, LogError> {
        Ok(self
            .db
            .log_chunks(run, step, attempt)
            .await?
            .iter()
            .any(|c| c.is_output()))
    }

    /// A stream's index, output and marker rows, in `seq` order (durable,
    /// replica-agnostic: ADR-0051). Metadata only; the bodies stay in the
    /// object store.
    pub async fn chunks(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Vec<LogChunkMeta>, LogError> {
        Ok(self.db.log_chunks(run, step, attempt).await?)
    }

    /// The rows of [`Self::chunks`] with `seq >= from_seq`: what a live poll
    /// has not read yet.
    pub async fn chunks_from(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        from_seq: u64,
    ) -> Result<Vec<LogChunkMeta>, LogError> {
        Ok(self
            .db
            .log_chunks_from(run, step, attempt, from_seq)
            .await?)
    }

    /// Fetch and decompress one output row's body. A marker has none.
    pub async fn read_chunk(&self, meta: &LogChunkMeta) -> Result<Vec<u8>, LogError> {
        let Some(key) = &meta.object_key else {
            return Ok(Vec::new());
        };
        let blob = self.store.get(key).await?;
        gunzip(&blob).map_err(|e| LogError::Gzip(e.to_string()))
    }

    /// Fetch and decompress the bodies of `chunks`, in the order given, with
    /// up to [`PREFETCH_CHUNKS`] fetches in flight. A marker row yields an
    /// empty body. At most [`PREFETCH_CHUNKS`] bodies are held ahead of the
    /// reader.
    pub fn read_chunks(
        &self,
        chunks: Vec<LogChunkMeta>,
    ) -> BoxStream<'static, Result<Vec<u8>, LogError>> {
        let store = self.store.clone();
        stream::iter(chunks)
            .map(move |c| {
                let store = store.clone();
                async move {
                    let Some(key) = &c.object_key else {
                        return Ok(Vec::new());
                    };
                    let blob = store.get(key).await?;
                    gunzip(&blob).map_err(|e| LogError::Gzip(e.to_string()))
                }
            })
            .buffered(PREFETCH_CHUNKS)
            .boxed()
    }

    /// A stream's whole log in one buffer, a marker row written as the raw
    /// download writes it (`\n[scarab] <text>\n`). For tests and small
    /// reads; the HTTP routes stream it.
    pub async fn read_all(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Vec<u8>, LogError> {
        let rows = self.chunks(run, step, attempt).await?;
        let mut out = Vec::new();
        let mut bodies = self.read_chunks(rows.clone());
        for row in rows {
            let body = bodies.next().await.unwrap_or(Ok(Vec::new()))?;
            if row.is_output() {
                out.extend(body);
            } else {
                out.extend(marker_line(&row));
            }
        }
        Ok(out)
    }

    /// The stored output bytes only, as `?markers=none` returns them.
    pub async fn read_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Vec<u8>, LogError> {
        let rows: Vec<_> = self
            .chunks(run, step, attempt)
            .await?
            .into_iter()
            .filter(|r| r.is_output())
            .collect();
        let mut out = Vec::new();
        let mut bodies = self.read_chunks(rows);
        while let Some(body) = bodies.next().await {
            out.extend(body?);
        }
        Ok(out)
    }
}

/// A marker row as a raw download writes it: `\n[scarab] <text>\n`.
pub fn marker_line(row: &LogChunkMeta) -> Vec<u8> {
    format!(
        "\n[scarab] {}\n",
        scarab_engine::marker_text(row.kind, row.reason)
    )
    .into_bytes()
}

/// Chunk bodies a reader of a stored log fetches ahead of what it has used
/// ([`LogService::read_chunks`]).
pub const PREFETCH_CHUNKS: usize = 16;

fn gzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut e = GzEncoder::new(Vec::new(), Compression::default());
    e.write_all(data)?;
    e.finish()
}

fn gunzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut d = GzDecoder::new(data);
    let mut out = Vec::new();
    d.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Arc;

    use scarab_engine::{Db, LogStreamId, MountedValue, StepId, Timestamp};

    use super::*;
    use crate::base::config::AUTOMATA_BUDGET_BYTES;
    use crate::logs::values::CONCURRENT_BUILDS;
    use scarab_engine::MountedValueKind;

    /// A log service over in-memory stores and the ledgers of `units`
    /// (one value each), with an automata budget of `budget` bytes.
    pub(crate) async fn service_with(
        budget: usize,
        units: &[(&str, &[u8])],
    ) -> (LogService, Vec<LogStreamId>) {
        use scarab_engine::{AttemptId, RunId, RunStatus};
        let db = Arc::new(scarab_testkit::InMemoryDb::new());
        let run_id = RunId("r1".into());
        db.seed_run(&run_id, RunStatus::Running);
        let store = Arc::new(scarab_testkit::InMemoryObjectStore::default());
        let logs = LogService::new(store, db.clone() as Arc<dyn Db>).with_automata_budget(budget);
        let mut ids = Vec::new();
        for (step, value) in units {
            let unit = LogStreamId::new(&run_id, &StepId((*step).into()), &AttemptId("a1".into()));
            logs.record_launch_values(
                &unit,
                Some(&format!("pod-{step}")),
                vec![MountedValue {
                    kind: MountedValueKind::Secret,
                    value: value.to_vec(),
                    repo: None,
                    minted: None,
                    identity: None,
                }],
                Timestamp(0),
            )
            .await
            .unwrap();
            ids.push(unit);
        }
        (logs, ids)
    }

    /// A backend that quotes a secret value in its launch error: the error,
    /// which the Run page shows, comes back without it and of the same kind.
    ///
    /// Kills: a launch error passed on as the backend wrote it; one looked up
    /// by a handle no failed launch has stored.
    #[tokio::test]
    async fn a_launch_error_carries_no_value_of_the_unit() {
        use scarab_engine::ports::Executor;
        use scarab_engine::{Attempt, AttemptOutcome, ExecError, StepRun, StepSpec, StepStatus};
        let (logs, units) =
            service_with(AUTOMATA_BUDGET_BYTES, &[("build", b"s3cr3t-value")]).await;
        let step = StepRun {
            run: units[0].run.clone(),
            step: units[0].step.clone(),
            status: StepStatus::Running,
            attempts: vec![Attempt {
                id: units[0].attempt.clone(),
                started_at: Timestamp(0),
                failure: None,
                failure_detail: None,
                outcome: AttemptOutcome::Running,
                exit_code: None,
                allowed_failure: false,
            }],
            needs: Vec::new(),
            gate_kind: None,
            check_lane: None,
            key: None,
        };
        let spec: StepSpec =
            serde_json::from_value(serde_json::json!({"image": "i", "command": [], "env": []}))
                .unwrap();
        let backend = Arc::new(scarab_testkit::FakeExecutor::new());
        backend.fail_launches([
            ExecError::Launch("env s3cr3t-value is bad".into()),
            ExecError::Refused("env s3cr3t-value is denied".into()),
        ]);
        let ledger = crate::exec::log_ledger::RedactionLedgerExecutor::new(
            backend,
            Arc::new(logs),
            Arc::new(scarab_testkit::FakeClock::new(0)),
        );
        let failed = ledger.launch(&step, &spec).await.unwrap_err();
        assert!(
            matches!(&failed, ExecError::Launch(t) if t == "env *** is bad"),
            "{failed}"
        );
        let refused = ledger.launch(&step, &spec).await.unwrap_err();
        assert!(
            matches!(&refused, ExecError::Refused(t) if t == "env *** is denied"),
            "{refused}"
        );
    }

    /// The automata live only while a reader holds them: a launch builds
    /// none, a failure cause builds the trie only and frees it, a stream
    /// redactor holds both (shared with a reload of the same generation)
    /// and the last one to end frees them and their budget, while the
    /// cache keeps the values. Kills: building in `from_generations`; the
    /// suffix automaton built for a text; the cache keeping automata alive
    /// for its TTL; a budget share not given back.
    #[tokio::test]
    async fn automata_live_while_a_reader_holds_them() {
        let (logs, units) =
            service_with(AUTOMATA_BUDGET_BYTES, &[("build", b"s3cr3t-value")]).await;
        let unit = &units[0];
        let full = logs.limits.budget.available_permits();
        let cached = logs.load_values(unit).await.unwrap();
        assert_eq!(cached.built(), (false, false), "a launch builds nothing");
        assert_eq!(
            logs.redact_text_for_handle("pod-build", "pull failed: s3cr3t-value")
                .await,
            "pull failed: ***"
        );
        assert_eq!(cached.built(), (false, false), "a cause frees its trie");
        let trie = cached.text_automaton().await.unwrap();
        assert_eq!(cached.built(), (true, false), "a text builds the trie only");
        drop(trie);
        let mut r = logs.stream_redactor(cached.clone()).await.unwrap();
        assert_eq!(cached.built(), (true, true));
        assert!(logs.limits.budget.available_permits() < full);
        assert_eq!(r.push(b"x s3cr3t-value y"), b"x *** y");
        let reloaded = logs.reload_values(unit).await.unwrap();
        assert!(!Arc::ptr_eq(&reloaded, &cached));
        assert!(
            reloaded.shares_automata_with(&cached),
            "same generation, same automata"
        );
        let second = logs.stream_redactor(reloaded.clone()).await.unwrap();
        drop(r);
        assert_eq!(reloaded.built(), (true, true), "a reader still holds them");
        drop(second);
        assert_eq!(
            reloaded.built(),
            (false, false),
            "the last reader freed them"
        );
        assert_eq!(logs.limits.budget.available_permits(), full);
        assert!(
            Arc::ptr_eq(&logs.load_values(unit).await.unwrap(), &reloaded),
            "the cache keeps the values"
        );
    }

    /// A build waits for room in the process budget and goes ahead when a
    /// reader ends; it never reads without its automata. The budget here
    /// fits one unit's automata. Kills: no budget; a budget that lets a
    /// build through unredacted or without a reservation.
    #[tokio::test]
    async fn a_build_waits_for_room_in_the_budget() {
        let (logs, units) =
            service_with(1024, &[("a", b"s3cr3t-value"), ("b", b"other-secret")]).await;
        let a = logs.load_values(&units[0]).await.unwrap();
        let b = logs.load_values(&units[1]).await.unwrap();
        let first = logs.stream_redactor(a).await.unwrap();
        assert_eq!(logs.limits.budget.available_permits(), 0);
        let mut waiting = Box::pin(logs.stream_redactor(b.clone()));
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "the budget is full"
        );
        // The waiter took no budget (it holds `b`'s cells while it waits,
        // so `built()` cannot read them): it still waits.
        assert!(futures::poll!(&mut waiting).is_pending(), "still full");
        assert_eq!(logs.limits.budget.available_permits(), 0);
        drop(first);
        let mut second = waiting.await.unwrap();
        assert_eq!(second.push(b"x other-secret y"), b"x *** y");
    }

    /// At most [`CONCURRENT_BUILDS`] builds run at once: a build waits for
    /// a slot. Kills: unbounded concurrent builds.
    #[tokio::test]
    async fn a_build_waits_for_a_build_slot() {
        let (logs, units) = service_with(AUTOMATA_BUDGET_BYTES, &[("a", b"s3cr3t-value")]).await;
        let a = logs.load_values(&units[0]).await.unwrap();
        let slots = logs
            .limits
            .builds
            .acquire_many(CONCURRENT_BUILDS as u32)
            .await
            .unwrap();
        let mut waiting = Box::pin(logs.stream_redactor(a.clone()));
        assert!(futures::poll!(&mut waiting).is_pending(), "no build slot");
        drop(slots);
        let mut r = waiting.await.unwrap();
        assert_eq!(r.push(b"s3cr3t-value\n"), b"***\n");
    }

    #[test]
    fn sidecar_stream_key_namespaces_by_step_and_index() {
        assert_eq!(
            sidecar_stream_key(&StepId("test".into()), 0).0,
            "test::service-0"
        );
        assert_ne!(
            sidecar_stream_key(&StepId("build".into()), 0).0,
            sidecar_stream_key(&StepId("build".into()), 1).0,
        );
    }
}
