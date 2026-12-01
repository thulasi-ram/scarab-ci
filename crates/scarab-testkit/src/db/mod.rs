//! InMemoryDb: the in-process stand-in for the durable store, as the
//! engine's `Db` port and the forge's `ForgeConnectionStore`. This module
//! holds its state and records, its inherent methods and test seams, and
//! the helpers its `Db` impl shares.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use scarab_engine::lease::LeaderTerm;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, ConcurrencyPolicy, Db, DbError, EventKind, FailureKind,
    LogChunkMeta, OutboxId, OutboxMessage, RunId, RunStatus, RunSummary, ServiceStatus, StepId,
    StepRun, StepSpec, StepStatus, Timestamp,
};

use crate::clock::FakeClock;

mod connections;
mod leases;
mod store;

/// A log stream's (or unit's) key in the in-memory state.
fn log_key(s: &scarab_engine::LogStreamId) -> (RunId, StepId, AttemptId) {
    (s.run.clone(), s.step.clone(), s.attempt.clone())
}

/// The stream's `log_streams` row, created from its stored rows when
/// missing (as the Postgres append function does). `None`: it is missing
/// and the run's log was pruned, so no stream row is made.
fn mem_open_stream_row(
    st: &mut InMemoryState,
    key: &(RunId, StepId, AttemptId),
    now: Timestamp,
) -> Option<scarab_engine::LogStreamRow> {
    if let Some(s) = st.log_streams.get(key) {
        return Some(s.clone());
    }
    let run = &key.0;
    if st.log_prune_pending.contains_key(run)
        || st
            .log_streams
            .iter()
            .any(|((r, _, _), s)| r == run && s.pruned)
    {
        return None;
    }
    Some(mem_stream_row(st, key, now))
}

/// The stream's `log_streams` row, created from its stored rows when
/// missing.
fn mem_stream_row(
    st: &mut InMemoryState,
    key: &(RunId, StepId, AttemptId),
    _now: Timestamp,
) -> scarab_engine::LogStreamRow {
    if let Some(s) = st.log_streams.get(key) {
        return s.clone();
    }
    let rows = st.logs.get(key).map(Vec::as_slice).unwrap_or_default();
    let row = scarab_engine::LogStreamRow {
        next_seq: rows.iter().map(|c| c.seq + 1).max().unwrap_or(0),
        byte_len: rows
            .iter()
            .map(|c| c.byte_offset + c.len)
            .max()
            .unwrap_or(0),
        part_start_seq: 0,
        state: scarab_engine::LogStreamState::Open,
        pruned: false,
        final_since: None,
    };
    st.log_streams.insert(key.clone(), row.clone());
    row
}

/// How many streams of the unit `k` (its main stream and its sidecar
/// streams) have a row that is terminal, and how many one that is open.
fn mem_unit_streams(st: &InMemoryState, k: &(RunId, StepId, AttemptId)) -> (usize, usize) {
    let sidecar = format!("{}::service-", k.1 .0);
    let mut out = (0, 0);
    for ((r, s, a), row) in &st.log_streams {
        if r == &k.0 && a == &k.2 && (s == &k.1 || s.0.starts_with(&sidecar)) {
            if row.state == scarab_engine::LogStreamState::Open {
                out.1 += 1;
            } else {
                out.0 += 1;
            }
        }
    }
    out
}

/// Whether a unit is still running in the store: its run is not terminal,
/// and its step attempt has no outcome, or its shared service is live.
fn mem_unit_running(st: &InMemoryState, k: &(RunId, StepId, AttemptId)) -> bool {
    if st.runs.get(&k.0).is_some_and(|s| s.is_terminal()) {
        return false;
    }
    if let Some(name) = k.1 .0.strip_prefix("service:") {
        let take = k.2 .0.strip_prefix('t').and_then(|t| t.parse::<i64>().ok());
        return take.is_some_and(|take| {
            st.run_services
                .get(&(k.0.clone(), take, name.to_string()))
                .is_some_and(|(status, _, _)| !status.is_terminal())
        });
    }
    st.steps
        .get(&(k.0.clone(), k.1.clone()))
        .and_then(|rec| rec.attempts.iter().find(|a| a.id == k.2))
        .is_some_and(|a| a.outcome == scarab_engine::AttemptOutcome::Running)
}

/// The in-memory leader fence (git-bug aaf4e3e): `leader` still holds its
/// lease term, or [`DbError::NotLeader`]. Called with the state lock held, so
/// the check and the write after it are one step, as the postgres fenced
/// transaction is, and a takeover (`lease`, under the same lock) is ordered
/// before or after it, never between. There are no lock waits here, so a
/// fenced write never times out ([`DbError::FenceTimeout`] is postgres-only).
fn holds_leader_term(st: &InMemoryState, leader: &LeaderTerm) -> Result<(), DbError> {
    match st.leases.get(leader.resource()) {
        Some((owner, _, term)) if owner == leader.owner() && *term == leader.term() => Ok(()),
        _ => Err(DbError::NotLeader),
    }
}

/// [`holds_leader_term`] when the write is a leader's; a no-op otherwise.
fn holds_leader_term_if(st: &InMemoryState, leader: Option<&LeaderTerm>) -> Result<(), DbError> {
    leader.map_or(Ok(()), |l| holds_leader_term(st, l))
}

// ---------------------------------------------------------------------------
// InMemoryDb — in-process durable store stand-in
// ---------------------------------------------------------------------------

/// One outbox row: the message plus its claim/dispatch flags.
struct OutboxEntry {
    msg: OutboxMessage,
    /// Claim-lease expiry (mirrors the postgres `claimed_until` column):
    /// `None` = never claimed; while set and in the future the row is hidden
    /// from every drainer. Wall-clock via `Instant`, like `leases` below.
    claimed_until: Option<std::time::Instant>,
    /// Who holds (or last held) the claim — mirrors `outbox.claimed_by`.
    claimed_by: Option<String>,
    dispatched: bool,
    /// Failed-delivery count (ADR-0047 poison handling).
    delivery_attempts: u32,
    /// Poison marker: never redelivered, retained for diagnosis.
    dead_lettered: bool,
}

/// A step's in-memory row: status, durable spec, dependency edges, and attempts.
#[derive(Default)]
struct StepRec {
    status: Option<StepStatus>,
    spec: Option<StepSpec>,
    needs: Vec<StepId>,
    attempts: Vec<Attempt>,
    /// Output workspace snapshot (CAS root hash) this step produced — *where*
    /// the bytes are.
    output: Option<String>,
    /// Its content identity — *what* the bytes are (ADR-0061 s8). What
    /// skip-if-unchanged compares; `None` falls back to `output`.
    output_identity: Option<String>,
    /// Named results (ADR-0041) this step emitted, captured on success.
    results: std::collections::BTreeMap<String, serde_json::Value>,
    /// Input signature consumed on the last run (restart skip-if-unchanged).
    input: Option<String>,
    /// Gate kind (`manual`/`timer`/`external`), or `None` for an executed step.
    gate_kind: Option<String>,
    /// For a `timer` gate, the wait (seconds) before auto-release.
    gate_timer_seconds: Option<i64>,
    /// For a `plugin` gate, the Principal that releases it (ADR-0076 §7).
    gate_releaser: Option<String>,
    /// Explicit input workspaces (subset of `needs`), or `None` = all needs.
    explicit_inputs: Option<Vec<StepId>>,
    /// Which attempt produced the denormalized `output`/`results` above —
    /// the consumption-provenance stamp (ADR-0056).
    evidence_attempt: Option<AttemptId>,
    /// The step's key ([`StepRun::key`]), minted when the row is made.
    key: String,
    /// When its status last changed, as an order (mirrors
    /// `step_runs.updated_at`): the runs list names a failed run's failed
    /// step by the time it moved to `Failed`.
    status_changed: u64,
}

impl StepRec {
    fn set_status(&mut self, to: StepStatus) {
        self.status = Some(to);
        self.status_changed = next_status_change();
    }
}

/// The next step status change in the order of all of them in this process.
fn next_status_change() -> u64 {
    static CHANGES: AtomicU64 = AtomicU64::new(1);
    CHANGES.fetch_add(1, Ordering::Relaxed)
}

/// A new step key for a step of `run`, distinct from every key the run's
/// steps hold: 12 bytes from two version 4 UUIDs (the OS CSPRNG), drawn again
/// on a collision, as the Postgres store does.
fn mint_step_key(steps: &HashMap<(RunId, StepId), StepRec>, run: &RunId) -> String {
    loop {
        let (a, b) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let mut bytes = [0u8; scarab_engine::STEP_KEY_LEN];
        bytes[..6].copy_from_slice(&a.as_bytes()[..6]);
        bytes[6..].copy_from_slice(&b.as_bytes()[..6]);
        let key = scarab_engine::step_key_from_bytes(bytes);
        if !steps.iter().any(|((r, _), rec)| r == run && rec.key == key) {
            return key;
        }
    }
}

/// One attempt's immutable evidence (ADR-0056): its own output snapshot,
/// results, and the upstream attempts it consumed — never overwritten by a
/// later attempt.
#[derive(Default)]
struct AttemptEvidenceRec {
    output: Option<String>,
    results: std::collections::BTreeMap<String, serde_json::Value>,
    consumed: std::collections::BTreeMap<String, String>,
    /// The launch-time workspace input steps (git-bug b6b8510).
    workspace_input_steps: Option<Vec<StepId>>,
}

/// Build a [`RunSummary`] from the in-memory state, projecting the stored
/// origin facts — the fake's counterpart to the postgres `run_summary_from_row`.
/// The fake has no clock at transition time, so duration is reported as zero
/// (`updated_at == created_at`).
fn fake_run_summary(st: &InMemoryState, run: &RunId, status: RunStatus) -> RunSummary {
    let created = st.run_created.get(run).copied().unwrap_or(Timestamp(0));
    // Ordered by when each moved to `Failed`, then by id, as Postgres orders
    // by `step_runs.updated_at`.
    let mut failed: Vec<(u64, StepId)> =
        if matches!(status, RunStatus::Failed | RunStatus::DeadLettered) {
            st.steps
                .iter()
                .filter(|((r, _), rec)| r == run && rec.status == Some(StepStatus::Failed))
                .map(|((_, step), rec)| (rec.status_changed, step.clone()))
                .collect()
        } else {
            Vec::new()
        };
    failed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1 .0.cmp(&b.1 .0)));
    let environment_approval_gates: Vec<StepId> =
        match (status, st.run_deploy.contains_key(run), st.run_ir.get(run)) {
            (RunStatus::Suspended, true, Some(ir)) => ir["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| {
                    s["gate"] == "manual"
                        && s["environment_approval_gate"] != serde_json::Value::Bool(false)
                        && !s["origin"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|o| o["kind"] == scarab_pipeline::FORK_RUN_APPROVAL_GATE_KIND)
                })
                .filter_map(|s| s["id"].as_str().map(|id| StepId(id.to_string())))
                .collect(),
            _ => Vec::new(),
        };
    let origin = st.run_origin.get(run);
    RunSummary {
        run: run.clone(),
        status,
        created_at: created,
        updated_at: created,
        tenant: st.run_tenant.get(run).cloned(),
        trigger_kind: origin.map(|o| o.0.clone()),
        actor: origin.and_then(|o| o.1.clone()),
        git_ref: origin.and_then(|o| o.2.clone()),
        sha: origin.and_then(|o| o.3.clone()),
        pr_number: origin.and_then(|o| o.4),
        pr_base: origin.and_then(|o| o.5.clone()),
        pr_head: origin.and_then(|o| o.6.clone()),
        run_number: st.run_number.get(run).copied(),
        pipeline: st.run_pipeline.get(run).cloned(),
        trigger_title: st.run_trigger_title.get(run).cloned(),
        environment: st.run_deploy.get(run).map(|d| d.environment.clone()),
        deploy: st.deploy_runs.contains_key(run),
        replaced_by: (status == RunStatus::Cancelled)
            .then(|| st.run_superseded_by.get(run).cloned())
            .flatten(),
        failed_step: failed.first().map(|(_, step)| step.clone()),
        failed_steps: failed.len() as u32,
        environment_approval_gates,
    }
}

/// One webhook delivery row (mirrors `webhook_deliveries`, ADR-0083 §7).
struct DeliveryRow {
    at: i64,
    unfinished: bool,
    pins: Option<scarab_forge::DeliveryPins>,
    try_until: Option<i64>,
    /// The lease holder's token (`webhook_deliveries.try_token`).
    try_token: Option<String>,
}

/// Whether a redelivery may replace `run` (ADR-0083 §4; the Postgres
/// store's `FOR UPDATE` guard): its creation never finished, it has ended
/// (no try may still finish it), and nothing replaced it yet.
fn replaceable(st: &InMemoryState, run: &RunId) -> bool {
    st.creating.contains(run)
        && st.runs.get(run).is_some_and(|s| *s != RunStatus::Pending)
        && !st.run_replaced_by.contains_key(run)
}

/// A delivery outcome's key in the in-memory state.
fn outcome_key(k: &scarab_engine::DeliveryPipeline) -> (String, String, String) {
    (
        k.connection_id.clone(),
        k.delivery_id.clone(),
        k.pipeline.clone(),
    )
}

#[derive(Default)]
struct InMemoryState {
    /// The append-only event log.
    events: Vec<EventKind>,
    /// Current run statuses — the "state table" the real store keeps.
    runs: HashMap<RunId, RunStatus>,
    /// Per-run reopen generation ([`Db::run_reopen_generation`]); absent = 0.
    run_reopen_generations: HashMap<RunId, u64>,
    /// Compiled IR stored per run (self-describing runs, ADR-0022).
    run_ir: HashMap<RunId, serde_json::Value>,
    /// Resolved launch parameters per run (ADR-0043).
    run_params: HashMap<RunId, std::collections::BTreeMap<String, serde_json::Value>>,
    run_event_facts: HashMap<RunId, serde_json::Map<String, serde_json::Value>>,
    /// Per-run deploy context (ADR-0037); set only for deploy runs.
    run_deploy: HashMap<RunId, scarab_engine::DeployContext>,
    /// Deploy Runs (ADR-0074 §2) → their Steps marked `deploy: true`.
    deploy_runs: HashMap<RunId, Vec<StepId>>,
    /// Per-(run, step) rows: status, spec, attempts.
    steps: HashMap<(RunId, StepId), StepRec>,
    /// The transactional outbox.
    outbox: Vec<OutboxEntry>,
    /// Per-(run, step, attempt) log-chunk index (offsets only, no bodies).
    logs: HashMap<(RunId, StepId, AttemptId), Vec<LogChunkMeta>>,
    /// Per-stream `log_streams` rows.
    log_streams: HashMap<(RunId, StepId, AttemptId), scarab_engine::LogStreamRow>,
    /// Per-unit `log_units` rows and their sealed generations.
    log_units: HashMap<(RunId, StepId, AttemptId), scarab_engine::LogUnitRow>,
    log_unit_values: HashMap<(RunId, StepId, AttemptId), Vec<scarab_engine::SealedGeneration>>,
    /// Runs whose log index was pruned, by when.
    log_prune_pending: HashMap<RunId, Timestamp>,
    /// Units an earlier version launched (`log_legacy_units`).
    log_legacy_units: std::collections::HashSet<(RunId, StepId, AttemptId)>,
    /// When the log store's ledger was added (`log_store_epoch`): when this
    /// store was made.
    log_store_epoch: i64,
    /// Per-(run, step, attempt) launch handle — the durable "launch happened"
    /// marker (ADR-0047).
    attempt_handles: HashMap<(RunId, StepId, AttemptId), String>,
    attempt_execution_started: HashMap<(RunId, StepId, AttemptId), Timestamp>,
    /// Per-run concurrency group + policy.
    concurrency: HashMap<RunId, (String, ConcurrencyPolicy)>,
    /// The single slot holder per concurrency group.
    slots: HashMap<String, RunId>,
    /// Per-run creation time (for supersede ordering).
    run_created: HashMap<RunId, Timestamp>,
    /// Runs from `begin_run_creation` whose creation has not finished —
    /// left out of `active_runs`.
    creating: std::collections::HashSet<RunId>,
    /// Per-run Workspace-Snapshot **pin** (ADR-0061 s5): `(by, at)` while pinned,
    /// absent otherwise — mirrors `runs.snapshots_pinned_{at,by}`.
    snapshot_pins: HashMap<RunId, (Option<String>, Timestamp)>,
    /// Per-run supersede key `(repo, ref, pipeline)`.
    supersede_keys: HashMap<RunId, String>,
    /// Per-run superseding Run (mirrors `runs.superseded_by`).
    run_superseded_by: HashMap<RunId, RunId>,
    /// Per-run project (fairness) and admission priority.
    run_project: HashMap<RunId, String>,
    run_priority: HashMap<RunId, i32>,
    run_tenant: HashMap<RunId, (String, String)>,
    /// Per-run allocated run number, and the per-repo monotonic counter that
    /// hands them out (mirrors `runs.run_number` + `repo_run_counters`).
    run_number: HashMap<RunId, i64>,
    repo_run_counters: HashMap<(String, String), i64>,
    /// Per-run origin `(trigger_kind, actor, git_ref, sha, pr_number, pr_base,
    /// pr_head)` —
    /// the trigger facts stamped at creation (mirrors the `origin_*` run columns).
    #[allow(clippy::type_complexity)]
    run_origin: HashMap<
        RunId,
        (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<String>,
        ),
    >,
    /// Keyed-cache mapping rows (ADR-0065 s1; mirrors `cache_entries`):
    /// `(project, key, dir) → (tree_root, saved_at, run, step, attempt)`.
    #[allow(clippy::type_complexity)]
    cache_entries: HashMap<(String, String, String), (String, Timestamp, RunId, StepId, AttemptId)>,
    /// Per-run cache scope (mirrors the `cache_scope` and
    /// `cache_fallback_scope` run columns).
    run_cache_scope: HashMap<RunId, scarab_engine::CacheScope>,
    /// Per-run pipeline name (mirrors the `pipeline` run column).
    run_pipeline: HashMap<RunId, String>,
    /// Per-run Pipeline file (mirrors the `pipeline_path`, `pipeline_source`
    /// and `pipeline_source_sha` run columns).
    run_pipeline_source: HashMap<RunId, scarab_engine::RunPipelineSource>,
    /// Per-run Headline / trigger title (mirrors the `trigger_title` column).
    run_trigger_title: HashMap<RunId, String>,
    /// Per-run start DelegationTrail (mirrors the `origin_via` column).
    run_origin_via: HashMap<RunId, scarab_engine::DelegationTrail>,
    /// Refused Run creations (ADR-0076; mirrors `refused_runs`).
    refused_runs: Vec<scarab_engine::RefusedRun>,
    /// ForgeConnection registry rows (ADR-0046).
    forge_connections: HashMap<String, scarab_forge::ForgeConnection>,
    /// Repo bindings: (owner, name) → (connection id, org, project).
    forge_repos: HashMap<(String, String), (String, String, String)>,
    /// Bindings the serving connection no longer reaches: (owner, name) →
    /// unix-ms since (the Postgres `forge_repos.unreachable_since`). Read only
    /// while the binding exists; a bind or an unbind drops the entry.
    forge_repo_unreachable: HashMap<(String, String), i64>,
    /// Connections owned by the declarative `connections:` config, not the DB
    /// (ADR-0060 part D single-owner marker; the `owned_by_config` column).
    forge_config_owned: std::collections::HashSet<String>,
    /// Orgs recorded by `record_org` (the Postgres `orgs` table), beside the
    /// ones the registry names.
    orgs: std::collections::BTreeSet<String>,
    /// Webhook delivery rows (ADR-0046, ADR-0083): (forge kind token,
    /// delivery id) → the row.
    webhook_deliveries: HashMap<(String, String), DeliveryRow>,
    /// Webhook delivery outcomes (ADR-0083; mirrors
    /// `webhook_delivery_pipelines`): (connection id, delivery id, file) →
    /// (forge kind token, outcome).
    #[allow(clippy::type_complexity)]
    delivery_outcomes: std::collections::BTreeMap<
        (String, String, String),
        (String, scarab_engine::DeliveryOutcome),
    >,
    /// Per-run replacement (mirrors `runs.replaced_by`).
    run_replaced_by: HashMap<RunId, RunId>,
    /// How many delivery try tokens were handed out.
    delivery_tokens: u64,
    /// Test-only one-shot failure of the next
    /// [`record_delivery_refusal`](Db::record_delivery_refusal).
    delivery_refusal_failure: bool,
    /// Lease table: resource → (owner, expiry instant, term).
    leases: HashMap<String, (String, std::time::Instant, i64)>,
    /// Artifact versions (ADR-0052, immutable per attempt by ADR-0056),
    /// keyed (run, name, step, attempt).
    artifacts: HashMap<(RunId, String, StepId, AttemptId), scarab_engine::ArtifactRecord>,
    /// Per-attempt immutable evidence (ADR-0056).
    attempt_evidence: HashMap<(RunId, StepId, AttemptId), AttemptEvidenceRec>,
    /// A plugin gate wait's rendered inputs (ADR-0076 §7), by its Attempt.
    gate_inputs: HashMap<(RunId, StepId, AttemptId), serde_json::Value>,
    gate_notes: HashMap<(RunId, StepId, AttemptId), (String, Timestamp)>,
    /// Run-scoped shared services (ADR-0058), keyed `{run, take, name}` —
    /// value is `(status, handle, created_at)`.
    #[allow(clippy::type_complexity)]
    run_services: HashMap<(RunId, i64, String), (ServiceStatus, Option<String>, Timestamp)>,
    /// Test-only one-shot TOCTOU injector (ADR-0056 orphan fix): when armed for
    /// a step, that step's next `record_step_transition` is rejected as a
    /// `Conflict` AFTER the store flips it to `Running` and mints the given
    /// attempt — modelling a concurrent admission that claimed the step between
    /// a rerun's snapshot and its guarded re-arm. See [`InMemoryDb::arm_toctou_race`].
    toctou_race: Option<(StepId, AttemptId)>,
    /// Test-only fault injector (ADR-0059 tick isolation): runs whose per-run
    /// reads fail with a backend error, modelling a "poison run" — one whose
    /// tick work cannot complete. See [`InMemoryDb::poison_run`].
    poisoned_runs: std::collections::HashSet<RunId>,
    /// Test-only one-shot crash injector (git-bug 586187a): the next event
    /// write whose payload matches fails with a backend error. A standalone
    /// [`append_event`](Db::append_event) fails alone; inside an atomic unit
    /// ([`commit_step_transition`](Db::commit_step_transition)) the whole unit
    /// fails with nothing landed — the Postgres rollback. See
    /// [`InMemoryDb::fail_next_event_append`].
    event_append_failure: Option<fn(&scarab_engine::EventPayload) -> bool>,
    /// Test-only one-shot interleaving (slice b1-fix): when armed for a gate,
    /// the next [`close_running_attempt`](Db::close_running_attempt) on it
    /// first resolves the gate (pass, unfenced, at the armed instant) — a
    /// concurrent release that committed between a caller's snapshot and its
    /// close. See [`InMemoryDb::arm_gate_resolve_race`].
    gate_resolve_race: Option<(StepId, Timestamp)>,
}

/// An in-memory [`Db`] for tests: an append-only event log, run/step state
/// tables that enforce optimistic concurrency on transitions (the in-process
/// stand-in for the version-stamped `UPDATE … WHERE status = $from` the Postgres
/// adapter runs), and a transactional outbox. A faithful-enough durable-store
/// fake for driving the pure engine.
pub struct InMemoryDb {
    state: Mutex<InMemoryState>,
    /// The clock the delivery rows' `at` and leases read (the Postgres store
    /// reads the database's): wall time until a test sets one
    /// ([`use_clock`](Self::use_clock)).
    clock: Mutex<Option<Arc<FakeClock>>>,
    /// A one-shot hook the next call of the named method awaits before it
    /// does anything — see [`interleave_before_next`](Self::interleave_before_next).
    /// Kept outside `state` so the hook can call back into this store.
    interleave: Mutex<Option<(&'static str, DbHook)>>,
}

/// Work a test runs at a chosen point inside a sequence of [`Db`] calls.
pub type DbHook =
    Box<dyn FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send>;

impl InMemoryDb {
    pub fn new() -> Self {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Self {
            state: Mutex::new(InMemoryState {
                log_store_epoch: epoch,
                ..InMemoryState::default()
            }),
            interleave: Mutex::new(None),
            clock: Mutex::new(None),
        }
    }

    /// Read the delivery rows' clock from `clock` (test seam, ADR-0083): a
    /// test that drives the server's [`FakeClock`] gives the store the same
    /// one, so a Run's `created_at` and a delivery's `at` compare as they do
    /// on one database.
    pub fn use_clock(&self, clock: Arc<FakeClock>) {
        *self.clock.lock().unwrap() = Some(clock);
    }

    /// Now, unix ms, on the store's clock.
    fn store_now(&self) -> i64 {
        match self.clock.lock().unwrap().as_ref() {
            Some(c) => c.millis(),
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0),
        }
    }

    /// Let the lease of the try processing a delivery lapse (test seam,
    /// ADR-0083 §7): the next try of it takes the lease.
    pub fn expire_delivery_try(&self, forge: scarab_forge::ForgeKind, delivery_id: &str) {
        if let Some(row) = self
            .state
            .lock()
            .unwrap()
            .webhook_deliveries
            .get_mut(&(forge.as_str().to_string(), delivery_id.to_string()))
        {
            row.try_until = Some(i64::MIN);
        }
    }

    /// The delivery row of `delivery_id`, as `(unfinished, try held, pins)`,
    /// or `None` when there is none.
    pub fn delivery_row(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
    ) -> Option<(bool, bool, Option<scarab_forge::DeliveryPins>)> {
        self.state
            .lock()
            .unwrap()
            .webhook_deliveries
            .get(&(forge.as_str().to_string(), delivery_id.to_string()))
            .map(|r| (r.unfinished, r.try_until.is_some(), r.pins.clone()))
    }

    /// Fail the next [`record_delivery_refusal`](Db::record_delivery_refusal)
    /// with a store error, nothing written (test seam).
    pub fn fail_next_delivery_refusal(&self) {
        self.state.lock().unwrap().delivery_refusal_failure = true;
    }

    /// The run that replaced `run`, if any (`runs.replaced_by`).
    pub fn replaced_by(&self, run: &RunId) -> Option<RunId> {
        self.state.lock().unwrap().run_replaced_by.get(run).cloned()
    }

    /// Record `unit` as running when the ledger was added (what migration
    /// 0099 writes to `log_legacy_units`): an earlier version launched it.
    pub fn seed_log_legacy_unit(&self, unit: &scarab_engine::LogStreamId) {
        self.state
            .lock()
            .unwrap()
            .log_legacy_units
            .insert(log_key(unit));
    }

    /// The log store's epoch (`log_store_epoch.at`), ms.
    pub fn log_store_epoch(&self) -> i64 {
        self.state.lock().unwrap().log_store_epoch
    }

    /// Run `hook` to completion at the start of the next call of `method`
    /// (test seam): models another task — a scheduler tick on this replica or
    /// another — that commits between two of a caller's separate writes.
    /// Constructs the interleaving instead of scheduling it. Supported
    /// methods: `set_run_params`, `set_run_concurrency`,
    /// `commit_step_transition`, `append_event`, `begin_delivery_try`,
    /// `delivery_outcomes`, `begin_run_creation` (also the first row of a
    /// delivery's Run), `finish_run_creation`, `record_delivery_refusal`.
    pub fn interleave_before_next(&self, method: &'static str, hook: DbHook) {
        *self.interleave.lock().unwrap() = Some((method, hook));
    }

    /// Whether an [`interleave_before_next`](Self::interleave_before_next)
    /// hook is still armed — `false` once it ran.
    pub fn interleave_armed(&self) -> bool {
        self.interleave.lock().unwrap().is_some()
    }

    /// Fire the armed hook if it names `method`. The hook is taken before it
    /// runs, so the calls it makes do not fire it again.
    async fn interleave_point(&self, method: &'static str) {
        let hook = {
            let mut slot = self.interleave.lock().unwrap();
            match slot.take() {
                Some((m, hook)) if m == method => Some(hook),
                other => {
                    *slot = other;
                    None
                }
            }
        };
        if let Some(hook) = hook {
            hook().await;
        }
    }

    /// Seed a run's current status.
    pub fn seed_run(&self, run: &RunId, status: RunStatus) {
        self.state.lock().unwrap().runs.insert(run.clone(), status);
    }

    /// Seed a step row with a status and optional launch spec.
    pub fn seed_step(
        &self,
        run: &RunId,
        step: &StepId,
        status: StepStatus,
        spec: Option<StepSpec>,
    ) {
        let mut st = self.state.lock().unwrap();
        let key = match st.steps.get(&(run.clone(), step.clone())) {
            Some(rec) => rec.key.clone(),
            None => mint_step_key(&st.steps, run),
        };
        st.steps.insert(
            (run.clone(), step.clone()),
            StepRec {
                key,
                status: Some(status),
                spec,
                needs: Vec::new(),
                attempts: Vec::new(),
                output: None,
                output_identity: None,
                results: Default::default(),
                input: None,
                gate_kind: None,
                gate_timer_seconds: None,
                explicit_inputs: None,
                evidence_attempt: None,
                gate_releaser: None,
                status_changed: next_status_change(),
            },
        );
    }

    /// Seed steps as `Ready` (convenience for claim-based tests).
    pub fn seed_ready(&self, steps: Vec<StepRun>) {
        let mut st = self.state.lock().unwrap();
        for s in steps {
            let key = match (&s.key, st.steps.get(&(s.run.clone(), s.step.clone()))) {
                (Some(key), _) => key.clone(),
                (None, Some(rec)) => rec.key.clone(),
                (None, None) => mint_step_key(&st.steps, &s.run),
            };
            st.steps.insert(
                (s.run.clone(), s.step.clone()),
                StepRec {
                    key,
                    status: Some(StepStatus::Ready),
                    spec: None,
                    needs: s.needs,
                    attempts: s.attempts,
                    output: None,
                    output_identity: None,
                    results: Default::default(),
                    input: None,
                    gate_kind: None,
                    gate_timer_seconds: None,
                    explicit_inputs: None,
                    evidence_attempt: None,
                    gate_releaser: None,
                    status_changed: next_status_change(),
                },
            );
        }
    }

    /// Arm a one-shot TOCTOU race (test seam for the ADR-0056 orphan fix): the
    /// next [`record_step_transition`](Db::record_step_transition) targeting
    /// `step` is rejected as a `Conflict` after the store flips `step` to
    /// `Running` with a freshly-minted `attempt` — modelling a descendant that
    /// raced into `Running` between a rerun's snapshot and its guarded re-arm.
    pub fn arm_toctou_race(&self, step: &StepId, attempt: &AttemptId) {
        self.state.lock().unwrap().toctou_race = Some((step.clone(), attempt.clone()));
    }

    /// Make `run` a **poison run** (test seam for ADR-0059 tick isolation): its
    /// per-run reads — `superseded_by` (which the admit leg makes for every
    /// Pending run) and `steps_of_run` (on the advance leg) — fail with a backend error until
    /// [`heal_run`](Self::heal_run) clears it. Models the class of fault the
    /// tick must isolate: one run that cannot be driven forward, for a reason
    /// that has nothing to do with any other run.
    pub fn poison_run(&self, run: &RunId) {
        self.state.lock().unwrap().poisoned_runs.insert(run.clone());
    }

    /// Arm a one-shot crash between a step's CAS and its journal (test seam
    /// for git-bug 586187a): the next event write whose payload satisfies
    /// `matches` fails. A store that writes the CAS and its events as one
    /// unit loses both; one that writes them separately keeps the CAS and
    /// loses the event — the crash-between window, constructed.
    pub fn fail_next_event_append(&self, matches: fn(&scarab_engine::EventPayload) -> bool) {
        self.state.lock().unwrap().event_append_failure = Some(matches);
    }

    /// Whether a [`fail_next_event_append`](Self::fail_next_event_append)
    /// is still armed — `false` once it fired.
    pub fn event_append_failure_armed(&self) -> bool {
        self.state.lock().unwrap().event_append_failure.is_some()
    }

    /// Clear a [`poison_run`](Self::poison_run) injection — the transient case,
    /// where a later tick simply succeeds.
    pub fn heal_run(&self, run: &RunId) {
        self.state.lock().unwrap().poisoned_runs.remove(run);
    }

    /// Arm a one-shot gate-resolve race (test seam for the b1-fix re-arm
    /// ordering): the next [`close_running_attempt`](Db::close_running_attempt)
    /// targeting gate `step` is preceded, under the same lock, by a passing
    /// unfenced [`resolve_gate_wait`](Db::resolve_gate_wait) at `at` — a
    /// release that landed between a rerun's snapshot (gate waiting) and its
    /// supersede of that wait.
    pub fn arm_gate_resolve_race(&self, step: &StepId, at: Timestamp) {
        self.state.lock().unwrap().gate_resolve_race = Some((step.clone(), at));
    }
}

/// The numeric suffix of an attempt id `a{n}` (0 for any other shape).
fn attempt_number(a: &Attempt) -> u64 {
    a.id.0
        .strip_prefix('a')
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(0)
}

/// Consume an armed [`InMemoryDb::fail_next_event_append`] if any of
/// `events` matches it: `Err` = the write fails (nothing may land).
fn take_event_append_failure(st: &mut InMemoryState, events: &[EventKind]) -> Result<(), DbError> {
    if let Some(matches) = st.event_append_failure {
        if events.iter().any(|e| matches(&e.kind)) {
            st.event_append_failure = None;
            return Err(DbError::Other(
                "injected: event append failed (crash between CAS and journal)".into(),
            ));
        }
    }
    Ok(())
}

/// [`Db::enqueue_outbox`] under the caller's lock. Idempotent on the key: a
/// duplicate enqueue is a no-op.
/// The run-status CAS's reopen bump (mirrors the Postgres `cas_run_status`):
/// moving `run` out of a terminal `from` opens its next generation and
/// clears the Run it was marked superseded by.
fn bump_reopen_generation_locked(st: &mut InMemoryState, run: &RunId, from: RunStatus) {
    if from.is_terminal() {
        *st.run_reopen_generations.entry(run.clone()).or_default() += 1;
        st.run_superseded_by.remove(run);
    }
}

fn enqueue_outbox_locked(st: &mut InMemoryState, msg: &OutboxMessage) {
    if st
        .outbox
        .iter()
        .any(|e| e.msg.idempotency_key == msg.idempotency_key)
    {
        return;
    }
    let id = OutboxId(st.outbox.len() as i64 + 1);
    let mut msg = msg.clone();
    msg.id = id;
    st.outbox.push(OutboxEntry {
        msg,
        claimed_until: None,
        claimed_by: None,
        dispatched: false,
        delivery_attempts: 0,
        dead_lettered: false,
    });
}

/// [`Db::set_attempt_outcome`] / [`Db::set_attempt_failure`] under the
/// caller's lock, with their terminal-by-intent guard.
fn stamp_attempt_locked(
    st: &mut InMemoryState,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    stamp: &scarab_engine::AttemptStamp,
) {
    let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) else {
        return;
    };
    let Some(a) = rec.attempts.iter_mut().find(|a| &a.id == attempt) else {
        return;
    };
    // Defense in depth: never downgrade a terminal-by-intent outcome
    // (`Superseded` from a rerun, `Cancelled` from a run cancel) — mirrors
    // the postgres `IS DISTINCT FROM` guards.
    if matches!(
        a.outcome,
        AttemptOutcome::Superseded | AttemptOutcome::Cancelled
    ) {
        return;
    }
    match stamp {
        scarab_engine::AttemptStamp::Outcome(outcome) => a.outcome = *outcome,
        scarab_engine::AttemptStamp::Failure { kind, detail } => {
            // Failure, cause and outcome move together (ADR-0056
            // amendment; 4cf03d7) — mirrors the single postgres UPDATE.
            a.failure = Some(*kind);
            a.failure_detail = detail.clone();
            a.outcome = AttemptOutcome::Failed;
        }
    }
}

/// [`Db::record_step_transition`]'s guard under the caller's lock, with the
/// [`InMemoryDb::arm_toctou_race`] seam: `Err(Conflict)` = the step is not in
/// `from`; `Ok` = it is, and NOTHING has been written yet.
fn check_step_transition_locked(
    st: &mut InMemoryState,
    run: &RunId,
    step: &StepId,
    from: StepStatus,
) -> Result<(), DbError> {
    // Test-only one-shot TOCTOU injector (see `arm_toctou_race`): fire before
    // the guard so the caller sees a `Conflict` against a step that has just
    // (as far as it can tell, concurrently) raced into `Running`.
    if matches!(&st.toctou_race, Some((s, _)) if s == step) {
        let (_, attempt) = st.toctou_race.take().unwrap();
        if let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) {
            rec.set_status(StepStatus::Running);
            rec.attempts.push(Attempt {
                id: attempt,
                started_at: Timestamp(0),
                failure: None,
                failure_detail: None,
                outcome: AttemptOutcome::Running,
            });
        }
        return Err(DbError::Conflict);
    }
    let rec = st
        .steps
        .get(&(run.clone(), step.clone()))
        .ok_or(DbError::Conflict)?;
    if rec.status != Some(from) {
        return Err(DbError::Conflict);
    }
    Ok(())
}

/// [`Db::resolve_gate_wait`] under the caller's lock — shared by the port and
/// the [`InMemoryDb::arm_gate_resolve_race`] seam.
fn resolve_gate_wait_locked(
    st: &mut InMemoryState,
    run: &RunId,
    step: &StepId,
    res: &scarab_engine::GateResolution,
) -> Option<AttemptId> {
    let rec = st.steps.get_mut(&(run.clone(), step.clone()))?;
    if rec.status != Some(StepStatus::Pending) {
        return None;
    }
    rec.attempts.sort_by_key(attempt_order_key);
    let (failure, outcome) = if res.passed {
        (None, AttemptOutcome::Succeeded)
    } else {
        (Some(FailureKind::Gate), AttemptOutcome::Failed)
    };
    let detail = res.attempt_detail();
    let close = |a: &mut Attempt| {
        a.failure = failure;
        a.failure_detail = detail.clone();
        a.outcome = outcome;
    };
    let (attempt, minted) = match &res.fence {
        Some(f) => {
            let a = rec
                .attempts
                .iter_mut()
                .find(|a| &a.id == f && a.outcome == AttemptOutcome::Running)?;
            close(a);
            (f.clone(), false)
        }
        None => match rec
            .attempts
            .last_mut()
            .filter(|a| a.outcome == AttemptOutcome::Running)
        {
            Some(a) => {
                close(a);
                (a.id.clone(), false)
            }
            None => {
                let n = rec.attempts.iter().map(attempt_number).max().unwrap_or(0) + 1;
                let id = AttemptId(format!("a{n}"));
                rec.attempts.push(Attempt {
                    id: id.clone(),
                    started_at: Timestamp(res.legacy_started_at.0.min(res.at.0)),
                    failure,
                    failure_detail: detail.clone(),
                    outcome,
                });
                (id, true)
            }
        },
    };
    rec.set_status(if res.passed {
        StepStatus::Succeeded
    } else {
        StepStatus::Failed
    });
    if let (true, Some(outputs)) = (res.passed, &res.outputs) {
        rec.results = outputs.clone();
        rec.evidence_attempt = Some(attempt.clone());
        st.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .results = outputs.clone();
    }
    for kind in scarab_engine::gate_resolution_events(step, &attempt, minted, res) {
        st.events.push(EventKind {
            version: scarab_engine::EVENT_VERSION,
            run: run.clone(),
            kind,
            at: res.at,
        });
    }
    Some(attempt)
}

impl Default for InMemoryDb {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic attempt ordering — mirrors the postgres `attempts()`
/// `ORDER BY CAST(substring(attempt_id FROM 2) AS INTEGER)`: mint order by the
/// numeric id suffix ALONE (attempt ids are minted `a{n}` — `a1`,`a2`,…).
/// Numeric, not lexical, so `a2` precedes `a10`. Every read path that returns
/// attempts sorts by this key so `.last()` (the frontier / latest attempt) is
/// stable and IDENTICAL to the postgres adapter. Never `started_at` (git-bug
/// 90d767d): it ties, and it can run backwards across a leader failover.
fn attempt_order_key(a: &Attempt) -> u64 {
    a.id.0
        .strip_prefix('a')
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(u64::MAX)
}

/// Append one output row to a stream's index as a fenced tail writer does,
/// under a tail lease this helper takes, after giving the stream's unit a
/// ledger with no values. For tests that seed a stored log without a tail.
pub async fn seed_log_row(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    object_key: &str,
    len: u64,
) -> LogChunkMeta {
    let stream = scarab_engine::LogStreamId::new(run, step, attempt);
    // Its own lease kind, never the tail lease a reader takes to mean the
    // log is still being stored.
    let resource = scarab_engine::LogLease::Append.resource(&stream);
    let lease = db.lease(&resource, "seed", 60_000).await.expect("lease");
    let writer = scarab_engine::LogWriter::holding(
        scarab_engine::LogLease::Append,
        &lease.held_by(&resource, "seed").expect("seed holds it"),
    );
    let gen = db
        .write_log_unit(&stream.unit(), None, 0, None, Timestamp(0))
        .await
        .expect("unit row");
    let meta = db
        .append_log_row(
            &stream,
            &scarab_engine::NewLogRow::output(
                scarab_engine::LogBody {
                    object_key: object_key.to_string(),
                    len,
                    sha256: Vec::new(),
                },
                gen,
            ),
            &writer,
            Timestamp(0),
        )
        .await
        .expect("append");
    // Let it go, so the next writer of the stream can take it.
    db.release_lease(&resource, "seed").await.expect("release");
    meta
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::{Db, RunId, StepId, Timestamp};

    /// The InMemoryDb round-trips a step's typed named results (ADR-0041): absent
    /// is the empty map, and a set map reads back with types preserved.
    #[tokio::test]
    async fn in_memory_db_round_trips_named_results() {
        let db = InMemoryDb::new();
        let run = RunId("r".into());
        let step = StepId("build".into());
        db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        db.create_step_run(&run, &step, None, &[], Timestamp(0))
            .await
            .unwrap();

        assert!(
            db.step_results(&run, &step).await.unwrap().is_empty(),
            "no results yet"
        );

        let mut results = std::collections::BTreeMap::new();
        results.insert("url".to_string(), serde_json::json!("https://svc"));
        results.insert("replicas".to_string(), serde_json::json!(3));
        db.set_step_results(&run, &step, &AttemptId("a1".into()), &results)
            .await
            .unwrap();

        let got = db.step_results(&run, &step).await.unwrap();
        assert_eq!(got.get("url").unwrap(), &serde_json::json!("https://svc"));
        assert_eq!(
            got.get("replicas").unwrap(),
            &serde_json::json!(3),
            "int type preserved"
        );
    }
}
