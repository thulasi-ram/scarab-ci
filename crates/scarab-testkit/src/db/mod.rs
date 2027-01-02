//! InMemoryDb: the in-process stand-in for the durable store, as the
//! engine's `Db` port and the forge's `ForgeConnectionStore`. This module
//! holds its state and records, its inherent methods (seeding, fault
//! injection, interleaving hooks) and the helpers several of its store
//! impls share; each sub-trait of `Db` is implemented in its own child
//! module.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use scarab_engine::lease::LeaderTerm;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, ConcurrencyPolicy, Db, DbError, EventKind, FailureKind,
    LogChunkMeta, OutboxId, OutboxMessage, RunId, RunStatus, ServiceStatus, StepId, StepRun,
    StepSpec, StepStatus, Timestamp,
};

use crate::clock::FakeClock;

mod admission;
mod cache;
mod connections;
mod evidence;
mod gates;
mod github_apps;
mod journal;
mod leases;
mod logs;
mod retention;
mod run_creation;
mod run_facts;
mod runs;
mod steps;

/// A log stream's (or unit's) key in the in-memory state.
fn log_key(s: &scarab_engine::LogStreamId) -> (RunId, StepId, AttemptId) {
    (s.run.clone(), s.step.clone(), s.attempt.clone())
}

// ---------------------------------------------------------------------------
// InMemoryDb — in-process durable store stand-in
// ---------------------------------------------------------------------------

/// The one-shot crash of [`InMemoryDb::fail_next_event_append`]: armed with
/// a payload predicate, it fails the first event write that matches and is
/// spent.
#[derive(Default)]
struct EventAppendFailure(Option<fn(&scarab_engine::EventPayload) -> bool>);

impl EventAppendFailure {
    fn arm(&mut self, matches: fn(&scarab_engine::EventPayload) -> bool) {
        self.0 = Some(matches);
    }

    fn armed(&self) -> bool {
        self.0.is_some()
    }

    /// `Err` when one of `events` matches the armed predicate (the write
    /// fails, nothing may land), which spends it.
    fn take(&mut self, events: &[EventKind]) -> Result<(), DbError> {
        if let Some(matches) = self.0 {
            if events.iter().any(|e| matches(&e.kind)) {
                self.0 = None;
                return Err(DbError::Other(
                    "injected: event append failed (crash between CAS and journal)".into(),
                ));
            }
        }
        Ok(())
    }
}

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

impl OutboxEntry {
    /// Still to be delivered: what a claim, the depth and the age of the
    /// outbox count.
    fn pending(&self) -> bool {
        !self.dispatched && !self.dead_lettered
    }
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
    /// For a `plugin` gate, the connection it chose in each slot (ADR 0097
    /// §3), as Run creation stored it.
    gate_connections: Option<std::collections::BTreeMap<String, String>>,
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
    /// A move to `Failed` clears the allowed-failure mark on the latest
    /// attempt, as the Postgres CAS does; only an allowed `Failure` stamp in
    /// the same commit sets it again.
    fn set_status(&mut self, to: StepStatus) {
        self.status = Some(to);
        self.status_changed = next_status_change();
        if to == StepStatus::Failed {
            if let Some(a) = self
                .attempts
                .iter_mut()
                .max_by_key(|a| attempt_order_key(a))
            {
                a.allowed_failure = false;
            }
        }
    }

    /// [`StepRun::is_allowed_failure`] on the stored row.
    fn is_allowed_failure(&self) -> bool {
        self.status == Some(StepStatus::Failed)
            && (self.check_lane().is_some()
                || self
                    .attempts
                    .iter()
                    .max_by_key(|a| attempt_order_key(a))
                    .is_some_and(|a| a.allowed_failure))
    }

    /// The Check lane in the stored spec. The Postgres store keeps it in a
    /// column of its own, written with the spec.
    fn check_lane(&self) -> Option<String> {
        self.spec.as_ref().and_then(|s| s.check_lane.clone())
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

/// One webhook delivery row (mirrors `webhook_deliveries`, ADR-0083 §7).
struct DeliveryRow {
    at: i64,
    unfinished: bool,
    pins: Option<scarab_forge::DeliveryPins>,
    try_until: Option<i64>,
    /// The lease holder's token (`webhook_deliveries.try_token`).
    try_token: Option<String>,
}

#[derive(Default)]
struct InMemoryState {
    /// The append-only event log.
    events: Vec<EventKind>,
    /// Current run statuses — the "state table" the real store keeps.
    runs: HashMap<RunId, RunStatus>,
    /// Per-run reopen generation ([`RunStore::run_reopen_generation`]); absent = 0.
    ///
    /// [`RunStore::run_reopen_generation`]: scarab_engine::stores::RunStore::run_reopen_generation
    run_reopen_generations: HashMap<RunId, u64>,
    /// Per-run intervention count (`runs.rearm_seq`, [`RunStore::run_guard`]);
    /// absent = 0.
    ///
    /// [`RunStore::run_guard`]: scarab_engine::stores::RunStore::run_guard
    run_rearm_seqs: HashMap<RunId, u64>,
    /// When each Run last claimed its commit status name (mirrors
    /// `runs.status_claimed_at`; no Run here is older than that column).
    run_status_claimed: HashMap<RunId, Timestamp>,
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
    /// The transactional outbox, by id.
    outbox: Vec<OutboxEntry>,
    /// The id of the message enqueued last. Never given twice: messages are
    /// deleted.
    last_outbox_id: i64,
    /// Per-(run, step, attempt) log-chunk index (offsets only, no bodies).
    logs: HashMap<(RunId, StepId, AttemptId), Vec<LogChunkMeta>>,
    /// Per-stream `log_streams` rows.
    log_streams: HashMap<(RunId, StepId, AttemptId), scarab_engine::LogStreamRow>,
    /// Per-unit `log_units` rows and their sealed generations.
    log_units: HashMap<(RunId, StepId, AttemptId), scarab_engine::LogUnitRow>,
    log_unit_values: HashMap<(RunId, StepId, AttemptId), Vec<scarab_engine::SealedGeneration>>,
    /// Runs whose log index was pruned, by when, until the second delete of
    /// their bodies.
    log_redeletes: HashMap<RunId, Timestamp>,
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
    /// The Idempotency key each keyed run holds (mirrors `runs.start_key`
    /// and `runs.start_request`).
    start_keys: HashMap<RunId, scarab_engine::RunStartKey>,
    /// Per-run Workspace-Snapshot **pin** (ADR-0061 s5): `(by, at)` while pinned,
    /// absent otherwise — mirrors `runs.snapshots_pinned_{at,by}`.
    snapshot_pins: HashMap<RunId, (Option<String>, Timestamp)>,
    /// Per-run supersede key `(repo, ref, pipeline)`.
    supersede_keys: HashMap<RunId, String>,
    /// Per-run superseding Run (mirrors `runs.superseded_by`).
    run_superseded_by: HashMap<RunId, RunId>,
    /// Per-run where it was stopped when replaced (mirrors
    /// `runs.replaced_while`).
    run_replaced_while: HashMap<RunId, scarab_engine::ReplacedWhile>,
    /// Per-run commit point (mirrors `runs.commit_points`).
    run_commit_points: HashMap<RunId, Vec<StepId>>,
    /// Per-run arrival time (mirrors `runs.arrived_at`).
    run_arrived_at: HashMap<RunId, Timestamp>,
    /// Per-run project (fairness) and admission priority.
    run_project: HashMap<RunId, String>,
    run_priority: HashMap<RunId, i32>,
    run_tenant: HashMap<RunId, (String, String)>,
    /// Per-run forge id of its repository (mirrors the `forge_repo_id` run
    /// column).
    run_repository_id: HashMap<RunId, u64>,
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
    /// Where each bound repo's webhook posts (flow audit A1), and when, on
    /// the store's clock, it moved there from the shared endpoint (the
    /// Postgres `forge_repos.hook_moved_at`).
    forge_repo_hooks: HashMap<(String, String), (scarab_forge::RepoHook, Option<i64>)>,
    /// Each bound repo's forge id (flow audit B11; the Postgres
    /// `forge_repos.forge_repo_id`). A bind through another connection, an
    /// unbind and a connection's delete drop the entry. The flag is
    /// `forge_repos.forge_repo_id_by_admin`.
    forge_repo_ids: HashMap<(String, String), (u64, bool)>,
    /// Connections owned by the declarative `connections:` config, not the DB
    /// (ADR-0060 part D single-owner marker; the `owned_by_config` column).
    forge_config_owned: std::collections::HashSet<String>,
    /// The GitHub Apps Orgs registered (git-bug 0765b19; the Postgres
    /// `github_apps`), by App id.
    github_apps: std::collections::BTreeMap<u64, scarab_forge::RegisteredGithubApp>,
    /// App id -> until when (unix ms) a rotation of its webhook secret is
    /// claimed.
    hook_rotations: std::collections::BTreeMap<u64, i64>,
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
    /// [`record_delivery_refusal`].
    ///
    /// [`record_delivery_refusal`]: scarab_engine::stores::RunCreationStore::record_delivery_refusal
    delivery_refusal_failure: bool,
    /// Lease table: resource → (owner, expiry instant, term).
    leases: HashMap<String, (String, std::time::Instant, i64)>,
    /// Periodic claims: name → when it was last claimed (the caller's ms).
    periodic_claims: HashMap<String, i64>,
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
    /// Test-only fault injector: runs whose [`run_services`] reads fail with
    /// a backend error. See [`InMemoryDb::fail_run_services_reads`].
    ///
    /// [`run_services`]: scarab_engine::stores::RunStore::run_services
    unreadable_services: std::collections::HashSet<RunId>,
    /// Test-only fault injector: runs whose [`run_trigger_record`] reads fail
    /// with a backend error. See [`InMemoryDb::fail_trigger_reads`].
    ///
    /// [`run_trigger_record`]: scarab_engine::stores::JournalStore::run_trigger_record
    unreadable_triggers: std::collections::HashSet<RunId>,
    /// Test-only one-shot crash injector (git-bug 586187a): the next event
    /// write whose payload matches fails with a backend error. A standalone
    /// [`append_event`] fails alone; inside an atomic unit
    /// ([`commit_step_transition`]) the whole unit
    /// fails with nothing landed — the Postgres rollback. See
    /// [`InMemoryDb::fail_next_event_append`].
    ///
    /// [`append_event`]: scarab_engine::stores::JournalStore::append_event
    /// [`commit_step_transition`]: scarab_engine::stores::StepStore::commit_step_transition
    event_append_failure: EventAppendFailure,
    /// Test-only one-shot interleaving (slice b1-fix): when armed for a gate,
    /// the next [`close_running_attempt`] on it
    /// first resolves the gate (pass, unfenced, at the armed instant) — a
    /// concurrent release that committed between a caller's snapshot and its
    /// close. See [`InMemoryDb::arm_gate_resolve_race`].
    ///
    /// [`close_running_attempt`]: scarab_engine::stores::StepStore::close_running_attempt
    gate_resolve_race: Option<(StepId, Timestamp)>,
    /// The `uploads` rows, by id (implemented beside Run creation, which
    /// claims them).
    uploads: std::collections::BTreeMap<String, scarab_engine::ports::Upload>,
    /// The `run_file_inputs` rows, per Run, in insertion order.
    run_file_roots: HashMap<RunId, Vec<scarab_engine::ports::RunFileRoot>>,
    /// Test-only one-shot fault: the next `run_file_roots` read fails with a
    /// backend error. See [`InMemoryDb::fail_next_run_file_roots`].
    run_file_roots_failure: bool,
    /// The `run_secret_inputs` rows by `(run, name)`.
    secret_inputs: std::collections::BTreeMap<(String, String), run_creation::SecretInputRow>,
    /// Test-only one-shot faults of a keyed Run creation. See
    /// [`InMemoryDb::lose_next_keyed_creation_answer`] and
    /// [`InMemoryDb::fail_next_start_key_read`].
    keyed_creation_answer_lost: bool,
    start_key_read_failure: bool,
    /// Test-only one-shot fault: the next `run_status` read fails. See
    /// [`InMemoryDb::fail_next_run_status_read`].
    run_status_read_failure: bool,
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
    /// Where a reach decided by a gate's condition records its `gate.resolve`
    /// decision ([`record_policy_decisions_in`](Self::record_policy_decisions_in)).
    /// The Postgres store writes it in the reach's transaction; with none
    /// set it is dropped.
    policy_log: Mutex<Option<Arc<dyn scarab_policy::store::PolicyStore>>>,
    /// How often each Step's launch spec was read
    /// ([`step_spec_reads`](Self::step_spec_reads)).
    spec_reads: Mutex<HashMap<(RunId, StepId), usize>>,
    /// How often `enqueue_outbox` was called
    /// ([`outbox_enqueues`](Self::outbox_enqueues)).
    outbox_enqueues: AtomicU64,
    /// How often `asks_of_gates` was called ([`ask_reads`](Self::ask_reads)).
    ask_reads: AtomicU64,
    file_deletions: Mutex<Vec<scarab_engine::RunFileDeletion>>,
}

impl InMemoryDb {
    /// An admin has asked to delete `kinds` of the files of `run` early, and it is not
    /// finished.
    pub fn delete_run_files(&self, run: &RunId, kinds: &[scarab_engine::RunFileKind]) {
        let kinds = kinds
            .iter()
            .map(|kind| scarab_engine::FileDeletionProgress {
                kind: *kind,
                state: scarab_engine::FileDeletionState::Waiting,
                objects: 0,
                bytes: 0,
                finished_at: None,
                kept: 0,
                needed_by: Vec::new(),
            });
        let deletion = scarab_engine::RunFileDeletion {
            id: format!("deletion-of-{}", run.0),
            run: run.clone(),
            requested_by: "ada".into(),
            requested_at: Timestamp(0),
            reason: "a token was printed".into(),
            run_status: RunStatus::Succeeded,
            run_ended_at: Timestamp(0),
            approved_gate: false,
            deploy_run: false,
            attempts: Default::default(),
            last_take: None,
            finished_at: None,
            late_objects: 0,
            kinds: kinds.collect(),
        };
        self.file_deletions.lock().unwrap().push(deletion);
    }

    fn uploaded_files_deleted(&self, run: &RunId) -> bool {
        let kind = scarab_engine::RunFileKind::UploadedFiles;
        let all = self.file_deletions.lock().unwrap();
        all.iter()
            .any(|d| &d.run == run && d.kinds.iter().any(|k| k.kind == kind))
    }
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
            state: Mutex::new(InMemoryState::new(epoch)),
            interleave: Mutex::new(None),
            clock: Mutex::new(None),
            policy_log: Mutex::new(None),
            file_deletions: Mutex::default(),
            spec_reads: Mutex::default(),
            outbox_enqueues: AtomicU64::new(0),
            ask_reads: AtomicU64::new(0),
        }
    }

    /// How many times `enqueue_outbox` was called, a message whose key was
    /// already there included: a write each on Postgres, for a caller that
    /// writes on every pass.
    pub fn outbox_enqueues(&self) -> u64 {
        self.outbox_enqueues.load(Ordering::Relaxed)
    }

    /// How many times `asks_of_gates` was called: a query each on Postgres.
    pub fn ask_reads(&self) -> u64 {
        self.ask_reads.load(Ordering::Relaxed)
    }

    /// How many times `step_spec` was asked for this Step: a query each on
    /// Postgres, for a caller that asks on every pass.
    pub fn step_spec_reads(&self, run: &RunId, step: &StepId) -> usize {
        let reads = self.spec_reads.lock().unwrap();
        reads
            .get(&(run.clone(), step.clone()))
            .copied()
            .unwrap_or(0)
    }

    /// Record the `gate.resolve` decisions a gate's condition is decided
    /// with in `policies`, as the Postgres store records them in its
    /// `policy_decisions` table with the reach (ADR-0091 §2).
    pub fn record_policy_decisions_in(&self, policies: Arc<dyn scarab_policy::store::PolicyStore>) {
        *self.policy_log.lock().unwrap() = Some(policies);
    }

    /// Read the delivery rows' clock from `clock` (test seam, ADR-0083): a
    /// test that drives the server's [`FakeClock`] gives the store the same
    /// one, so a Run's `created_at` and a delivery's `at` compare as they do
    /// on one database.
    pub fn use_clock(&self, clock: Arc<FakeClock>) {
        *self.clock.lock().unwrap() = Some(clock);
    }

    /// The state, locked. Take it after any
    /// [`interleave_point`](Self::interleave_point): the hook calls back into
    /// this store, and the lock is a std `Mutex`.
    fn state(&self) -> std::sync::MutexGuard<'_, InMemoryState> {
        self.state.lock().unwrap()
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
        self.state().expire_delivery_try(forge, delivery_id);
    }

    /// The delivery row of `delivery_id`, as `(unfinished, try held, pins)`,
    /// or `None` when there is none.
    pub fn delivery_row(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
    ) -> Option<(bool, bool, Option<scarab_forge::DeliveryPins>)> {
        self.state().delivery_row(forge, delivery_id)
    }

    /// Fail the next [`record_delivery_refusal`]
    /// with a store error, nothing written (test seam).
    ///
    /// [`record_delivery_refusal`]: scarab_engine::stores::RunCreationStore::record_delivery_refusal
    pub fn fail_next_delivery_refusal(&self) {
        self.state().fail_next_delivery_refusal();
    }

    /// Write the next Run [`begin_keyed_run_creation`] writes, and answer a
    /// store error (test seam): a commit whose answer was lost.
    ///
    /// [`begin_keyed_run_creation`]: scarab_engine::stores::RunCreationStore::begin_keyed_run_creation
    pub fn lose_next_keyed_creation_answer(&self) {
        self.state().lose_next_keyed_creation_answer();
    }

    /// Fail the next [`start_key_holder`] read with a store error (test
    /// seam).
    ///
    /// [`start_key_holder`]: scarab_engine::stores::RunCreationStore::start_key_holder
    pub fn fail_next_start_key_read(&self) {
        self.state().fail_next_start_key_read();
    }

    /// Fail the next [`run_status`] read with a store error (test seam).
    ///
    /// [`run_status`]: scarab_engine::stores::RunStore::run_status
    pub fn fail_next_run_status_read(&self) {
        self.state().fail_next_run_status_read();
    }

    /// Fail the next [`run_file_roots`] read with a store error (test seam):
    /// what a reader that must fail closed sees when the database is down.
    ///
    /// [`run_file_roots`]: scarab_engine::stores::RunFileStore::run_file_roots
    pub fn fail_next_run_file_roots(&self) {
        self.state().fail_next_run_file_roots();
    }

    /// The run that replaced `run`, if any (`runs.replaced_by`).
    pub fn replaced_by(&self, run: &RunId) -> Option<RunId> {
        self.state().replaced_by(run)
    }

    /// Record `unit` as running when the ledger was added (what migration
    /// 0099 writes to `log_legacy_units`): an earlier version launched it.
    pub fn seed_log_legacy_unit(&self, unit: &scarab_engine::LogStreamId) {
        self.state().seed_log_legacy_unit(unit);
    }

    /// The log store's epoch (`log_store_epoch.at`), ms.
    pub fn log_store_epoch(&self) -> i64 {
        self.state().log_store_epoch()
    }

    /// Run `hook` to completion at the start of the next call of `method`
    /// (test seam): models another task — a scheduler tick on this replica or
    /// another — that commits between two of a caller's separate writes.
    /// Constructs the interleaving instead of scheduling it. Supported
    /// methods: `set_run_params`, `set_run_concurrency`,
    /// `commit_step_transition`, `append_event`, `commit_intervention`,
    /// `commit_run_transition`, `run_status`, `run_services`, `create_run_service`,
    /// `record_service_handle`, `set_attempt_handle`,
    /// `promote_step`, `skip_unchanged_step`, `steps_of_run` (which
    /// `steps_with_rearm_seq` also fires),
    /// `begin_delivery_try`,
    /// `delivery_outcomes`, `begin_run_creation` (also the first row of a
    /// delivery's Run and of a keyed one), `finish_run_creation`, `record_delivery_refusal`,
    /// `newest_refusal_statuses` (only the forge status drain calls it).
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
        self.state().seed_run(run, status);
    }

    /// Seed a step row with a status and optional launch spec.
    pub fn seed_step(
        &self,
        run: &RunId,
        step: &StepId,
        status: StepStatus,
        spec: Option<StepSpec>,
    ) {
        self.state().seed_step(run, step, status, spec);
    }

    /// Seed steps as `Ready` (convenience for claim-based tests).
    pub fn seed_ready(&self, steps: Vec<StepRun>) {
        self.state().seed_ready(steps);
    }

    /// Arm a one-shot TOCTOU race (test seam for the ADR-0056 orphan fix): the
    /// next [`record_step_transition`] targeting
    /// `step` is rejected as a `Conflict` after the store flips `step` to
    /// `Running` with a freshly-minted `attempt` — modelling a descendant that
    /// raced into `Running` between a rerun's snapshot and its guarded re-arm.
    ///
    /// [`record_step_transition`]: scarab_engine::stores::StepStore::record_step_transition
    pub fn arm_toctou_race(&self, step: &StepId, attempt: &AttemptId) {
        self.state().arm_toctou_race(step, attempt);
    }

    /// Make `run` a **poison run** (test seam for ADR-0059 tick isolation): its
    /// per-run reads — `superseded_by` (which the admit leg makes for every
    /// Pending run) and `steps_of_run` (on the advance leg) — fail with a backend error until
    /// [`heal_run`](Self::heal_run) clears it. Models the class of fault the
    /// tick must isolate: one run that cannot be driven forward, for a reason
    /// that has nothing to do with any other run.
    pub fn poison_run(&self, run: &RunId) {
        self.state().poison_run(run);
    }

    /// Make every [`run_services`] read of `run` fail with a backend error
    /// until [`heal_run`](Self::heal_run) clears it: a Run whose shared
    /// services cannot be read, while its other reads work.
    ///
    /// [`run_services`]: scarab_engine::stores::RunStore::run_services
    pub fn fail_run_services_reads(&self, run: &RunId) {
        self.state().fail_run_services_reads(run);
    }

    /// Make every [`run_trigger_record`] read of `run` fail with a backend
    /// error until [`heal_run`](Self::heal_run) clears it: what started the
    /// Run, and whether it is fork code, cannot be read.
    ///
    /// [`run_trigger_record`]: scarab_engine::stores::JournalStore::run_trigger_record
    pub fn fail_trigger_reads(&self, run: &RunId) {
        self.state().fail_trigger_reads(run);
    }

    /// Arm a one-shot crash between a step's CAS and its journal (test seam
    /// for git-bug 586187a): the next event write whose payload satisfies
    /// `matches` fails. A store that writes the CAS and its events as one
    /// unit loses both; one that writes them separately keeps the CAS and
    /// loses the event — the crash-between window, constructed.
    pub fn fail_next_event_append(&self, matches: fn(&scarab_engine::EventPayload) -> bool) {
        self.state().fail_next_event_append(matches);
    }

    /// Whether a [`fail_next_event_append`](Self::fail_next_event_append)
    /// is still armed — `false` once it fired.
    pub fn event_append_failure_armed(&self) -> bool {
        self.state().event_append_failure_armed()
    }

    /// Clear a [`poison_run`](Self::poison_run),
    /// [`fail_run_services_reads`](Self::fail_run_services_reads) or
    /// [`fail_trigger_reads`](Self::fail_trigger_reads) injection — the transient case,
    /// where a later tick simply succeeds.
    pub fn heal_run(&self, run: &RunId) {
        self.state().heal_run(run);
    }

    /// Arm a one-shot gate-resolve race (test seam for the b1-fix re-arm
    /// ordering): the next [`close_running_attempt`]
    /// targeting gate `step` is preceded, under the same lock, by a passing
    /// unfenced [`resolve_gate_wait`] at `at` — a
    /// release that landed between a rerun's snapshot (gate waiting) and its
    /// supersede of that wait.
    ///
    /// [`close_running_attempt`]: scarab_engine::stores::StepStore::close_running_attempt
    /// [`resolve_gate_wait`]: scarab_engine::stores::GateStore::resolve_gate_wait
    pub fn arm_gate_resolve_race(&self, step: &StepId, at: Timestamp) {
        self.state().arm_gate_resolve_race(step, at);
    }
}

/// The `n` of an attempt id `a<n>` with 1 to 18 digits; `None` for any
/// other id.
fn attempt_number(a: &Attempt) -> Option<u64> {
    a.id.0
        .strip_prefix('a')
        .filter(|n| (1..=18).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<u64>().ok())
}

/// The store's state. Every read and write of a field goes through a
/// method of this type: the test seams here, and each store's own methods in
/// its child module. `InMemoryDb`'s methods lock it and call them.
impl InMemoryState {
    fn new(log_store_epoch: i64) -> Self {
        Self {
            log_store_epoch,
            ..Self::default()
        }
    }

    fn expire_delivery_try(&mut self, forge: scarab_forge::ForgeKind, delivery_id: &str) {
        if let Some(row) = self
            .webhook_deliveries
            .get_mut(&(forge.as_str().to_string(), delivery_id.to_string()))
        {
            row.try_until = Some(i64::MIN);
        }
    }

    fn delivery_row(
        &self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
    ) -> Option<(bool, bool, Option<scarab_forge::DeliveryPins>)> {
        self.webhook_deliveries
            .get(&(forge.as_str().to_string(), delivery_id.to_string()))
            .map(|r| (r.unfinished, r.try_until.is_some(), r.pins.clone()))
    }

    fn fail_next_delivery_refusal(&mut self) {
        self.delivery_refusal_failure = true;
    }

    fn lose_next_keyed_creation_answer(&mut self) {
        self.keyed_creation_answer_lost = true;
    }

    fn fail_next_start_key_read(&mut self) {
        self.start_key_read_failure = true;
    }

    fn fail_next_run_status_read(&mut self) {
        self.run_status_read_failure = true;
    }

    fn fail_next_run_file_roots(&mut self) {
        self.run_file_roots_failure = true;
    }

    /// Whether a [`InMemoryDb::fail_next_run_file_roots`] is armed;
    /// disarms it.
    fn take_run_file_roots_failure(&mut self) -> bool {
        std::mem::take(&mut self.run_file_roots_failure)
    }

    fn replaced_by(&self, run: &RunId) -> Option<RunId> {
        self.run_replaced_by.get(run).cloned()
    }

    fn seed_log_legacy_unit(&mut self, unit: &scarab_engine::LogStreamId) {
        self.log_legacy_units.insert(log_key(unit));
    }

    fn log_store_epoch(&self) -> i64 {
        self.log_store_epoch
    }

    fn seed_run(&mut self, run: &RunId, status: RunStatus) {
        self.runs.insert(run.clone(), status);
    }

    fn seed_step(
        &mut self,
        run: &RunId,
        step: &StepId,
        status: StepStatus,
        spec: Option<StepSpec>,
    ) {
        let key = match self.steps.get(&(run.clone(), step.clone())) {
            Some(rec) => rec.key.clone(),
            None => mint_step_key(&self.steps, run),
        };
        self.steps.insert(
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
                gate_connections: None,
                status_changed: next_status_change(),
            },
        );
    }

    fn seed_ready(&mut self, steps: Vec<StepRun>) {
        for s in steps {
            let key = match (&s.key, self.steps.get(&(s.run.clone(), s.step.clone()))) {
                (Some(key), _) => key.clone(),
                (None, Some(rec)) => rec.key.clone(),
                (None, None) => mint_step_key(&self.steps, &s.run),
            };
            self.steps.insert(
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
                    gate_connections: None,
                    status_changed: next_status_change(),
                },
            );
        }
    }

    fn arm_toctou_race(&mut self, step: &StepId, attempt: &AttemptId) {
        self.toctou_race = Some((step.clone(), attempt.clone()));
    }

    fn poison_run(&mut self, run: &RunId) {
        self.poisoned_runs.insert(run.clone());
    }

    fn fail_next_event_append(&mut self, matches: fn(&scarab_engine::EventPayload) -> bool) {
        self.event_append_failure.arm(matches);
    }

    fn event_append_failure_armed(&self) -> bool {
        self.event_append_failure.armed()
    }

    fn heal_run(&mut self, run: &RunId) {
        self.poisoned_runs.remove(run);
        self.unreadable_services.remove(run);
        self.unreadable_triggers.remove(run);
    }

    fn fail_trigger_reads(&mut self, run: &RunId) {
        self.unreadable_triggers.insert(run.clone());
    }

    fn fail_run_services_reads(&mut self, run: &RunId) {
        self.unreadable_services.insert(run.clone());
    }

    /// `Err` while [`InMemoryDb::fail_run_services_reads`] holds for `run`:
    /// what [`RunStore::run_services`] answers then.
    ///
    /// [`RunStore::run_services`]: scarab_engine::stores::RunStore::run_services
    pub(super) fn services_readable(&self, run: &RunId) -> Result<(), scarab_engine::DbError> {
        if self.unreadable_services.contains(run) {
            return Err(scarab_engine::DbError::Other(format!(
                "injected: run {}'s services cannot be read",
                run.0
            )));
        }
        Ok(())
    }

    fn arm_gate_resolve_race(&mut self, step: &StepId, at: Timestamp) {
        self.gate_resolve_race = Some((step.clone(), at));
    }

    /// The stream's `log_streams` row, created from its stored rows when
    /// missing.
    fn stream_row(
        &mut self,
        key: &(RunId, StepId, AttemptId),
        _now: Timestamp,
    ) -> scarab_engine::LogStreamRow {
        if let Some(s) = self.log_streams.get(key) {
            return s.clone();
        }
        let rows = self.logs.get(key).map(Vec::as_slice).unwrap_or_default();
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
        self.log_streams.insert(key.clone(), row.clone());
        row
    }

    /// The in-memory leader fence (git-bug aaf4e3e): `leader` still holds its
    /// lease term, or [`DbError::NotLeader`]. Called with the state lock held, so
    /// the check and the write after it are one step, as the postgres fenced
    /// transaction is, and a takeover (`lease`, under the same lock) is ordered
    /// before or after it, never between. There are no lock waits here, so a
    /// fenced write never times out ([`DbError::FenceTimeout`] is postgres-only).
    fn holds_leader_term(&self, leader: &LeaderTerm) -> Result<(), DbError> {
        match self.leases.get(leader.resource()) {
            Some((owner, _, term)) if owner == leader.owner() && *term == leader.term() => Ok(()),
            _ => Err(DbError::NotLeader),
        }
    }

    /// Consume an armed [`InMemoryDb::fail_next_event_append`] if any of
    /// `events` matches it: `Err` = the write fails (nothing may land).
    fn take_event_append_failure(&mut self, events: &[EventKind]) -> Result<(), DbError> {
        self.event_append_failure.take(events)
    }

    /// The run-status CAS's reopen bump (mirrors the Postgres `cas_run_status`):
    /// moving `run` out of a terminal `from` opens its next generation and
    /// clears the Run it was marked superseded by.
    fn bump_reopen_generation(&mut self, run: &RunId, from: RunStatus) {
        if from.is_terminal() {
            *self.run_reopen_generations.entry(run.clone()).or_default() += 1;
            self.run_superseded_by.remove(run);
            self.run_replaced_while.remove(run);
        }
    }

    /// [`JournalStore::enqueue_outbox`] under the caller's lock. Idempotent on the key: a
    /// duplicate enqueue is a no-op.
    ///
    /// [`JournalStore::enqueue_outbox`]: scarab_engine::stores::JournalStore::enqueue_outbox
    fn enqueue_outbox(&mut self, msg: &OutboxMessage) {
        if self
            .outbox
            .iter()
            .any(|e| e.msg.idempotency_key == msg.idempotency_key)
        {
            return;
        }
        self.last_outbox_id += 1;
        let mut msg = msg.clone();
        msg.id = OutboxId(self.last_outbox_id);
        self.outbox.push(OutboxEntry {
            msg,
            claimed_until: None,
            claimed_by: None,
            dispatched: false,
            delivery_attempts: 0,
            dead_lettered: false,
        });
    }

    /// [`StepStore::set_attempt_outcome`] / [`StepStore::set_attempt_failure`] under the
    /// caller's lock, with their terminal-by-intent guard.
    ///
    /// [`StepStore::set_attempt_outcome`]: scarab_engine::stores::StepStore::set_attempt_outcome
    /// [`StepStore::set_attempt_failure`]: scarab_engine::stores::StepStore::set_attempt_failure
    fn stamp_attempt(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        stamp: &scarab_engine::AttemptStamp,
    ) {
        let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) else {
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
            scarab_engine::AttemptStamp::Failure {
                kind,
                detail,
                exit_code,
                allowed,
            } => {
                // Failure, cause and outcome move together (ADR-0056
                // amendment; 4cf03d7) — mirrors the single postgres UPDATE.
                a.failure = Some(*kind);
                a.failure_detail = detail.clone();
                a.outcome = AttemptOutcome::Failed;
                if exit_code.is_some() {
                    a.exit_code = *exit_code;
                }
                // Only ever set: a re-driven stamp never clears it.
                a.allowed_failure |= *allowed;
            }
        }
    }

    /// [`StepStore::record_step_transition`]'s guard under the caller's lock, with the
    /// [`InMemoryDb::arm_toctou_race`] seam: `Err(Conflict)` = the step is not in
    /// `from`; `Ok` = it is, and NOTHING has been written yet.
    ///
    /// [`StepStore::record_step_transition`]: scarab_engine::stores::StepStore::record_step_transition
    fn check_step_transition(
        &mut self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
    ) -> Result<(), DbError> {
        // Test-only one-shot TOCTOU injector (see `arm_toctou_race`): fire before
        // the guard so the caller sees a `Conflict` against a step that has just
        // (as far as it can tell, concurrently) raced into `Running`.
        if matches!(&self.toctou_race, Some((s, _)) if s == step) {
            let (_, attempt) = self.toctou_race.take().unwrap();
            if let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) {
                rec.set_status(StepStatus::Running);
                rec.attempts.push(Attempt {
                    id: attempt,
                    started_at: Timestamp(0),
                    failure: None,
                    failure_detail: None,
                    outcome: AttemptOutcome::Running,
                    exit_code: None,
                    allowed_failure: false,
                });
            }
            return Err(DbError::Conflict);
        }
        let rec = self
            .steps
            .get(&(run.clone(), step.clone()))
            .ok_or(DbError::Conflict)?;
        if rec.status != Some(from) {
            return Err(DbError::Conflict);
        }
        Ok(())
    }

    /// `run`'s intervention count (`runs.rearm_seq`).
    fn rearm_seq(&self, run: &RunId) -> u64 {
        self.run_rearm_seqs.get(run).copied().unwrap_or(0)
    }

    /// `Conflict` once an intervention was committed on `run` since
    /// `rearm_seq` was read.
    fn holds_rearm_seq(&self, run: &RunId, rearm_seq: u64) -> Result<(), DbError> {
        if self.rearm_seq(run) != rearm_seq {
            return Err(DbError::Conflict);
        }
        Ok(())
    }

    /// Fire the [`InMemoryDb::arm_gate_resolve_race`] seam when it is armed for
    /// `step`: a peer's release, a pass with no fence, lands first.
    fn land_gate_resolve_race(&mut self, run: &RunId, step: &StepId) {
        let Some((_, at)) = self.gate_resolve_race.take_if(|(s, _)| s == step) else {
            return;
        };
        let released = scarab_engine::GateResolution {
            passed: true,
            reason: "released".to_string(),
            expired: false,
            by: None,
            via: None,
            fence: None,
            legacy_started_at: at,
            at,
            outputs: None,
            condition: None,
        };
        self.resolve_gate_wait(run, step, &released);
    }

    /// [`GateStore::resolve_gate_wait`] under the caller's lock — shared by the port and
    /// the [`InMemoryDb::arm_gate_resolve_race`] seam.
    ///
    /// [`GateStore::resolve_gate_wait`]: scarab_engine::stores::GateStore::resolve_gate_wait
    fn resolve_gate_wait(
        &mut self,
        run: &RunId,
        step: &StepId,
        res: &scarab_engine::GateResolution,
    ) -> Option<AttemptId> {
        let rec = self.steps.get_mut(&(run.clone(), step.clone()))?;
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
                    let n = rec
                        .attempts
                        .iter()
                        .filter_map(attempt_number)
                        .max()
                        .unwrap_or(0)
                        + 1;
                    let id = AttemptId(format!("a{n}"));
                    rec.attempts.push(Attempt {
                        id: id.clone(),
                        started_at: Timestamp(res.legacy_started_at.0.min(res.at.0)),
                        failure,
                        failure_detail: detail.clone(),
                        outcome,
                        exit_code: None,
                        allowed_failure: false,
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
            self.attempt_evidence
                .entry((run.clone(), step.clone(), attempt.clone()))
                .or_default()
                .results = outputs.clone();
        }
        for kind in scarab_engine::gate_resolution_events(step, &attempt, minted, res) {
            self.events.push(EventKind {
                version: scarab_engine::EVENT_VERSION,
                run: run.clone(),
                kind,
                at: res.at,
            });
        }
        Some(attempt)
    }
}

impl Default for InMemoryDb {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic attempt ordering, the postgres adapter's
/// (`attempts_latest_first!`): by [`attempt_number`], numerically (`a2`
/// before `a10`), an id with no number before all others, ties by the id's
/// bytes. Every read path that returns attempts sorts by this key so
/// `.last()` (the frontier / latest attempt) is stable and IDENTICAL to the
/// postgres adapter. Never `started_at` (git-bug 90d767d): it ties, and it
/// can run backwards across a leader failover.
fn attempt_order_key(a: &Attempt) -> (Option<u64>, String) {
    (attempt_number(a), a.id.0.clone())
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
    use scarab_engine::stores::*;
    use scarab_engine::{RunId, StepId, Timestamp};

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
