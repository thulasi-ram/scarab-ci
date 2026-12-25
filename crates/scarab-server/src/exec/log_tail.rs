//! Log **source** wiring (ADR-0013): read a unit's container log into the
//! [`LogService`] store, fenced, redacted with the unit's value ledger.
//!
//! The source is the executor's followed log read ([`Executor::log_stream`]
//! and its sidecar and service forms), an agentless control-plane pull,
//! separate from the acked results channel (ADR-0042): logs are best-effort,
//! so a failed or dropped tail never fails the run.
//!
//! One read of a stream (git-bug 511a769, 2d78464, 93b7733, 772c34f,
//! 85b29e0):
//! 1. claims the stream's tail lease; every row it appends is fenced on that
//!    term ([`LogStore::append_log_row`]);
//! 2. loads the unit's value ledger, all of it or nothing. A unit with no
//!    ledger, a purged one, one whose values are over
//!    [`crate::logs::MAX_VALUE_BYTES`], or a source that answers
//!    [`ExecError::NotLedgerComplete`] gets one `not_stored` marker and the
//!    stream is closed: no source byte is read;
//! 3. reads the source from its first byte, redacts it as one stream, and
//!    compares it with the stream's **current part** (the output rows after
//!    the newest `source_restarted` row) by the digests of those rows. A
//!    difference stores a `source_restarted` row and the whole source again;
//!    what follows the part is appended;
//! 4. on a clean end, asks the backend whether the container ended
//!    ([`Executor::log_source_state`]): only a confirmed end completes the
//!    stream; a dropped connection is a broken read, retried.
//!
//! Markers are rows with a `kind`, never bodies, so nothing a step prints
//! changes how its log is stored.
//!
//! [`LogStore::append_log_row`]: scarab_engine::stores::LogStore::append_log_row

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt;
use scarab_engine::stores::LeaseStore;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Db, ExecError, Executor, LogAppendError, LogChunkMeta,
    LogChunks, LogFrom, LogLease, LogRowKind, LogSourceRef, LogSourceState, LogStreamId,
    LogStreamState, LogWriter, NotStoredReason, RunId, StepId, StepRun, StepStatus, Timestamp,
};

use crate::logs::{LedgerError, LogError, LogService, PrepareError, StreamRedactor};

/// Errors from [`pump_log_stream`].
#[derive(Debug, thiserror::Error)]
pub enum LogTailError {
    #[error("executor error: {0}")]
    Exec(#[from] scarab_engine::ExecError),
    #[error("log pipeline error: {0}")]
    Log(#[from] LogError),
    #[error("log append refused: {0}")]
    Append(#[from] LogAppendError),
    #[error("{0}")]
    Ledger(#[from] LedgerError),
}

/// Bytes a log tail gathers before it stores them as one row.
pub const TAIL_CHUNK_BYTES: usize = 256 * 1024;

/// The longest a log tail holds bytes it has read before it stores them, so
/// a live viewer sees a quiet step's output within this time.
pub const TAIL_FLUSH_INTERVAL: Duration = Duration::from_millis(250);

/// The tail-lease TTL (ADR-0051): long enough to survive a slow tick, short
/// enough that a crashed replica's streams are read again within a minute.
const TAIL_LEASE_TTL_MS: i64 = 45_000;

/// How much longer than the retry backoff a tail lease lasts once its read
/// has ended (see [`give_up_lease`]).
const TAIL_DONE_MARGIN: Duration = Duration::from_secs(2);

/// How long a step Pod may sit in a benign pre-start state before the quiet
/// retry loop is reported (c653742).
const NOT_READY_GRACE: Duration = Duration::from_secs(180);

/// Once past [`NOT_READY_GRACE`], restate a stuck tail at most this often.
const STUCK_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// How often the settle pass and the pending-final-read query run.
const SWEEP_EVERY: Duration = Duration::from_secs(30);

/// The longest wait before reading again a container that waits to start
/// again (the kubelet's crash-loop backoff reaches 5 minutes).
const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Units per leg of one pending-final-read pass.
const PENDING_PAGE: u32 = 64;

/// How long a unit's ledger may be kept, measured from its oldest
/// generation, once the unit is not running: the longest step timeout, the
/// provisioning deadline and an hour.
const LEDGER_HARD_CAP_MS: i64 = (scarab_pipeline::MAX_STEP_TIMEOUT_SECS as i64
    + scarab_engine::PROVISIONING_DEADLINE_SECS as i64
    + 3600)
    * 1000;

/// Timing of the read state machine. [`TailTiming::default`] is production;
/// tests shorten it.
#[derive(Debug, Clone, Copy)]
pub struct TailTiming {
    /// Wait before re-reading a stream whose live read failed or ended
    /// unconfirmed.
    pub retry_backoff: Duration,
    /// The first and longest wait between final reads (doubling).
    pub final_backoff: Duration,
    pub final_backoff_max: Duration,
    /// After a clean end, how long the state is polled for the container's
    /// end, and how often.
    pub end_wait: Duration,
    pub end_poll: Duration,
    /// How much later than the clean end a container may have finished and
    /// still confirm it (backend clock against this server's).
    pub end_skew_ms: i64,
    /// A read of an ended unit with no byte for this long asks the state.
    pub idle: Duration,
    /// How long final reads may fail before the stream is closed.
    pub final_budget_ms: i64,
}

impl Default for TailTiming {
    fn default() -> Self {
        Self {
            retry_backoff: Duration::from_secs(3),
            final_backoff: Duration::from_secs(3),
            final_backoff_max: Duration::from_secs(60),
            end_wait: Duration::from_secs(10),
            end_poll: Duration::from_millis(500),
            end_skew_ms: 2_000,
            idle: Duration::from_secs(10),
            final_budget_ms: 30 * 60 * 1000,
        }
    }
}

/// The unit whose log a tail reads.
#[derive(Clone)]
enum TailSource {
    Step(StepRun),
    Service(scarab_engine::ports::ExecHandle),
    /// The `index`-th sidecar service of `step`: container `service-{index}`
    /// in the step's own Pod.
    Sidecar {
        step: StepRun,
        index: usize,
    },
}

impl TailSource {
    fn source_ref(&self) -> LogSourceRef {
        match self {
            TailSource::Step(step) => LogSourceRef::Step(step.clone()),
            TailSource::Service(h) => LogSourceRef::Service(h.clone()),
            TailSource::Sidecar { step, index } => LogSourceRef::Sidecar {
                step: step.clone(),
                container: format!("service-{index}"),
            },
        }
    }

    async fn open(&self, executor: &dyn Executor) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        match self {
            TailSource::Step(step) => executor.log_stream(step, LogFrom::Start).await,
            TailSource::Service(h) => executor.service_log_stream(h, LogFrom::Start).await,
            TailSource::Sidecar { step, index } => {
                executor
                    .sidecar_log_stream(step, &format!("service-{index}"), LogFrom::Start)
                    .await
            }
        }
    }
}

/// A step run with one attempt, rebuilt from a unit id: what the executor
/// needs to address the unit's Pod.
fn step_run_of(unit: &LogStreamId) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: unit.run.clone(),
        step: unit.step.clone(),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: unit.attempt.clone(),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Set when a stream's unit leaves `Running` while a live read of it is in
/// flight: the read then applies the idle rule.
#[derive(Default)]
struct EndSignal(AtomicBool);

/// A fence tailed while its unit ran and not terminal yet: how to read it
/// once more after the unit ends.
#[derive(Clone)]
struct OpenTail {
    source: TailSource,
    signal: Arc<EndSignal>,
}

#[derive(Default)]
struct TailState {
    /// Fences with a read in flight.
    active: HashSet<LogStreamId>,
    /// Fences found terminal (`complete` or `closed`), or with no log source:
    /// not read again by this process while it ensures them. A fence no
    /// pass ensures is forgotten; its `log_streams` row answers for it.
    done: HashSet<LogStreamId>,
    retry_at: HashMap<LogStreamId, Instant>,
    /// The wait before the next final read of a fence (doubling).
    final_backoff: HashMap<LogStreamId, Duration>,
    /// The wait before reading a container that ended and waits to start
    /// again (a crash loop), doubling from the retry backoff.
    restart_backoff: HashMap<LogStreamId, Duration>,
    open: HashMap<LogStreamId, OpenTail>,
    /// Fences ensured since the last [`LogTailer::end_pass`].
    seen: HashSet<LogStreamId>,
    not_ready: HashMap<LogStreamId, NotReady>,
}

/// A tail parked in a benign pre-start state: since when, and when it was
/// last reported.
#[derive(Clone, Copy)]
struct NotReady {
    since: Instant,
    last_warn: Option<Instant>,
}

/// Spawns and tracks per-stream log reads. The converged driver calls
/// [`ensure`](LogTailer::ensure) (and its sidecar and service forms) for
/// every running unit each tick, then [`end_pass`](LogTailer::end_pass).
pub struct LogTailer {
    executor: Arc<dyn Executor>,
    logs: Arc<LogService>,
    db: Arc<dyn Db>,
    /// This process's lease owner id.
    owner: String,
    timing: TailTiming,
    state: Arc<Mutex<TailState>>,
    last_sweep: Mutex<Option<Instant>>,
    /// Where the next pending-final-read pass resumes.
    pending_cursor: Mutex<scarab_engine::PendingReadCursor>,
}

impl LogTailer {
    /// A tailer reading `executor`'s units into `logs`, holding tail leases
    /// (ADR-0051) in `db`, the store `logs` writes to.
    pub fn new(executor: Arc<dyn Executor>, logs: Arc<LogService>, db: Arc<dyn Db>) -> Self {
        Self {
            executor,
            db,
            logs,
            owner: format!("tail-{}", uuid::Uuid::new_v4()),
            timing: TailTiming::default(),
            state: Arc::new(Mutex::new(TailState::default())),
            last_sweep: Mutex::new(None),
            pending_cursor: Mutex::new(Default::default()),
        }
    }

    /// Wait `backoff` instead of the default before re-reading a stream
    /// whose last read failed (and as the first final-read backoff).
    pub fn with_retry_backoff(mut self, backoff: Duration) -> Self {
        self.timing.retry_backoff = backoff;
        self.timing.final_backoff = backoff;
        self.timing.final_backoff_max = self.timing.final_backoff_max.max(backoff);
        self
    }

    /// Use `timing` for the read state machine (tests).
    pub fn with_timing(mut self, timing: TailTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Take tail leases (ADR-0051) as `owner` (a fresh id by default): every
    /// read holds the stream's lease and every row it appends is fenced on
    /// its term.
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    /// Ensure a read runs for `step`'s current attempt. Idempotent per
    /// stream; a step with no attempt yet is a no-op.
    pub fn ensure(&self, step: &StepRun) {
        let Some(attempt) = step.current_attempt() else {
            return;
        };
        let fence = LogStreamId::new(&step.run, &step.step, &attempt.id);
        self.spawn_tail(fence, TailSource::Step(step.clone()), false);
    }

    /// Ensure a read runs for a **shared service** instance (ADR-0058).
    pub fn ensure_service(&self, run: &RunId, take: i64, name: &str, handle: &str) {
        let (step, attempt) = crate::logs::service_stream_key(name, take);
        let fence = LogStreamId::new(run, &step, &attempt);
        self.spawn_tail(
            fence,
            TailSource::Service(scarab_engine::ports::ExecHandle(handle.to_string())),
            false,
        );
    }

    /// Ensure a read runs for the `index`-th **sidecar service** of `step`.
    pub fn ensure_sidecar(&self, step: &StepRun, index: usize) {
        let Some(attempt) = step.current_attempt() else {
            return;
        };
        let syn = crate::logs::sidecar_stream_key(&step.step, index);
        let fence = LogStreamId::new(&step.run, &syn, &attempt.id);
        self.spawn_tail(
            fence,
            TailSource::Sidecar {
                step: step.clone(),
                index,
            },
            false,
        );
    }

    /// End one driver pass of `ensure*` calls. A stream tailed here and not
    /// ensured in this pass belongs to a unit that left `Running`: an open
    /// live read of it is told so (the idle rule), and a final read runs
    /// once it is not in flight, with a doubling backoff, until the stream
    /// is terminal. `complete` is false when the pass did not ensure every
    /// unit (a store error); such a pass only resets the bookkeeping.
    pub fn end_pass(&self, complete: bool) {
        let ended: Vec<(LogStreamId, OpenTail)> = {
            let mut st = self.state.lock().unwrap();
            let seen = std::mem::take(&mut st.seen);
            if !complete {
                return;
            }
            // Bounded state: forget what this pass did not ensure and no
            // read or open tail holds.
            let st = &mut *st;
            let (open, active) = (&st.open, &st.active);
            let kept =
                |f: &LogStreamId| seen.contains(f) || open.contains_key(f) || active.contains(f);
            st.done.retain(|f| seen.contains(f) || active.contains(f));
            st.retry_at.retain(|f, _| kept(f));
            st.final_backoff.retain(|f, _| kept(f));
            st.restart_backoff.retain(|f, _| kept(f));
            st.not_ready.retain(|f, _| kept(f));
            st.open
                .iter()
                .filter(|(fence, _)| !seen.contains(*fence))
                .map(|(f, t)| (f.clone(), t.clone()))
                .collect()
        };
        for (fence, tail) in ended {
            tail.signal.0.store(true, Ordering::SeqCst);
            self.spawn_tail(fence, tail.source, true);
        }
    }

    /// The periodic part of a driver pass, at most every 30 s: mark units
    /// whose attempt or service left `Running` settled, and read once more
    /// the units that left `Running` while no tail of this process saw them
    /// (the pending-final-read query). Both are database work and spawned
    /// reads; no forge call is made here. Revoking and purging ledgers is
    /// the ledger sweep's ([`spawn_ledger_sweeper`]), a task of its own.
    pub async fn sweep(&self) {
        {
            let mut last = self.last_sweep.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < SWEEP_EVERY) {
                return;
            }
            *last = Some(Instant::now());
        }
        let now = Timestamp(now_ms());
        if let Err(e) = self.db.settle_log_units(now).await {
            tracing::debug!(error = %e, "log ledger: marking settled units failed");
        }
        self.pending_pass().await;
    }

    /// Read the units the pending-final-read query names: one page of each
    /// of its legs, resuming where the last pass stopped (a leg that ran
    /// out starts again from its first key), so units that keep failing
    /// here cannot hide the ones behind them.
    pub async fn pending_pass(&self) {
        let cursor = self.pending_cursor.lock().unwrap().clone();
        let page = match self
            .db
            .pending_final_reads(Timestamp(now_ms()), &cursor, PENDING_PAGE)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(error = %e, "log tail: the pending-final-read query failed");
                return;
            }
        };
        *self.pending_cursor.lock().unwrap() = page.next;
        for p in page.reads {
            let unit = p.unit.clone();
            let service = unit.step.0.starts_with("service:");
            if !p.has_ledger {
                // Its sidecars, from the step's spec: a unit with no ledger
                // recorded no stream count.
                let sidecars = if service {
                    0
                } else {
                    match self.db.step_spec(&unit.run, &unit.step).await {
                        Ok(spec) => spec.map_or(0, |s| s.services.len()),
                        Err(_) => continue,
                    }
                };
                self.spawn_no_ledger_close(unit, p.started, sidecars);
                continue;
            }
            if service {
                if let Some(h) = p.handle.clone() {
                    self.spawn_tail(
                        unit,
                        TailSource::Service(scarab_engine::ports::ExecHandle(h)),
                        true,
                    );
                }
                continue;
            }
            // Every stream of the unit, whatever the state of the others: a
            // read of a terminal stream ends at its row.
            let step = step_run_of(&unit);
            self.spawn_tail(unit.clone(), TailSource::Step(step.clone()), true);
            for i in 0..(p.stream_count.max(1) as usize - 1) {
                let syn = crate::logs::sidecar_stream_key(&unit.step, i);
                let fence = LogStreamId::new(&unit.run, &syn, &unit.attempt);
                self.spawn_tail(
                    fence,
                    TailSource::Sidecar {
                        step: step.clone(),
                        index: i,
                    },
                    true,
                );
            }
        }
    }

    /// How many streams this process keeps state for (reads, waits,
    /// streams found terminal): it falls back to zero once the units it
    /// tailed have ended and been read.
    pub fn tracked_streams(&self) -> usize {
        let st = self.state.lock().unwrap();
        let mut all: HashSet<&LogStreamId> = HashSet::new();
        all.extend(st.active.iter());
        all.extend(st.done.iter());
        all.extend(st.retry_at.keys());
        all.extend(st.final_backoff.keys());
        all.extend(st.restart_backoff.keys());
        all.extend(st.open.keys());
        all.extend(st.seen.iter());
        all.extend(st.not_ready.keys());
        all.len()
    }

    /// Close the streams of a unit that has no ledger and left `Running`
    /// (an earlier version launched it, or it never launched): its
    /// `sidecars` sidecar streams, then its main stream, each with one
    /// `not_stored` marker if the unit started, else none, and `closed`. No
    /// source byte is read. Once all are closed the unit's
    /// `log_legacy_units` row, if any, is deleted.
    fn spawn_no_ledger_close(&self, unit: LogStreamId, started: bool, sidecars: usize) {
        if !self.state.lock().unwrap().active.insert(unit.clone()) {
            return;
        }
        let ctx = self.ctx();
        tokio::spawn(async move {
            let mut fences: Vec<LogStreamId> = (0..sidecars)
                .map(|i| {
                    LogStreamId::new(
                        &unit.run,
                        &crate::logs::sidecar_stream_key(&unit.step, i),
                        &unit.attempt,
                    )
                })
                .collect();
            fences.push(unit.clone());
            let mut closed = true;
            for fence in &fences {
                if !close_no_ledger(&ctx, fence, started).await {
                    closed = false;
                    break;
                }
            }
            if closed {
                if let Err(e) = ctx.db.forget_log_legacy_unit(&unit).await {
                    tracing::debug!(error = %e, "log tail: forgetting a closed earlier-version unit failed; closed again later");
                }
            }
            ctx.state.lock().unwrap().active.remove(&unit);
        });
    }

    fn ctx(&self) -> Ctx {
        Ctx {
            executor: self.executor.clone(),
            logs: self.logs.clone(),
            db: self.db.clone(),
            owner: self.owner.clone(),
            timing: self.timing,
            state: self.state.clone(),
        }
    }

    /// Dedup, back off, and spawn one read of `fence`.
    fn spawn_tail(&self, fence: LogStreamId, source: TailSource, final_read: bool) {
        let signal = {
            let mut st = self.state.lock().unwrap();
            if !final_read {
                st.seen.insert(fence.clone());
            }
            if st.done.contains(&fence) {
                return;
            }
            let signal = if final_read {
                st.open
                    .get(&fence)
                    .map(|t| t.signal.clone())
                    .unwrap_or_else(|| Arc::new(EndSignal(AtomicBool::new(true))))
            } else {
                st.open
                    .entry(fence.clone())
                    .or_insert_with(|| OpenTail {
                        source: source.clone(),
                        signal: Arc::new(EndSignal::default()),
                    })
                    .signal
                    .clone()
            };
            if let Some(at) = st.retry_at.get(&fence) {
                if Instant::now() < *at {
                    return;
                }
            }
            if !st.active.insert(fence.clone()) {
                return;
            }
            signal
        };
        let ctx = self.ctx();
        tokio::spawn(async move {
            let outcome =
                std::panic::AssertUnwindSafe(run_tail(&ctx, &fence, &source, final_read, &signal))
                    .catch_unwind()
                    .await
                    .unwrap_or(Outcome::Retry);
            let mut st = ctx.state.lock().unwrap();
            st.active.remove(&fence);
            match outcome {
                Outcome::Terminal | Outcome::NoSource => {
                    st.done.insert(fence.clone());
                    st.open.remove(&fence);
                    st.retry_at.remove(&fence);
                    st.final_backoff.remove(&fence);
                    st.restart_backoff.remove(&fence);
                    st.not_ready.remove(&fence);
                }
                Outcome::WaitRestart => {
                    let wait = st
                        .restart_backoff
                        .get(&fence)
                        .copied()
                        .unwrap_or(ctx.timing.retry_backoff);
                    st.retry_at.insert(fence.clone(), Instant::now() + wait);
                    st.restart_backoff
                        .insert(fence.clone(), (wait * 2).min(RESTART_BACKOFF_MAX));
                }
                Outcome::Retry if final_read => {
                    let wait = st
                        .final_backoff
                        .get(&fence)
                        .copied()
                        .unwrap_or(ctx.timing.final_backoff);
                    st.retry_at.insert(fence.clone(), Instant::now() + wait);
                    st.final_backoff
                        .insert(fence.clone(), (wait * 2).min(ctx.timing.final_backoff_max));
                }
                Outcome::Retry => {
                    st.retry_at
                        .insert(fence.clone(), Instant::now() + ctx.timing.retry_backoff);
                }
                // The unit ended during a live read, or a restarted
                // container already runs: read again at the next pass,
                // without a wait.
                Outcome::Again => {
                    st.retry_at.remove(&fence);
                    st.restart_backoff.remove(&fence);
                }
                Outcome::Stop => {}
            }
        });
    }
}

/// What a read task needs, cloned out of the tailer.
#[derive(Clone)]
struct Ctx {
    executor: Arc<dyn Executor>,
    logs: Arc<LogService>,
    db: Arc<dyn Db>,
    owner: String,
    timing: TailTiming,
    state: Arc<Mutex<TailState>>,
}

/// How one read task ended.
enum Outcome {
    /// The stream is terminal.
    Terminal,
    /// The backend has no log source (the local executor): nothing to read.
    NoSource,
    /// Read again after the backoff.
    Retry,
    /// Read again at the next pass, without the backoff.
    Again,
    /// The container ended and waits to start again: read again after a
    /// backoff that doubles while it keeps doing so.
    WaitRestart,
    /// Another replica holds or took the lease: nothing to do here.
    Stop,
}

/// What the backend says about `source` now, or `None` with the error in the
/// log.
async fn source_state(ctx: &Ctx, source: &TailSource) -> Option<LogSourceState> {
    let asked = source.source_ref();
    match ctx.executor.log_source_state(&asked).await {
        Ok(state) => Some(state),
        Err(e) => {
            let of = match &asked {
                LogSourceRef::Step(step) | LogSourceRef::Sidecar { step, .. } => {
                    format!("{}/{}", step.run.0, step.step.0)
                }
                LogSourceRef::Service(handle) => handle.0.clone(),
            };
            tracing::warn!(source = %of, error = %e,
                "log tail: the source's state could not be read");
            None
        }
    }
}

/// Claim `resource`, a stream's tail lease, for this process. `Err`:
/// another replica holds it.
async fn claim(ctx: &Ctx, resource: &str) -> Result<LogWriter, ()> {
    match ctx.db.lease(resource, &ctx.owner, TAIL_LEASE_TTL_MS).await {
        Ok(l) => l
            .held_by(resource, &ctx.owner)
            .map(|held| LogWriter::holding(LogLease::Tail, &held))
            .ok_or(()),
        Err(_) => Err(()),
    }
}

/// Stop holding a lease a read held: cut it to the retry backoff plus
/// [`TAIL_DONE_MARGIN`], so a live lease means a read is in progress or
/// ended less than that ago (`log_stream` reads it).
async fn give_up_lease(ctx: &Ctx, resource: &str, backoff: Duration) {
    let ttl_ms = (backoff + TAIL_DONE_MARGIN).as_millis() as i64;
    if let Err(e) = ctx.db.lease(resource, &ctx.owner, ttl_ms).await {
        tracing::debug!(resource, error = %e, "log tail: could not shorten the tail lease; it expires");
    }
}

/// Close `fence`, a stream of a unit with no ledger, under its tail lease:
/// one `not_stored` (`no_ledger`) marker if the unit `started`, else none,
/// and `closed`. No source byte is read. Whether it is closed now.
async fn close_no_ledger(ctx: &Ctx, fence: &LogStreamId, started: bool) -> bool {
    let resource = LogLease::Tail.resource(fence);
    let Ok(writer) = claim(ctx, &resource).await else {
        return false;
    };
    let now = Timestamp(now_ms());
    let r = if started {
        ctx.logs
            .append_marker(
                fence,
                LogRowKind::NotStored,
                Some(NotStoredReason::NoLedger),
                &writer,
                Some(LogStreamState::Closed),
                now,
            )
            .await
            .map(|_| ())
    } else {
        ctx.db
            .set_log_stream_state(fence, &writer, LogStreamState::Closed, now)
            .await
    };
    let closed = match r {
        Ok(()) | Err(LogAppendError::Closed) => {
            ctx.state.lock().unwrap().done.insert(fence.clone());
            true
        }
        Err(e) => {
            tracing::debug!(error = %e, "log tail: closing a stream with no ledger failed");
            false
        }
    };
    give_up_lease(ctx, &resource, ctx.timing.retry_backoff).await;
    closed
}

/// Renew `resource` every third of its TTL while a read runs; set `lost`
/// when another owner holds it, or renewals fail for longer than half the
/// TTL. The read checks `lost` and ends at once.
fn spawn_renewer(ctx: &Ctx, resource: &str, lost: Arc<AtomicBool>) -> tokio::task::JoinHandle<()> {
    let db = ctx.db.clone();
    let owner = ctx.owner.clone();
    let resource = resource.to_string();
    tokio::spawn(async move {
        let mut failing_since: Option<Instant> = None;
        loop {
            tokio::time::sleep(Duration::from_millis((TAIL_LEASE_TTL_MS / 3) as u64)).await;
            match db.lease(&resource, &owner, TAIL_LEASE_TTL_MS).await {
                Ok(l) if l.owner == owner => failing_since = None,
                Ok(_) => {
                    lost.store(true, Ordering::SeqCst);
                    return;
                }
                Err(_) => {
                    let since = *failing_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_millis((TAIL_LEASE_TTL_MS / 2) as u64) {
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            }
        }
    })
}

/// One read task: claim, read, release.
async fn run_tail(
    ctx: &Ctx,
    fence: &LogStreamId,
    source: &TailSource,
    final_read: bool,
    signal: &EndSignal,
) -> Outcome {
    let resource = LogLease::Tail.resource(fence);
    let Ok(writer) = claim(ctx, &resource).await else {
        return Outcome::Retry;
    };
    let lost = Arc::new(AtomicBool::new(false));
    let renewer = spawn_renewer(ctx, &resource, lost.clone());
    let outcome = read_stream(ctx, fence, source, final_read, signal, &writer, &lost).await;
    renewer.abort();
    give_up_lease(ctx, &resource, ctx.timing.retry_backoff).await;
    outcome
}

/// Whether a failure is local to this replica (I6): it never counts toward
/// the final-read budget and never closes a stream.
enum Failure {
    /// The ledger could not be loaded here, or the store failed.
    Local(String),
    /// The source could not be read to a confirmed end.
    Source(String),
}

/// The reads of one task over `fence`, until it is terminal or a read
/// fails. A difference with the stored part or a ledger generation that
/// moved re-reads at once, a bounded number of times.
async fn read_stream(
    ctx: &Ctx,
    fence: &LogStreamId,
    source: &TailSource,
    final_read: bool,
    signal: &EndSignal,
    writer: &LogWriter,
    lost: &AtomicBool,
) -> Outcome {
    let unit = fence.unit();
    let mut failure = None;
    for _ in 0..6 {
        let row = match ctx.db.log_stream_row(fence).await {
            Ok(r) => r,
            Err(e) => return report(ctx, fence, Failure::Local(e.to_string())),
        };
        if row.as_ref().is_some_and(|r| r.state.is_terminal()) {
            return Outcome::Terminal;
        }
        let values = match ctx.logs.load_values(&unit).await {
            Ok(v) => Some(v),
            // No ledger row: a 0.7 launch writes it before the Pod exists,
            // so either an earlier version launched the unit or it has not
            // launched yet. The source tells which (its label).
            Err(LedgerError::NotLedgerComplete(NotStoredReason::NoLedger)) => None,
            Err(LedgerError::NotLedgerComplete(reason)) => {
                return close_not_stored(ctx, fence, writer, reason).await;
            }
            Err(LedgerError::Local(e)) => return report(ctx, fence, Failure::Local(e)),
        };
        // The redactor before the source: values over the cap are never
        // used in part (the rest of the log is not stored and no source
        // byte is read), and a read waits here for room in the process's
        // automata budget, never reading without them.
        let redactor = match &values {
            Some(v) => match wait_for_redactor(&ctx.logs, v.clone(), lost).await {
                RedactorWait::Ready(Ok(r)) => Some(r),
                RedactorWait::Ready(Err(PrepareError::TooLarge(_))) => {
                    return close_not_stored(ctx, fence, writer, NotStoredReason::ValuesTooLarge)
                        .await;
                }
                RedactorWait::Ready(Err(PrepareError::Build(e))) => {
                    return report(ctx, fence, Failure::Local(e));
                }
                // Another replica holds the stream now: no source byte is
                // read, and no write is tried.
                RedactorWait::LeaseLost => return Outcome::Stop,
            },
            None => None,
        };
        let before = source_state(ctx, source).await;
        let chunks = match source.open(ctx.executor.as_ref()).await {
            Ok(Some(c)) => c,
            Ok(None) => return Outcome::NoSource,
            Err(ExecError::NotLedgerComplete(_)) => {
                return close_not_stored(ctx, fence, writer, NotStoredReason::NoLedger).await;
            }
            Err(e) => {
                if final_read && matches!(before, Some(LogSourceState::Gone)) {
                    // Rows stored, not a stream row: a budget creates the
                    // row of a unit that never started.
                    let has_rows = row.as_ref().is_some_and(|r| r.next_seq > 0);
                    if values.is_none() {
                        // No ledger row and the Pod is gone: an earlier
                        // version launched it. The no-ledger close.
                        let started = has_rows || attempt_started(ctx, &unit).await;
                        return if started {
                            close_not_stored(ctx, fence, writer, NotStoredReason::NoLedger).await
                        } else {
                            close_incomplete(ctx, fence, writer, false).await
                        };
                    }
                    return gone_unconfirmed(ctx, fence, &unit, writer, has_rows).await;
                }
                failure = Some(Failure::Source(e.to_string()));
                break;
            }
        };
        let Some(redactor) = redactor else {
            // A source that opened (a labelled unit) with no ledger row:
            // not read.
            failure = Some(Failure::Local(
                "the unit's log opened but it has no ledger row".into(),
            ));
            break;
        };
        let _ = ctx
            .db
            .mark_log_unit_started(&unit, Timestamp(now_ms()))
            .await;
        let part_start = row.as_ref().map_or(0, |r| r.part_start_seq);
        let part = match ctx
            .logs
            .chunks_from(&fence.run, &fence.step, &fence.attempt, part_start)
            .await
        {
            Ok(rows) => rows.into_iter().filter(|r| r.is_output()).collect(),
            Err(e) => return report(ctx, fence, Failure::Local(e.to_string())),
        };
        let read = Read {
            ctx,
            fence,
            source,
            writer,
            lost,
            signal,
            final_read,
            before,
        };
        match read.pump(chunks, redactor, part).await {
            PumpEnd::Complete => {
                ctx.logs.purge_if_done(&unit, None).await;
                return Outcome::Terminal;
            }
            PumpEnd::Restarting { running: true } => return Outcome::Again,
            PumpEnd::Restarting { running: false } => return Outcome::WaitRestart,
            PumpEnd::Mismatch => {
                tracing::warn!(
                    run = %fence.run.0, step = %fence.step.0, attempt = %fence.attempt.0,
                    "log tail: the log does not begin with the part already stored \
                     (rotated log file, restarted container, or new secret values); \
                     storing it again after a marker"
                );
                if let Err(e) = ctx
                    .logs
                    .append_marker(
                        fence,
                        LogRowKind::SourceRestarted,
                        None,
                        writer,
                        None,
                        Timestamp(now_ms()),
                    )
                    .await
                {
                    return refused(ctx, fence, writer, e).await;
                }
            }
            PumpEnd::ValuesChanged => {
                let _ = ctx.logs.reload_values(&unit).await;
            }
            PumpEnd::IdleEnded if final_read => {}
            PumpEnd::IdleEnded => return Outcome::Again,
            PumpEnd::Refused(e) => return refused(ctx, fence, writer, e).await,
            PumpEnd::Broken(f) => {
                failure = Some(f);
                break;
            }
        }
    }
    let failure = failure.unwrap_or_else(|| Failure::Source("the log kept changing".into()));
    if final_read {
        if let Failure::Source(_) = &failure {
            if let Some(o) = check_budget(ctx, fence, &unit, writer).await {
                return o;
            }
        }
    }
    report(ctx, fence, failure)
}

/// Log a failed read and retry it after the backoff.
fn report(ctx: &Ctx, fence: &LogStreamId, failure: Failure) -> Outcome {
    let msg = match &failure {
        Failure::Local(m) | Failure::Source(m) => m.clone(),
    };
    report_live_error(&ctx.state, fence, &msg);
    Outcome::Retry
}

/// A refused append: the stream is terminal (`Closed`), the lease moved
/// (`NotWriter`), or the unit's ledger is gone (a marker closes it).
async fn refused(ctx: &Ctx, fence: &LogStreamId, writer: &LogWriter, e: LogAppendError) -> Outcome {
    match e {
        LogAppendError::Closed => Outcome::Terminal,
        LogAppendError::NotWriter => Outcome::Stop,
        LogAppendError::NoLedger => {
            close_not_stored(ctx, fence, writer, NotStoredReason::NoLedger).await
        }
        LogAppendError::LedgerPurged => {
            close_not_stored(ctx, fence, writer, NotStoredReason::LedgerPurged).await
        }
        LogAppendError::ValuesChanged { .. } => Outcome::Again,
        LogAppendError::Db(e) => report(ctx, fence, Failure::Local(e.to_string())),
    }
}

/// The rest of the log is not stored (the unit is not ledger-complete, or
/// its values are over the cap): one `not_stored` marker, `closed`, no
/// source byte read.
async fn close_not_stored(
    ctx: &Ctx,
    fence: &LogStreamId,
    writer: &LogWriter,
    reason: NotStoredReason,
) -> Outcome {
    tracing::warn!(
        run = %fence.run.0, step = %fence.step.0, attempt = %fence.attempt.0,
        reason = reason.as_str(),
        "log tail: the rest of the unit's log is not stored"
    );
    match ctx
        .logs
        .append_marker(
            fence,
            LogRowKind::NotStored,
            Some(reason),
            writer,
            Some(LogStreamState::Closed),
            Timestamp(now_ms()),
        )
        .await
    {
        Ok(_) | Err(LogAppendError::Closed) => Outcome::Terminal,
        Err(LogAppendError::NotWriter) => Outcome::Stop,
        Err(e) => report(ctx, fence, Failure::Local(e.to_string())),
    }
}

/// Whether the unit started: its ledger says so, or the stream has rows.
async fn unit_started(ctx: &Ctx, unit: &LogStreamId, has_rows: bool) -> bool {
    has_rows
        || ctx
            .db
            .log_unit_ledger(unit)
            .await
            .ok()
            .flatten()
            .is_some_and(|l| l.unit.started_at.is_some())
}

/// Whether the store saw the unit's step process run (an earlier version
/// records that on the attempt; a unit with no ledger has nothing else).
async fn attempt_started(ctx: &Ctx, unit: &LogStreamId) -> bool {
    ctx.db
        .attempt_execution_started(&unit.run, &unit.step, &unit.attempt)
        .await
        .ok()
        .flatten()
        .is_some()
}

/// A final read found the unit gone before its end was confirmed: an
/// `incomplete` marker if it started, and `closed`.
async fn gone_unconfirmed(
    ctx: &Ctx,
    fence: &LogStreamId,
    unit: &LogStreamId,
    writer: &LogWriter,
    has_rows: bool,
) -> Outcome {
    close_incomplete(ctx, fence, writer, unit_started(ctx, unit, has_rows).await).await
}

async fn close_incomplete(
    ctx: &Ctx,
    fence: &LogStreamId,
    writer: &LogWriter,
    started: bool,
) -> Outcome {
    let now = Timestamp(now_ms());
    let r = if started {
        ctx.logs
            .append_marker(
                fence,
                LogRowKind::Incomplete,
                None,
                writer,
                Some(LogStreamState::Closed),
                now,
            )
            .await
            .map(|_| ())
    } else {
        ctx.db
            .set_log_stream_state(fence, writer, LogStreamState::Closed, now)
            .await
    };
    match r {
        Ok(()) | Err(LogAppendError::Closed) => {
            ctx.logs.purge_if_done(&fence.unit(), None).await;
            Outcome::Terminal
        }
        Err(LogAppendError::NotWriter) => Outcome::Stop,
        Err(e) => report(ctx, fence, Failure::Local(e.to_string())),
    }
}

/// After a final read that could not proceed: start the durable budget if
/// it has not started, and close the stream once it is spent (I9).
async fn check_budget(
    ctx: &Ctx,
    fence: &LogStreamId,
    unit: &LogStreamId,
    writer: &LogWriter,
) -> Option<Outcome> {
    let now = now_ms();
    let since = ctx
        .db
        .start_log_final_budget(fence, writer, Timestamp(now))
        .await
        .ok()?;
    if now - since < ctx.timing.final_budget_ms {
        return None;
    }
    tracing::warn!(
        run = %fence.run.0, step = %fence.step.0, attempt = %fence.attempt.0,
        "log tail: the end of an ended unit's log could not be read within the budget"
    );
    let has_rows = ctx
        .db
        .log_stream_row(fence)
        .await
        .ok()
        .flatten()
        .is_some_and(|r| r.next_seq > 0);
    let started = unit_started(ctx, unit, has_rows).await;
    Some(close_incomplete(ctx, fence, writer, started).await)
}

/// How often a read waiting for room in the automata budget checks its
/// tail lease.
const LEASE_CHECK: Duration = Duration::from_millis(200);

/// What waiting for a read's redactor ended with.
enum RedactorWait {
    Ready(Result<StreamRedactor, PrepareError>),
    /// The tail lease was lost while the read waited (or as it got room):
    /// the read does not start.
    LeaseLost,
}

/// A redactor for `values`, waiting for room in the process's automata
/// budget, unless the tail lease is lost first. Dropping the wait gives
/// back nothing it did not take: a budget wait is cancelled cleanly.
async fn wait_for_redactor(
    logs: &LogService,
    values: Arc<crate::logs::ValueSet>,
    lost: &AtomicBool,
) -> RedactorWait {
    let ready = logs.stream_redactor(values);
    tokio::pin!(ready);
    loop {
        if lost.load(Ordering::SeqCst) {
            return RedactorWait::LeaseLost;
        }
        tokio::select! {
            r = &mut ready => {
                // Checked again: the lease can be lost while the build ran.
                return if lost.load(Ordering::SeqCst) {
                    RedactorWait::LeaseLost
                } else {
                    RedactorWait::Ready(r)
                };
            }
            () = tokio::time::sleep(LEASE_CHECK) => {}
        }
    }
}

/// How one read of a source ended.
enum PumpEnd {
    /// The end was confirmed and the stream is `complete`.
    Complete,
    /// A restartable container ended; the stream stays open. `running`:
    /// its next container already runs (read it now), else it waits to
    /// start again (read it after a backoff).
    Restarting { running: bool },
    /// The source does not begin with the stored part. Nothing appended.
    Mismatch,
    /// The unit's ledger moved: reload and read again.
    ValuesChanged,
    /// The unit has ended and the read went quiet with the container ended
    /// or gone.
    IdleEnded,
    /// An append was refused.
    Refused(LogAppendError),
    /// The read failed or ended unconfirmed; held bytes dropped.
    Broken(Failure),
}

/// One read of a source.
struct Read<'a> {
    ctx: &'a Ctx,
    fence: &'a LogStreamId,
    source: &'a TailSource,
    writer: &'a LogWriter,
    lost: &'a AtomicBool,
    signal: &'a EndSignal,
    final_read: bool,
    /// The source state before the read opened.
    before: Option<LogSourceState>,
}

/// What [`Read::confirm_end`] found after a clean end.
enum EndKind {
    Confirmed,
    /// The container ended and waits to start again.
    Restarting,
    /// The container ended and its next one already runs.
    Restarted,
    Unconfirmed(String),
}

impl Read<'_> {
    async fn pump(
        &self,
        mut chunks: Box<dyn LogChunks>,
        redactor: StreamRedactor,
        part: Vec<LogChunkMeta>,
    ) -> PumpEnd {
        let gen = redactor.gen();
        let mut redactor = Some(redactor);
        let mut verify = Verifier::new(part);
        let mut batch = Batch::default();
        let mut last_byte = tokio::time::Instant::now();
        let tick = Duration::from_millis(200);
        loop {
            if self.lost.load(Ordering::SeqCst) {
                return PumpEnd::Refused(LogAppendError::NotWriter);
            }
            let next = {
                let fut = chunks.next_chunk();
                tokio::pin!(fut);
                loop {
                    tokio::select! {
                        next = &mut fut => break next,
                        () = tokio::time::sleep(tick) => {}
                    }
                    if self.lost.load(Ordering::SeqCst) {
                        return PumpEnd::Refused(LogAppendError::NotWriter);
                    }
                    if batch.due.is_some_and(|d| d <= tokio::time::Instant::now()) {
                        if let Err(e) = self.store(&mut batch, gen, None).await {
                            return e;
                        }
                    }
                    let armed = self.final_read || self.signal.0.load(Ordering::SeqCst);
                    if armed && last_byte.elapsed() >= self.ctx.timing.idle {
                        match self.state().await {
                            Some(LogSourceState::Ended { .. }) | Some(LogSourceState::Gone) => {
                                let _ = self.store(&mut batch, gen, None).await;
                                return PumpEnd::IdleEnded;
                            }
                            _ => last_byte = tokio::time::Instant::now(),
                        }
                    }
                }
            };
            let chunk = match next {
                Ok(Some(c)) if c.is_empty() => continue,
                Ok(Some(c)) => c,
                Ok(None) => break,
                Err(e) => {
                    // What was gathered follows the stored part: store it,
                    // so the next read compares with it.
                    let _ = self.store(&mut batch, gen, None).await;
                    return PumpEnd::Broken(Failure::Source(e.to_string()));
                }
            };
            last_byte = tokio::time::Instant::now();
            let out = redactor.as_mut().expect("held until the end").push(&chunk);
            match verify.check(&out) {
                Err(()) => return PumpEnd::Mismatch,
                Ok(n) => batch.push(&out[n..]),
            }
            if batch.bytes.len() >= TAIL_CHUNK_BYTES {
                if let Err(e) = self.store(&mut batch, gen, None).await {
                    return e;
                }
            }
        }
        // A clean end: was it the container's?
        let t_e = now_ms();
        match self.confirm_end(t_e).await {
            EndKind::Unconfirmed(why) => {
                let _ = self.store(&mut batch, gen, None).await;
                PumpEnd::Broken(Failure::Source(why))
            }
            kind => {
                let held = redactor
                    .take()
                    .expect("held until the end")
                    .finish_confirmed();
                let n = match verify.check(&held) {
                    Err(()) => return PumpEnd::Mismatch,
                    Ok(n) => n,
                };
                batch.push(&held[n..]);
                if verify.ends_inside() && !self.ends_inside_matches(&verify).await {
                    return PumpEnd::Mismatch;
                }
                if let EndKind::Restarting | EndKind::Restarted = kind {
                    let running = matches!(kind, EndKind::Restarted);
                    return match self.store(&mut batch, gen, None).await {
                        Ok(()) => PumpEnd::Restarting { running },
                        Err(e) => e,
                    };
                }
                if batch.bytes.is_empty() {
                    match self
                        .ctx
                        .db
                        .set_log_stream_state(
                            self.fence,
                            self.writer,
                            LogStreamState::Complete,
                            Timestamp(now_ms()),
                        )
                        .await
                    {
                        Ok(()) | Err(LogAppendError::Closed) => PumpEnd::Complete,
                        Err(e) => PumpEnd::Refused(e),
                    }
                } else {
                    match self
                        .store(&mut batch, gen, Some(LogStreamState::Complete))
                        .await
                    {
                        Ok(()) => PumpEnd::Complete,
                        Err(e) => e,
                    }
                }
            }
        }
    }

    async fn state(&self) -> Option<LogSourceState> {
        source_state(self.ctx, self.source).await
    }

    /// After a clean end at `t_e`: poll the source state for the
    /// container's end (2.4).
    async fn confirm_end(&self, t_e: i64) -> EndKind {
        let opened_id = match &self.before {
            Some(LogSourceState::Running { container_id }) => container_id.clone(),
            _ => None,
        };
        let opened_after_end = matches!(self.before, Some(LogSourceState::Ended { .. }));
        let deadline = tokio::time::Instant::now() + self.ctx.timing.end_wait;
        loop {
            match self.state().await {
                Some(LogSourceState::Ended { finished_at, .. }) => {
                    if opened_after_end || finished_at.0 <= t_e + self.ctx.timing.end_skew_ms {
                        return EndKind::Confirmed;
                    }
                    return EndKind::Unconfirmed("the read ended before the container did".into());
                }
                Some(LogSourceState::Gone) => return EndKind::Confirmed,
                Some(LogSourceState::Restarting) => return EndKind::Restarting,
                Some(LogSourceState::Running { container_id }) => {
                    if opened_id.is_some() && container_id.is_some() && container_id != opened_id {
                        return EndKind::Restarted;
                    }
                }
                None => return EndKind::Unconfirmed("the source state could not be read".into()),
            }
            if tokio::time::Instant::now() >= deadline {
                return EndKind::Unconfirmed("the log ended while the container still runs".into());
            }
            tokio::time::sleep(self.ctx.timing.end_poll).await;
        }
    }

    /// The source ended inside the last stored row: whether the bytes this
    /// read emitted for that row, at its confirmed end, are a prefix of the
    /// row's body (one GET). The stored row came from a longer source, so
    /// they can differ where this read's end starred a value's start that
    /// the longer source showed was no value (stored `tokio`, this read
    /// `***`): then it is a `Mismatch`, a marker and a second copy, never a
    /// stored value byte.
    async fn ends_inside_matches(&self, verify: &Verifier) -> bool {
        let Some((meta, partial)) = verify.inside() else {
            return true;
        };
        match self.ctx.logs.read_chunk(meta).await {
            Ok(body) => body.starts_with(partial),
            Err(_) => false,
        }
    }

    /// Store the gathered bytes as one output row (with `then`), if any.
    async fn store(
        &self,
        batch: &mut Batch,
        gen: i64,
        then: Option<LogStreamState>,
    ) -> Result<(), PumpEnd> {
        batch.due = None;
        if batch.bytes.is_empty() {
            return Ok(());
        }
        match self
            .ctx
            .logs
            .append_output(
                self.fence,
                &batch.bytes,
                gen,
                self.writer,
                then,
                Timestamp(now_ms()),
            )
            .await
        {
            Ok(_) => {
                batch.bytes.clear();
                Ok(())
            }
            Err(LogAppendError::ValuesChanged { .. }) => Err(PumpEnd::ValuesChanged),
            Err(LogAppendError::Db(e)) => Err(PumpEnd::Broken(Failure::Local(e.to_string()))),
            Err(e) => Err(PumpEnd::Refused(e)),
        }
    }
}

/// The bytes one read has gathered and not stored yet.
#[derive(Default)]
struct Batch {
    bytes: Vec<u8>,
    due: Option<tokio::time::Instant>,
}

impl Batch {
    fn push(&mut self, new: &[u8]) {
        if new.is_empty() {
            return;
        }
        if self.bytes.is_empty() {
            self.due = Some(tokio::time::Instant::now() + TAIL_FLUSH_INTERVAL);
        }
        self.bytes.extend_from_slice(new);
    }
}

/// Compares a read's redacted output with the stored part by the digests of
/// its rows: no body is fetched, except the last row's when the source ends
/// inside it (I5).
struct Verifier {
    rows: VecDeque<LogChunkMeta>,
    hasher: sha2::Sha256,
    /// Bytes of the current row read so far.
    partial: Vec<u8>,
}

impl Verifier {
    fn new(part: Vec<LogChunkMeta>) -> Self {
        use sha2::Digest;
        Self {
            rows: part.into_iter().filter(|r| r.len > 0).collect(),
            hasher: sha2::Sha256::new(),
            partial: Vec::new(),
        }
    }

    /// Feed `out`: the number of its leading bytes the stored part covers
    /// (the rest is new), or `Err` at a difference.
    fn check(&mut self, out: &[u8]) -> Result<usize, ()> {
        use sha2::Digest;
        let mut i = 0;
        while i < out.len() {
            let Some(row) = self.rows.front() else {
                return Ok(i);
            };
            let want = row.len as usize - self.partial.len();
            let take = want.min(out.len() - i);
            self.hasher.update(&out[i..i + take]);
            self.partial.extend_from_slice(&out[i..i + take]);
            i += take;
            if self.partial.len() == row.len as usize {
                let digest = std::mem::take(&mut self.hasher).finalize().to_vec();
                let row = self.rows.pop_front().expect("front");
                if row.digest.as_deref() != Some(digest.as_slice()) {
                    return Err(());
                }
                self.partial.clear();
            }
        }
        Ok(out.len())
    }

    /// The source ended inside a stored row.
    fn ends_inside(&self) -> bool {
        !self.partial.is_empty() || !self.rows.is_empty()
    }

    /// The row the source ended inside and what was read of it.
    fn inside(&self) -> Option<(&LogChunkMeta, &[u8])> {
        self.rows.front().map(|r| (r, self.partial.as_slice()))
    }
}

/// Drain one log source into the pipeline, for tests and tools: under a tail
/// lease this helper takes in `db`, the store `logs` writes to, after giving the stream's unit a ledger (with
/// no values) if it has none, redacted with the unit's values. Every byte
/// is appended and a clean end completes the stream. Returns the bytes
/// appended (after redaction).
pub async fn pump_log_stream(
    mut chunks: Box<dyn LogChunks>,
    logs: &LogService,
    db: &dyn LeaseStore,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
) -> Result<u64, LogTailError> {
    let stream = LogStreamId::new(run, step, attempt);
    let unit = stream.unit();
    let values = match logs.load_values(&unit).await {
        Ok(v) => v,
        Err(LedgerError::NotLedgerComplete(NotStoredReason::NoLedger)) => {
            logs.record_launch_values(&unit, None, Vec::new(), Timestamp(0))
                .await?
        }
        Err(e) => return Err(e.into()),
    };
    let resource = LogLease::Tail.resource(&stream);
    let owner = "pump";
    let lease = db
        .lease(&resource, owner, TAIL_LEASE_TTL_MS)
        .await
        .map_err(LogError::Db)?;
    let writer = LogWriter::holding(
        LogLease::Tail,
        &lease
            .held_by(&resource, owner)
            .ok_or(LogError::Db(scarab_engine::DbError::NotLeader))?,
    );
    let mut redactor = logs
        .stream_redactor(values.clone())
        .await
        .map_err(LogError::from)?;
    let mut appended = 0u64;
    let mut out = Vec::new();
    while let Some(chunk) = chunks.next_chunk().await? {
        out.extend(redactor.push(&chunk));
        if out.len() >= TAIL_CHUNK_BYTES {
            logs.append_output(&stream, &out, values.gen(), &writer, None, Timestamp(0))
                .await?;
            appended += out.len() as u64;
            out.clear();
        }
    }
    out.extend(redactor.finish_confirmed());
    if !out.is_empty() {
        logs.append_output(&stream, &out, values.gen(), &writer, None, Timestamp(0))
            .await?;
        appended += out.len() as u64;
    }
    Ok(appended)
}

/// The lease one replica holds to run the ledger sweep.
pub const LEDGER_SWEEP_LEASE: &str = "ledger-sweep";

/// How often the ledger sweep runs.
pub const LEDGER_SWEEP_EVERY: Duration = Duration::from_secs(30);

/// The longest the ledger sweep waits on one unit's revocations.
pub const LEDGER_REVOKE_TIMEOUT: Duration = Duration::from_secs(20);

/// The longest one ledger sweep pass runs; the units it did not reach are
/// the next pass's.
pub const LEDGER_SWEEP_PASS_BOUND: Duration = Duration::from_secs(300);

/// The ledger sweep lease's TTL: longer than a pass, so a pass in progress
/// is never taken over.
const LEDGER_SWEEP_LEASE_TTL_MS: i64 = 360_000;

/// Units one page of a ledger sweep pass reads.
const LEDGER_SWEEP_PAGE: u32 = 100;

/// What one ledger sweep pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LedgerSweep {
    /// Ledgers purged.
    pub purged: usize,
    /// Units whose revocation failed or timed out: each waits out its
    /// backoff before it is tried again.
    pub failed: usize,
}

/// One ledger sweep pass (I7, I8): the due units, oldest first, skipping
/// units whose revocation is backing off, page after page. Each unit's
/// minted tokens not revoked yet are revoked under
/// [`LEDGER_REVOKE_TIMEOUT`]; a unit whose revocation succeeded is purged;
/// one that failed or timed out backs off (one minute, doubling to an
/// hour) and is purged anyway once past its hard cap (logging where, never
/// the tokens). A unit in backoff is left out of the next page, so units
/// that keep failing never hide the ones behind them. The pass ends when a
/// page brings no unit it has not seen, or at [`LEDGER_SWEEP_PASS_BOUND`].
pub async fn sweep_ledgers(
    logs: &LogService,
    forge: &dyn scarab_forge::ForgePort,
    now: Timestamp,
) -> LedgerSweep {
    let deadline = tokio::time::Instant::now() + LEDGER_SWEEP_PASS_BOUND;
    let mut out = LedgerSweep::default();
    let mut seen: HashSet<LogStreamId> = HashSet::new();
    while tokio::time::Instant::now() < deadline {
        let due = match logs
            .units_to_purge(now, LEDGER_HARD_CAP_MS, LEDGER_SWEEP_PAGE)
            .await
        {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(error = %e, "log ledger: the purge query failed");
                break;
            }
        };
        let full = due.len() >= LEDGER_SWEEP_PAGE as usize;
        let fresh: Vec<_> = due
            .into_iter()
            .filter(|c| seen.insert(c.unit.clone()))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for c in fresh {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            sweep_unit(logs, forge, &c, now, &mut out).await;
        }
        if !full {
            break;
        }
    }
    out
}

/// Revoke and purge one due unit (see [`sweep_ledgers`]).
async fn sweep_unit(
    logs: &LogService,
    forge: &dyn scarab_forge::ForgePort,
    c: &scarab_engine::PurgeCandidate,
    now: Timestamp,
    out: &mut LedgerSweep,
) {
    if c.row.revoke_attempted_at.is_none() {
        let revoked = tokio::time::timeout(
            LEDGER_REVOKE_TIMEOUT,
            crate::exec::forge_token::revoke_ledger_generations(
                logs,
                forge,
                &c.unit,
                crate::exec::forge_token::RevokeScope::All,
                now,
            ),
        )
        .await
        .unwrap_or(false);
        if revoked {
            let _ = logs.mark_unit_revoked(&c.unit, now).await;
        } else if !c.past_cap {
            out.failed += 1;
            if let Err(e) = logs.record_revoke_failure(&c.unit, now).await {
                tracing::debug!(error = %e, "log ledger: recording a failed revocation failed");
            }
            return;
        } else {
            tracing::warn!(
                run = %c.unit.run.0, step = %c.unit.step.0, attempt = %c.unit.attempt.0,
                "log ledger: purging a unit whose forge tokens could not all be revoked; \
                 they expire on their own"
            );
        }
    }
    // At the generation the candidate was read at: one written since (a
    // late launch) holds a token this pass may not have revoked, and waits
    // for the next pass.
    match logs.purge_unit(&c.unit, c.row.gen).await {
        Ok(true) => out.purged += 1,
        Ok(false) => {}
        Err(e) => tracing::debug!(error = %e, "log ledger: purge failed; retried"),
    }
}

/// Run the ledger sweep every [`LEDGER_SWEEP_EVERY`] while this process
/// (`owner`) holds [`LEDGER_SWEEP_LEASE`] in `db`, the store `logs` writes
/// to: one replica sweeps. Its own task,
/// off the scheduler's tick, so a forge that does not answer delays
/// nothing else. When `stop` resolves, a pass under way is abandoned and
/// the lease let go, so another replica sweeps on its next turn rather
/// than after the lease's TTL (each revocation is idempotent).
pub fn spawn_ledger_sweeper(
    logs: Arc<LogService>,
    db: Arc<dyn LeaseStore>,
    forge: Arc<dyn scarab_forge::ForgePort>,
    owner: String,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::pin!(stop);
        loop {
            let pass = async {
                let held = matches!(
                    db.lease(LEDGER_SWEEP_LEASE, &owner, LEDGER_SWEEP_LEASE_TTL_MS).await,
                    Ok(l) if l.owner == owner
                );
                if held {
                    let pass = sweep_ledgers(&logs, forge.as_ref(), Timestamp(now_ms())).await;
                    if pass.failed > 0 {
                        tracing::info!(
                            purged = pass.purged,
                            failed = pass.failed,
                            "log ledger sweep: some revocations failed; each is retried after its backoff"
                        );
                    }
                }
            };
            tokio::select! {
                _ = &mut stop => break,
                () = pass => {}
            }
            tokio::select! {
                _ = &mut stop => break,
                () = tokio::time::sleep(LEDGER_SWEEP_EVERY) => {}
            }
        }
        if let Err(e) = db.release_lease(LEDGER_SWEEP_LEASE, &owner).await {
            tracing::warn!(error = %e, "log ledger sweep: could not let the lease go; another replica sweeps after its TTL");
        }
    })
}

/// Report a failed read. The common benign case is a step Pod that has not
/// started its container yet: debug, unless it has outlasted
/// [`NOT_READY_GRACE`] (c653742).
fn report_live_error(state: &Mutex<TailState>, fence: &LogStreamId, msg: &str) {
    let now = Instant::now();
    let (class, stuck_for) = {
        let mut st = state.lock().unwrap();
        if is_pod_not_ready(msg) {
            let entry = st.not_ready.entry(fence.clone()).or_insert(NotReady {
                since: now,
                last_warn: None,
            });
            let stuck_for = now.duration_since(entry.since);
            let class = classify_tail_error(
                msg,
                stuck_for,
                entry.last_warn.map(|w| now.duration_since(w)),
            );
            if class == TailErrorClass::StuckNotReady {
                entry.last_warn = Some(now);
            }
            (class, stuck_for)
        } else {
            st.not_ready.remove(fence);
            (
                classify_tail_error(msg, Duration::ZERO, None),
                Duration::ZERO,
            )
        }
    };
    let (run, step) = (&fence.run.0, &fence.step.0);
    match class {
        TailErrorClass::Quiet => {
            tracing::debug!(%run, %step, error = %msg, "log tail: not ready yet, backing off");
        }
        TailErrorClass::StuckNotReady => tracing::warn!(
            %run, %step, not_ready_for_s = stuck_for.as_secs(), error = %msg,
            "log tail: step Pod still has not started its container — no logs will appear; \
             check its init containers / image pull"
        ),
        TailErrorClass::KubeletNotServing => tracing::warn!(
            %run, %step, kubelet = kubelet_address(msg).unwrap_or("unknown"), error = %msg,
            "log tail: the node's kubelet is not serving yet; retrying"
        ),
        TailErrorClass::Failed => {
            tracing::warn!(%run, %step, error = %msg, "log tail: read failed; retrying");
        }
    }
}

/// How loudly a log-tail error should be reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailErrorClass {
    Quiet,
    StuckNotReady,
    /// The API server could not reach the Pod's node: its kubelet has no
    /// serving certificate yet, as on a node created seconds before.
    KubeletNotServing,
    Failed,
}

/// Decide how loudly to report a log-tail error (c653742).
fn classify_tail_error(
    err: &str,
    not_ready_for: Duration,
    since_last_warn: Option<Duration>,
) -> TailErrorClass {
    if !is_pod_not_ready(err) {
        if is_kubelet_not_serving(err) {
            return TailErrorClass::KubeletNotServing;
        }
        return TailErrorClass::Failed;
    }
    // A Pod waiting for a node is not wedged (git-bug 1dee2f3).
    if err.contains("PodScheduling") || not_ready_for < NOT_READY_GRACE {
        return TailErrorClass::Quiet;
    }
    match since_last_warn {
        None => TailErrorClass::StuckNotReady,
        Some(d) if d >= STUCK_WARN_INTERVAL => TailErrorClass::StuckNotReady,
        Some(_) => TailErrorClass::Quiet,
    }
}

/// True when the API server answered 500 (`code: 500` in kube's error)
/// because its TLS connection to the node's kubelet failed with
/// `remote error: tls: internal error`: on a node Karpenter created seconds
/// before, the kubelet's serving certificate is not issued yet, and a retry
/// reads the log once it is (git-bug 0f1ebb2). Another TLS error, or that
/// text with another status, is a failed read.
fn is_kubelet_not_serving(err: &str) -> bool {
    err.contains("code: 500") && err.contains("remote error: tls: internal error")
}

/// The kubelet address (`host:port`) in a log read's error, which names the
/// URL the API server could not reach: the node the Pod runs on.
fn kubelet_address(err: &str) -> Option<&str> {
    let rest = &err[err.find("https://")? + "https://".len()..];
    let end = rest
        .find(|c: char| c == '/' || c == '"' || c.is_whitespace())
        .unwrap_or(rest.len());
    Some(&rest[..end]).filter(|a| !a.is_empty())
}

/// True when a log-tail error just means the step Pod has not started its
/// container yet.
fn is_pod_not_ready(err: &str) -> bool {
    const NOT_READY: [&str; 3] = ["PodInitializing", "ContainerCreating", "PodScheduling"];
    NOT_READY.iter().any(|m| err.contains(m))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        classify_tail_error, is_pod_not_ready, kubelet_address, wait_for_redactor, RedactorWait,
        TailErrorClass, NOT_READY_GRACE, STUCK_WARN_INTERVAL,
    };

    /// A read waiting for room in the automata budget stops when its tail
    /// lease is lost, takes no budget, and does not start; one that is
    /// told the lease is lost as it gets room gives the room back. The
    /// clock is paused: the lease checks advance it, no test time passes.
    /// Kills: a waiter that holds on after another replica took the
    /// stream; a read started after the lease was lost.
    #[tokio::test(start_paused = true)]
    async fn a_read_waiting_for_the_budget_stops_when_its_lease_is_lost() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (logs, units) = crate::logs::tests::service_with(
            1024,
            &[("a", b"s3cr3t-value"), ("b", b"other-secret")],
        )
        .await;
        let a = logs.load_values(&units[0]).await.unwrap();
        let b = logs.load_values(&units[1]).await.unwrap();
        let first = logs.stream_redactor(a).await.unwrap();
        let lost = AtomicBool::new(false);
        let mut waiting = Box::pin(wait_for_redactor(&logs, b.clone(), &lost));
        assert!(
            futures::poll!(&mut waiting).is_pending(),
            "the budget is full"
        );
        lost.store(true, Ordering::SeqCst);
        assert!(matches!(waiting.await, RedactorWait::LeaseLost));
        // The abandoned wait took nothing: the room `first` frees goes to
        // the next reader at once.
        drop(first);
        let next = logs.stream_redactor(b.clone()).await.unwrap();
        drop(next);
        // Room is there, but the lease is already lost: no redactor.
        assert!(matches!(
            wait_for_redactor(&logs, b, &lost).await,
            RedactorWait::LeaseLost
        ));
    }

    const INITIALIZING: &str = "executor error: exec error: ApiError: container \"step\" in pod \
                                \"scarab-check-a1-7893ca80\" is waiting to start: PodInitializing: \
                                BadRequest";

    #[test]
    fn pre_start_states_are_quiet() {
        assert!(is_pod_not_ready(INITIALIZING));
        assert!(is_pod_not_ready(
            "container \"step\" is waiting to start: ContainerCreating"
        ));
    }

    #[test]
    fn genuine_errors_still_warn() {
        assert!(!is_pod_not_ready(
            "ApiError: pods \"x\" is forbidden: cannot get pods/log"
        ));
        assert!(!is_pod_not_ready(
            "container \"step\" is waiting to start: ImagePullBackOff"
        ));
    }

    /// A log read's error as kube 4 prints it: `ApiError: {message}:
    /// {reason} ({status:?})`, with the API server's `Status` derived
    /// `Debug`.
    fn kube_api_error(message: &str, reason: &str, code: u16) -> String {
        format!(
            "ApiError: {message}: {reason} (Status {{ status: Some(Failure), code: {code}, \
             message: {message:?}, metadata: Some(ListMeta {{ continue_: None, \
             remaining_item_count: None, resource_version: None, self_link: None }}), \
             reason: {reason:?}, details: None }})"
        )
    }

    /// The API server's 500 for a log read on a node whose kubelet has no
    /// serving certificate yet (a node Karpenter created seconds before) is
    /// told apart, with the kubelet it could not reach; any other 500 or
    /// TLS error is a failed read as before.
    /// Kills: that error logged as a bare "read failed" (git-bug 0f1ebb2);
    /// and a matcher that takes any `500` and any `tls:` in the text, which
    /// each negative case below has.
    #[test]
    fn a_kubelet_without_its_serving_certificate_is_named() {
        let not_serving = kube_api_error(
            "Get \"https://10.0.12.7:10250/containerLogs/ci-steps/scarab-x/step?follow=true\": \
             remote error: tls: internal error",
            "InternalError",
            500,
        );
        assert_eq!(
            classify_tail_error(&not_serving, Duration::ZERO, None),
            TailErrorClass::KubeletNotServing
        );
        assert_eq!(kubelet_address(&not_serving), Some("10.0.12.7:10250"));
        assert_eq!(
            classify_tail_error(
                &kube_api_error("etcdserver: leader changed", "InternalError", 500),
                Duration::ZERO,
                None
            ),
            TailErrorClass::Failed
        );
        // A 500 with another TLS error, and the kubelet's TLS text with
        // another status (a `500` in the Pod's name), are failed reads.
        for other in [
            kube_api_error(
                "Get \"https://10.0.12.7:10250/containerLogs/x\": remote error: tls: bad \
                 certificate",
                "InternalError",
                500,
            ),
            kube_api_error(
                "Get \"https://10.0.12.7:10250/containerLogs/ci/scarab-x-500/step\": remote \
                 error: tls: internal error",
                "Forbidden",
                403,
            ),
            kube_api_error(
                "error trying to reach service: proxy error 500: tls: internal error",
                "ServiceUnavailable",
                503,
            ),
        ] {
            assert!(other.contains("500") && other.contains("tls:"), "{other}");
            assert_eq!(
                classify_tail_error(&other, Duration::ZERO, None),
                TailErrorClass::Failed,
                "{other}"
            );
        }
        assert_eq!(kubelet_address("ApiError: no url"), None);
    }

    #[test]
    fn a_slow_start_stays_quiet_inside_the_grace_window() {
        assert_eq!(
            classify_tail_error(INITIALIZING, Duration::ZERO, None),
            TailErrorClass::Quiet
        );
        assert_eq!(
            classify_tail_error(INITIALIZING, NOT_READY_GRACE, None),
            TailErrorClass::StuckNotReady
        );
    }

    #[test]
    fn a_stuck_pod_is_warned_about_periodically_not_every_retry() {
        let stuck = NOT_READY_GRACE + Duration::from_secs(600);
        assert_eq!(
            classify_tail_error(INITIALIZING, stuck, Some(Duration::from_secs(3))),
            TailErrorClass::Quiet
        );
        assert_eq!(
            classify_tail_error(INITIALIZING, stuck, Some(STUCK_WARN_INTERVAL)),
            TailErrorClass::StuckNotReady
        );
    }
}
