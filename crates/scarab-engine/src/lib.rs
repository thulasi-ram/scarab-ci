//! # scarab-engine — the durable execution core
//!
//! This crate is a **pure domain crate**: it has ZERO infrastructure
//! dependencies. Its dependencies are `serde`, `serde_json`, `thiserror`
//! and `async-trait`, the pure `scarab-pipeline`, and the I/O-free
//! libraries ADR-0031 admits: `sha2`, `base64` and `tracing` (a no-op
//! facade until the server installs a subscriber). Cargo.toml argues each.
//! There is no database driver, no HTTP client, no Kubernetes client and
//! no async runtime linked in here.
//!
//! That purity is deliberate and is the whole point of the architecture:
//!
//!  * The scheduler / reconciler logic that will live here is expressed
//!    purely in terms of the [`Db`], [`Clock`] and [`Executor`] ports.
//!  * Because those ports are `dyn`-safe (via `async-trait`) and the crate
//!    links no real clock, database or executor, the engine can be driven
//!    entirely by fakes. This is where **deterministic simulation testing
//!    (DST)** will live: virtual time from a fake clock, an in-memory db,
//!    and an executor whose handles can be told to fail or die on demand.
//!
//! Everything below is a compiling skeleton — method bodies are stubs.

pub mod delivery;
mod event;
mod executor;
mod gate_stop;
mod inputs;
mod intervention;
pub mod lease;
pub mod logstore;
pub mod ports;
pub mod render;
mod run;
pub mod scheduler;
pub mod schedules;
pub mod withheld;

/// The [`Db`] port and the sub-traits it is made of, to import together:
/// `use scarab_engine::stores::*;` brings every store method into scope on
/// a concrete store type.
pub mod stores {
    pub use crate::delivery::RunCreationStore;
    pub use crate::lease::LeaseStore;
    pub use crate::logstore::LogStore;
    pub use crate::ports::{
        AdmissionStore, CacheStore, Db, EvidenceStore, GateStore, JournalStore, RetentionStore,
        RunFactStore, RunFileStore, RunStore, SecretInputStore, StepStore, UploadStore,
    };
}

pub use delivery::{
    DeliveryOutcome, DeliveryOutcomeKind, DeliveryPipeline, DeliveryRefusal, DeliveryRunClaim,
    HeadQuery, HeadScope, KeyedRunWrite, OutcomeWrite, RunCreationState, RunStartKey,
    StartKeyHolder, REASON_COMPILE, REASON_NOT_HEAD, UNFINISHED_CREATION_BOUND_MS,
};
pub use event::{
    gate_rejection, guarded_off_steps, open_infra_condition, skip_when_reach, skipped_by_condition,
    skipped_by_condition_cascade, DelegationTrail, EventKind, EventPayload, GateAskedAgain,
    GateCondition, GateConditionNotApproved, SkipWhenAskedAnyway, SkipWhenNotSkipped,
    SkipWhenReach, StepGuardedOff, StepSkippedByCondition, WorkspaceCollision, GATE_ASKED_AGAIN,
    GATE_CONDITION_NOT_APPROVED, SKIP_WHEN_ASKED_ANYWAY, SKIP_WHEN_NOT_SKIPPED, STEP_GUARDED_OFF,
    STEP_SKIPPED_BY_CONDITION,
};
pub use gate_stop::{
    failed_gate_verdicts, gate_stop, gate_stop_of, FailedGateVerdict, GateStop, GateStopOutcome,
};
pub use inputs::{
    cache_key, input_signature, invalidation_set, workspace_input_steps, workspace_inputs,
    FileInputRoot, PassThrough,
};
pub use intervention::{
    InterventionWrite, ProjectCommit, RunGuard, RunIntervention, StatusClaim, StepChange,
    REFUSAL_STATUS,
};
pub use lease::{LeaderTerm, Lease, LEADER_TX_BOUND_MS};
pub use logstore::{
    ledger_revoke_backoff_ms, marker_text, LogAppendError, LogBody, LogChunkMeta, LogLease,
    LogLedgerRows, LogRowKind, LogStreamId, LogStreamRow, LogStreamState, LogUnitRow, LogWriter,
    MountedIdentity, MountedRepo, MountedValue, MountedValueKind, NewLogRow, NotStoredReason,
    PendingFinalRead, PendingReadCursor, PendingReads, PurgeCandidate, SealedGeneration,
    LEDGER_REVOKE_BACKOFF_MAX_MS, LEDGER_REVOKE_BACKOFF_MS, LEDGER_SETTLED_KEEP_MS,
    MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS, PENDING_EPOCH_SKEW_MS, PENDING_RECENT_WINDOW_MS,
};
pub use ports::{
    AdmittedCloudIdentity, AdmittedCredential, Clock, ConcurrencyPolicy, ConditionCheck, Db,
    Executor, IdentityRefresh, LogChunks, LogFrom, LogSourceRef, LogSourceState, ReplacedWhile,
    RunSettlement, SnapshotRetention, StepLaunch, WorkspaceSnapshots, MIN_DOCUMENT_STRING_BYTES,
    SCHEDULER_LEASE,
};
pub use run::{
    allowed_failures, check_lane_messages, check_lanes, CheckLane, CheckLaneChanged, LaneVerdict,
    CHECK_LANE_CHANGED,
};
pub use scheduler::depot_wait::{
    DepotRetry, DepotWait, StepRetryDeferred, DEFAULT_DEPOT_OUTAGE_WAIT_MS, STEP_RETRY_DEFERRED,
};
pub use scheduler::{
    approvable_gate_wait, ask_anyway, cancel_run_request, current_gate_wait, ending_outbox_message,
    environment_approval_met, fail_run_creation, gate_approvers, gate_condition_decided,
    gate_released_at, guarded_off_need, is_waiting_gate, note_plugin_gate, pin_run_snapshots,
    plan_rerun, rearm, record_gate_approval, record_gate_approval_again, reject_gate, release_gate,
    releases_plugin_gate, rerun_step, rerun_step_widened, resolve_plugin_gate, retry_step,
    retry_step_widened, run_status_post_key, unpin_run_snapshots, wait_began_at, waiting_gates,
    AttemptTeardown, AttemptWakes, ClaimedLaunch, ConditionDecided, CurrentGateWait,
    EnvironmentApproval, ExpiredInput, GateRejection, GateWaitState, LaunchSlots, LeaderPulse,
    PlanReason, PlannedStep, PluginGateError, PluginGateVerdict, RearmKind, RearmRequest, Rearmed,
    RerunError, RerunPlan, Scheduler, SchedulerError, Supervision, TeardownAttempt, TickHealth,
    CANCEL_ATTEMPT, CANCEL_RUN, CANCEL_SERVICES, GATE_NO_LONGER_NEEDED, LAUNCH_STEP,
    MAX_DELIVERY_ATTEMPTS, PROVISIONING_DEADLINE_SECS, REFUSED_LAUNCH_TRIES, RUN_FINISHED,
    RUN_STATUS_CHANGED, SERVICE_HOLD_LIMIT_MS, STEP_TEARDOWNS, SUPERSEDE_TEARDOWN,
    UNRECORDED_HANDLE_WAIT_MS,
};
pub use schedules::{ScheduleEntry, ScheduleFire, ScheduleStore};
pub use withheld::{
    LibraryIdentity, LibraryStep, SkippedResults, StepCredentials, StepCredentialsLog,
    StepWithheld, Withheld, WithheldCause, WithheldKind, WithheldLog, STEP_CREDENTIALS,
};

use serde::{Deserialize, Serialize};

/// Schema version stamped onto every [`EventKind`] this build emits.
///
/// Per ADR-0022 the event log is version-tolerant: older events keep their
/// lower stamp and are upcast on read; new payloads bump this constant.
pub const EVENT_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Identifiers
// ---------------------------------------------------------------------------

/// Identity of a single durable run (one execution of a pipeline).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunId(pub String);

/// Identity of a logical step within a run's DAG.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StepId(pub String);

/// Identity of one attempt at executing a step (retries mint new attempts).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AttemptId(pub String);

impl AttemptId {
    /// The Attempt's number within its Step, from 1: the scheduler mints
    /// ids as `a<n>`. `None` for an id of another shape.
    pub fn number(&self) -> Option<u32> {
        self.0.strip_prefix('a')?.parse().ok()
    }
}

/// A logical timestamp in unix milliseconds. Kept as a plain integer so the
/// domain crate need not depend on `chrono`/`time` (infra-adjacent) — the
/// [`Clock`] port is the only source of "now".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Timestamp(pub i64);

// ---------------------------------------------------------------------------
// State machine enums
// ---------------------------------------------------------------------------

/// Lifecycle status of a whole run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatus {
    Pending,
    Running,
    Suspended,
    Succeeded,
    Failed,
    Cancelled,
    DeadLettered,
}

/// A Run creation that was refused (ADR-0076): what was triggered, where,
/// and why no Run exists. Recorded so the Runs list can show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedRun {
    /// Assigned by the store; ignored when recording.
    pub id: i64,
    pub org: String,
    pub project: String,
    /// The pipeline file, `.scarab/<name>.yaml`.
    pub pipeline: String,
    pub trigger_kind: String,
    pub actor: Option<String>,
    pub git_ref: Option<String>,
    pub sha: Option<String>,
    /// The trigger's headline (a push's commit subject).
    pub title: Option<String>,
    /// `compile`, `yanked`, `policy`, `environment`, `event_field`,
    /// `forge_token`, `schedule` or `upstream` (a loop or too long a chain
    /// of follow-ups).
    pub reason_kind: String,
    pub message: String,
    /// For `compile`: each error with its fields. `[]` otherwise.
    pub errors: serde_json::Value,
    pub created_at: Timestamp,
}

/// A one-line summary of a run for a list view (`GET /v1/runs`): identity,
/// current status, and creation time. Deliberately lean — the full run + its
/// steps come from `run_status` / `steps_of_run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub run: RunId,
    pub status: RunStatus,
    pub created_at: Timestamp,
    /// Last status-transition time (epoch millis). For a terminal run this is
    /// its finish; `updated_at - created_at` is the run's duration.
    #[serde(default)]
    pub updated_at: Timestamp,
    /// The owning tenant `(org, project)` (ADR-0049), if the run was stamped
    /// at creation — the tenancy filter for the list view.
    #[serde(default)]
    pub tenant: Option<(String, String)>,
    /// The **run number** (ADR-0057 amendment) — a per-repo sequential `#N`, the
    /// human handle for the run. `None` for untenanted inline runs and runs
    /// created before run-number allocation. Distinct from the opaque internal
    /// [`RunId`]; display/reference only, never a key.
    #[serde(default)]
    pub run_number: Option<i64>,
    /// The run's **origin** — the trigger facts it was born from, stamped at
    /// creation from the normalized `Event`. Discrete and independently
    /// nullable (never a bundle): the facts are naturally sparse across trigger
    /// kinds, and runs created before origin-stamping carry all `None`.
    /// The trigger kind (`push`/`pull_request`/`tag`/…), always set for a
    /// trigger-created run.
    #[serde(default)]
    pub trigger_kind: Option<String>,
    /// The **Actor** login — who caused the trigger (`None` for cron/upstream
    /// or a pre-origin run).
    #[serde(default)]
    pub actor: Option<String>,
    /// The symbolic branch/tag ref the run ran on (`refs/heads/main`, a tag).
    #[serde(default)]
    pub git_ref: Option<String>,
    /// The resolved commit the run pinned to.
    #[serde(default)]
    pub sha: Option<String>,
    /// The pull-request number, for `pull_request` runs.
    #[serde(default)]
    pub pr_number: Option<i64>,
    /// The PR **base** branch (`origin_pr_base`, ADR-0057) — the branch a
    /// `pull_request` run targets, rendered `base ← head`. A discrete origin
    /// fact, `None` for non-PR runs and pre-stamping runs.
    #[serde(default)]
    pub pr_base: Option<String>,
    /// The PR **head** branch (`origin_pr_head`): the branch a `pull_request`
    /// run comes from, as the forge sent it (a fork PR's is the fork's
    /// branch). `None` for non-PR runs and runs created before it was stamped.
    #[serde(default)]
    pub pr_head: Option<String>,
    /// The bare name of the pipeline this run executed (the `.scarab/<name>`
    /// selection), stamped at creation for trigger/dispatch runs. `None` for
    /// inline runs (no named pipeline) and pre-stamping runs.
    #[serde(default)]
    pub pipeline: Option<String>,
    /// The run **Headline** — the one human line saying what this run
    /// is about, disambiguated by `trigger_kind` (a push's commit subject; later
    /// a PR title / dispatch reason). Display/audit only. `None` when the trigger
    /// carried no headline and on pre-stamping runs.
    #[serde(default)]
    pub trigger_title: Option<String>,
    /// The Environment this run deploys into — set only for a deploy run (its
    /// pipeline declared `environment:`, ADR-0037), from the run's deploy
    /// context. `None` for ordinary CI runs.
    #[serde(default)]
    pub environment: Option<String>,
    /// Whether this is a **deploy Run**: its pipeline, or one of
    /// its Steps, is marked `deploy: true`. Decided once at creation from the
    /// IR. Independent of `environment`.
    #[serde(default)]
    pub deploy: bool,
    /// For a `Cancelled` run, the newer Run whose start cancelled it
    /// (newest-wins on the same repo, ref and pipeline, or a
    /// `cancel-in-progress` concurrency group). `None` for any other run and
    /// for a run a person cancelled. Not the Run a webhook redelivery created
    /// in place of this one (ADR-0083 §4).
    #[serde(default)]
    pub replaced_by: Option<RunId>,
    /// With [`replaced_by`](Self::replaced_by) from a `replace-waiting`
    /// group, where the Run was stopped (ADR-0092 §5). `None` otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_while: Option<ReplacedWhile>,
    /// For a `Failed` or `DeadLettered` run, the Failed step that failed
    /// first, and how many steps failed. `None` for any other status, and for
    /// a dead-lettered run that failed no step.
    #[serde(default)]
    pub failed_step: Option<StepId>,
    #[serde(default)]
    pub failed_steps: u32,
    /// How many of the run's steps are allowed failures (ADR-0088), in any
    /// status: a running run can already have one.
    #[serde(default)]
    pub allowed_failures: u32,
    /// For a `Suspended` run that an Environment governs, its `manual` gates
    /// that are Environment approval gates (ADR-0078 §1), from the stored IR.
    /// Empty for any other run.
    #[serde(default)]
    pub environment_approval_gates: Vec<StepId>,
    /// For a `Failed` run, the gate verdict that stopped it, when a gate's
    /// rejection or expiry failed it ([`gate_stop`]). `None` for any other
    /// status.
    #[serde(default)]
    pub gate_stop: Option<GateStop>,
}

/// One of a pipeline's recent Runs ([`PipelineRecentRuns`]): what a bar for it
/// shows, and no more, so a page of every pipeline reads `runs` only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineRecentRun {
    pub run: RunId,
    pub run_number: Option<i64>,
    pub status: RunStatus,
    pub created_at: Timestamp,
    /// As [`RunSummary::updated_at`].
    pub updated_at: Timestamp,
}

/// The newest Runs of one pipeline of a Project, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineRecentRuns {
    /// The name its Runs are stamped with ([`RunSummary::pipeline`]).
    pub pipeline: String,
    pub runs: Vec<PipelineRecentRun>,
}

/// A Run a person started by hand ([`RunSummary::actor`] of a `manual` Run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandStartedRun {
    pub run: RunId,
    pub pipeline: Option<String>,
    pub git_ref: Option<String>,
    pub created_at: Timestamp,
}

/// Filters for a Project's runs list (`GET /v1/repos/{org}/{repo}/runs`),
/// applied in the query before the page `limit`. Each `None` is "any".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunListFilter {
    /// Only runs governed by this Environment (ADR-0074 §2).
    pub environment: Option<String>,
    /// Only deploy Runs (`Some(true)`) or only the rest (`Some(false)`).
    pub deploy: Option<bool>,
}

/// Lifecycle status of a single step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepStatus {
    Pending,
    Ready,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Cancelled,
}

/// Classifies a recorded attempt failure so the engine can decide retry vs.
/// dead-letter (ADR-0020/0047). Mirrors the executor port's
/// [`ports::FailureClass`] — the adapter classifies, the engine consumes.
///
/// - `Infra { never_started: true }` — the platform failed the step before its
///   main process ever ran (image pull, unschedulable, evicted-while-Pending):
///   no side effect is possible, so bounded auto-retry is always safe.
/// - `Infra { never_started: false }` — the platform killed a started process
///   (OOM, eviction, node loss): a side effect may exist; retry only on the
///   author's `retry:` assertion (ADR-0047, wired by the retry-loop slice).
/// - `Step` — the user's command exited non-zero; never auto-retried.
/// - `Timeout` — the step exceeded its deadline; post-start by definition.
/// - `Config` — the platform rejected the step's spec before it ran (bad
///   securityContext, invalid image name, missing mounted key): permanent and
///   author-fixable, so it fails fast as a developer verdict and is never
///   retried (retrying the identical spec cannot succeed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureKind {
    Infra {
        never_started: bool,
    },
    /// Also decodes the retired `DeploymentRequestIncomplete` (ADR-0074
    /// removed it with the Deployment record): no Step fails that way any
    /// more, but an event already in the log must still replay. It reads back
    /// as `Step` — like it, a verdict on a Step that ran, never auto-retried —
    /// and the attempt's `failure_detail` keeps the original reason.
    #[serde(alias = "DeploymentRequestIncomplete")]
    Step,
    Timeout,
    /// The backend lost the execution (vanished Pod, node stopped reporting).
    /// Conservatively post-start — it cannot be proven the process never ran —
    /// so retry is assertion-gated and **counts against the attempt budget**.
    Lost,
    /// Permanent, author-fixable configuration/admission rejection — see
    /// [`FailureClass::Config`](crate::ports::FailureClass::Config). Never
    /// auto-retried; settles the run as `Failed` (developer signal), not
    /// `DeadLettered`.
    Config,
    /// The step's input Workspace Snapshot is gone from every tier — see
    /// [`FailureClass::MissingInputs`](crate::ports::FailureClass::MissingInputs)
    /// (ticket e140121). One attempt (retrying the identical spec cannot
    /// re-create evicted content), run `Failed` not `DeadLettered`, and the
    /// cause points at the recovery that exists: Rerun/Retry, whose planner
    /// widens to the producing steps (ADR-0061 s5).
    ///
    /// **Forward-only**: this variant rides attempt rows and `AttemptFinished`
    /// events; a binary from before it cannot replay an event log that
    /// carries it. Deliberate — no unknown-variant fallback (a fallback would
    /// silently reclassify, which is worse than a loud refusal).
    MissingInputs,
    /// A **gate** resolved *failed* (criterion 3 of slice b; ADR-0047 expiry,
    /// ADR-0070 §9): nobody released it within `gate.expires_after`, a person
    /// rejected it, or an external release said `passed: false`. The
    /// reason is on the attempt's `failure_detail` and the `GateResolved`
    /// event. A verdict, not an infra fault: the gate step goes `Failed`, its
    /// dependents are Skipped, and the run settles `Failed` — never
    /// `DeadLettered`, never auto-retried (a human Retry opens a new wait).
    ///
    /// **Forward-only**, like `MissingInputs`: a binary from before this
    /// variant cannot read an attempt row or event that carries it.
    Gate,
}

// ---------------------------------------------------------------------------
// Aggregates
// ---------------------------------------------------------------------------

/// A durable run aggregate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: RunId,
    pub status: RunStatus,
    pub created_at: Timestamp,
}

/// The per-run projection of a single step.
///
/// Carries its `needs` (the step's DAG in-edges) so the DAG snapshot the
/// scheduler folds is self-contained: dependency-aware admission reads `needs`
/// directly rather than issuing a second query (ADR-0006, 0011).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRun {
    pub run: RunId,
    pub step: StepId,
    pub status: StepStatus,
    pub attempts: Vec<Attempt>,
    /// Upstream steps this step depends on. A step is admissible only once all
    /// of these have `Succeeded`.
    #[serde(default)]
    pub needs: Vec<StepId>,
    /// If set (`manual`/`timer`/`external`), this is a **gate** step: it launches
    /// no Pod. When its needs are satisfied it *waits* — status stays
    /// `Pending`, with an open (outcome `Running`) gate Attempt whose
    /// `started_at` is the wait's clock start — holding only its dependents
    /// until it resolves; the run suspends only when nothing else is runnable
    /// (ADR-0008, slice b). `None` for ordinary executed steps.
    #[serde(default)]
    pub gate_kind: Option<String>,
    /// The **Check lane** the step counts toward ([`StepSpec::check_lane`]).
    /// `None` = the default lane, whose verdict is the Run's status. A
    /// failure in any other lane does not fail the Run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_lane: Option<String>,
    /// The step's **key**: a random, URL-safe id ([`STEP_KEY_LEN`] characters
    /// of [`STEP_KEY_ALPHABET`]) unique within its run, minted by the store
    /// when the step row is created and never changed after. API paths name a
    /// step by its key, because an authored step id can hold `/`, `[`, `,`
    /// and `=` that a proxy may rewrite. `None` when the reader did not load it
    /// (a step rebuilt from an outbox message, a payload written before keys).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// The characters of a step key: RFC 4648 base32, lowercase.
pub const STEP_KEY_ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// The length of a step key: 12 characters, 60 random bits.
pub const STEP_KEY_LEN: usize = 12;

/// The step key for 12 random bytes: each byte's low 5 bits pick one
/// character of [`STEP_KEY_ALPHABET`]. The caller draws the bytes from a
/// CSPRNG (the engine does no I/O); 256 is a multiple of 32, so a uniform
/// byte gives a uniform character.
pub fn step_key_from_bytes(bytes: [u8; STEP_KEY_LEN]) -> String {
    bytes
        .iter()
        .map(|b| STEP_KEY_ALPHABET[usize::from(b & 31)] as char)
        .collect()
}

/// Whether `s` has the shape of a step key. A route resolves a path segment
/// of this shape against the run's keys before it tries it as an authored id.
pub fn is_step_key_shape(s: &str) -> bool {
    s.len() == STEP_KEY_LEN && s.bytes().all(|b| STEP_KEY_ALPHABET.contains(&b))
}

/// One attempt at executing a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub id: AttemptId,
    pub started_at: Timestamp,
    pub failure: Option<FailureKind>,
    /// The executor's human-readable cause for a `Failed` attempt (ticket
    /// 4cf03d7) — e.g. "cold tier refused: connection refused" from a
    /// lost-evidence drain — alongside the machine-consumed `failure` class.
    /// `#[serde(default)]` keeps rows/blobs written before the column existed
    /// decodable; `None` means the class alone is the whole story.
    #[serde(default)]
    pub failure_detail: Option<String>,
    /// The recorded terminal (or in-flight) outcome of this attempt (ADR-0056
    /// amendment). `Running` until an outcome is written; `Superseded` and
    /// `Cancelled` are the non-failure terminations that must never render as a
    /// green `failed:false` attempt. `#[serde(default)]` keeps rows/blobs written
    /// before the column existed decodable — the storage read derives
    /// `Failed`/`Running` from the legacy `failure` column for such rows.
    #[serde(default)]
    pub outcome: AttemptOutcome,
    /// The exit code of the step's process, when it exited non-zero and the
    /// backend reported it. `None` for every other ending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The attempt failed with an exit code its step's author allowed. Set
    /// in the same commit as the step's move to `Failed`; see
    /// [`StepRun::is_allowed_code`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allowed_failure: bool,
}

/// The recorded outcome of a single [`Attempt`] (ADR-0056 amendment). Distinct
/// from [`FailureKind`], which only classifies *why* a `Failed` attempt failed:
/// this also names the non-failure terminations. In particular `Superseded` — a
/// rerun/retry re-armed the step while this attempt was still `Running`, so its
/// input is being replaced and it can never honestly finish (its Pod is torn
/// down) — was previously invisible and served as `failed:false`, rendering the
/// abandoned attempt green. `Running` is the in-flight state before any terminal
/// outcome is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    /// In flight — no terminal outcome recorded yet.
    #[default]
    Running,
    /// The attempt finished and its step succeeded.
    Succeeded,
    /// The attempt finished in a classified failure (see the attempt's `failure`).
    Failed,
    /// A rerun/retry re-armed this attempt's still-`Running` step: its input is
    /// being replaced so it can never honestly finish; its Pod is torn down. A
    /// wasted-compute stop, not a failure.
    Superseded,
    /// The attempt's run/step was cancelled (ADR-0054). Not a failure.
    Cancelled,
}

impl AttemptOutcome {
    /// The wire/column token (snake_case), mirroring the serde representation.
    pub fn as_str(&self) -> &'static str {
        match self {
            AttemptOutcome::Running => "running",
            AttemptOutcome::Succeeded => "succeeded",
            AttemptOutcome::Failed => "failed",
            AttemptOutcome::Superseded => "superseded",
            AttemptOutcome::Cancelled => "cancelled",
        }
    }

    /// Parse a stored column/wire token; `None` for an unknown value.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => AttemptOutcome::Running,
            "succeeded" => AttemptOutcome::Succeeded,
            "failed" => AttemptOutcome::Failed,
            "superseded" => AttemptOutcome::Superseded,
            "cancelled" => AttemptOutcome::Cancelled,
            _ => return None,
        })
    }
}

/// What a won step transition stamps on one of the step's Attempts, in the
/// SAME commit as the CAS and its events ([`StepStore::commit_step_transition`],
/// git-bug 586187a). Both keep the terminal-by-intent guard of the
/// standalone writes: a `Superseded`/`Cancelled` outcome is never
/// overwritten.
///
/// [`StepStore::commit_step_transition`]: crate::stores::StepStore::commit_step_transition
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptStamp {
    /// As [`StepStore::set_attempt_outcome`].
    ///
    /// [`StepStore::set_attempt_outcome`]: crate::stores::StepStore::set_attempt_outcome
    Outcome(AttemptOutcome),
    /// As [`StepStore::set_attempt_failure`]: the classification, its cause, and
    /// the `Failed` outcome together.
    ///
    /// [`StepStore::set_attempt_failure`]: crate::stores::StepStore::set_attempt_failure
    Failure {
        kind: FailureKind,
        detail: Option<String>,
        /// The process's exit code, when known. `None` keeps the one already
        /// recorded.
        exit_code: Option<i32>,
        /// The attempt is an allowed failure. Only ever sets the mark: a
        /// stamp with `false` leaves a mark already written.
        allowed: bool,
    },
}

/// What a step transition's CAS requires of the step's **latest** Attempt,
/// besides its status ([`StepStore::commit_step_transition`]).
///
/// A status-only CAS is ABA-blind (red team R2-E3): a step read `Running` on
/// `a1` can be cancelled, rerun and claimed `Running` on `a2` before the
/// reader's commit, which then still matches `Running` — and stamps, and
/// tears down, the stale `a1` while `a2` runs on unowned. A transition that
/// acts on the step's in-flight attempt names the one it read, so a frontier
/// that moved is a [`DbError::Conflict`] and the caller re-reads.
///
/// [`StepStore::commit_step_transition`]: crate::stores::StepStore::commit_step_transition
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptFrontier<'a> {
    /// No requirement: the CAS is on the status alone.
    Any,
    /// The step's latest Attempt (by mint order) is exactly this one —
    /// `None`: the step has no Attempt at all.
    Is(Option<&'a AttemptId>),
}

/// How one gate wait ends — the verdict a [`GateStore::resolve_gate_wait`] writes in
/// ONE transaction: the open Attempt closed, the gate step's `Pending →
/// Succeeded|Failed` CAS, and the events of [`gate_resolution_events`].
///
/// [`GateStore::resolve_gate_wait`]: crate::stores::GateStore::resolve_gate_wait
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateResolution {
    /// `true` → the gate step goes `Succeeded`; `false` → `Failed` with
    /// [`FailureKind::Gate`].
    pub passed: bool,
    /// The human line journalled on `GateResolved`.
    pub reason: String,
    /// A `gate.expires_after` deadline — also journal the legacy `GateExpired`.
    pub expired: bool,
    /// Who decided (a rejecting principal, `external:{step}`); `None` for a
    /// release, a timer or an expiry.
    pub by: Option<String>,
    /// How the decision arrived when a token made it ([`DelegationTrail`]).
    pub via: Option<DelegationTrail>,
    /// The wait this verdict is for. `Some(a)` (the scheduler): resolve only
    /// while `a` is still the open wait — a superseded or cancelled wait takes
    /// no verdict. `None` (an API release or reject): close whichever wait is
    /// open, or, when none is, mint one already closed.
    pub fence: Option<AttemptId>,
    /// `started_at` for an Attempt minted already closed (`fence: None` and no
    /// open wait — a pre-upgrade suspended run). Clamped to no later than `at`.
    pub legacy_started_at: Timestamp,
    /// When the verdict lands — the `at` of every event it journals.
    pub at: Timestamp,
    /// On a pass, the gate's outputs (ADR-0076 §7: a plugin gate's release),
    /// already checked against what the gate declares. Stored as the closed
    /// Attempt's results and the step's, in the same transaction, so a
    /// dependent reads them as `${{ outputs.<gate>.<name> }}`. `None` for
    /// every other resolution.
    pub outputs: Option<std::collections::BTreeMap<String, serde_json::Value>>,
    /// On a pass by the gate's `approve_when` (ADR-0091 §2): the condition
    /// and the values it read, journalled on `GateResolved`. `None` for every
    /// other resolution.
    pub condition: Option<GateCondition>,
}

/// How a `manual` gate's reach was decided by its `approve_when` (ADR-0091
/// §2), written by [`GateStore::decide_gate_reach`] before anything shows
/// its wait.
///
/// [`GateStore::decide_gate_reach`]: crate::stores::GateStore::decide_gate_reach
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateReach {
    /// Approved by condition: the gate passes per the resolution (`fence`
    /// `None`), its Attempt minted already closed. No wait ever opens.
    Approved(GateResolution),
    /// Not approved: the wait opens as usual, with this
    /// [`GateConditionNotApproved`] record journalled after its
    /// `AttemptStarted`.
    Waits(EventPayload),
}

/// One open wait of a plugin gate (ADR-0076 §7), as the pending-gates query
/// lists it: the gate, its wait's Attempt (the fence a release names), when
/// the wait began, and the inputs rendered when the gate was reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingGateWait {
    pub run: RunId,
    /// The Run's project (its repository slug in the org), which a link to
    /// the Run names; `None` for a Run stored without one.
    #[serde(default)]
    pub project: Option<String>,
    pub step: StepId,
    pub attempt: AttemptId,
    pub started_at: Timestamp,
    pub inputs: serde_json::Value,
    /// The gate's stored choice of connection per slot (ADR 0097 §3); `None`
    /// for a gate created before choices were stored.
    #[serde(default)]
    pub connections: Option<std::collections::BTreeMap<String, String>>,
}

impl PendingGateWait {
    /// Where the next page of the query starts: after this wait.
    pub fn key(&self) -> PendingGateKey {
        PendingGateKey {
            run: self.run.0.clone(),
            step: self.step.0.clone(),
            attempt: self.attempt.0.clone(),
        }
    }
}

/// The order of the pending-gates query, and its cursor: waits are listed by
/// (run id, step id, attempt id).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PendingGateKey {
    pub run: String,
    pub step: String,
    pub attempt: String,
}

/// The Run a gate belongs to, as the gate lists name it: its tenant and what
/// a person reads to tell the Run apart. Only tenanted Runs are listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateRunLabel {
    pub org: String,
    pub project: String,
    pub run_number: Option<i64>,
    pub pipeline: Option<String>,
    /// The Run's Headline (`trigger_title`).
    pub title: Option<String>,
    /// Who caused the Run's trigger (`origin_actor`): a fork pull request's
    /// author for a Run of fork code.
    pub actor: Option<String>,
    /// The Environment a deploy Run deploys into.
    pub environment: Option<String>,
}

/// An open wait of a gate: the gate `Pending` and its last Attempt
/// `Running`. Whether every need has succeeded is the caller's check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateWait {
    pub run: RunId,
    pub step: StepId,
    /// The step's key ([`StepRun::key`]).
    pub key: String,
    /// `manual`, `timer`, `external` or `plugin`.
    pub gate_kind: String,
    /// The Principal that releases a `plugin` gate (`plugin:<installation>`).
    pub releaser: Option<String>,
    pub attempt: AttemptId,
    pub started_at: Timestamp,
    pub label: GateRunLabel,
}

impl GateWait {
    /// Where the next batch of [`Db::open_gate_waits`] starts: after this
    /// wait.
    ///
    /// [`Db::open_gate_waits`]: crate::ports::Db::open_gate_waits
    pub fn cursor(&self) -> GateWaitCursor {
        GateWaitCursor {
            started_at: self.started_at,
            run: self.run.0.clone(),
            step: self.step.0.clone(),
            attempt: self.attempt.0.clone(),
        }
    }
}

/// The order of the open-gate-waits query, and its cursor: newest wait
/// first (`started_at` descending), then by run id, step id and attempt id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateWaitCursor {
    pub started_at: Timestamp,
    pub run: String,
    pub step: String,
    pub attempt: String,
}

impl GateWaitCursor {
    /// The query's order: `self` before `other` when it sorts first.
    pub fn order(&self) -> (std::cmp::Reverse<i64>, &str, &str, &str) {
        (
            std::cmp::Reverse(self.started_at.0),
            &self.run,
            &self.step,
            &self.attempt,
        )
    }
}

/// The tenants whose Runs a cross-org list reads: every one, or whole orgs
/// and single repositories (Projects). A caller's is the orgs and
/// repositories they may act in; a store filters by it in its query, so a
/// Run outside it never counts toward the query's limit.
///
/// A repository is kept by its name with ASCII case folded, and a Run's
/// project is folded the same way to compare, as a role on a Project
/// covers every spelling of its name (`Scope::is`); the org is compared as
/// written, as roles compare it (pre-release review 0.14.0 A2, B-5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantScope {
    every: bool,
    orgs: std::collections::BTreeSet<String>,
    projects: std::collections::BTreeSet<(String, String)>,
}

impl TenantScope {
    /// Every tenant.
    pub fn every() -> Self {
        Self {
            every: true,
            orgs: std::collections::BTreeSet::new(),
            projects: std::collections::BTreeSet::new(),
        }
    }

    /// No tenant.
    pub fn none() -> Self {
        Self {
            every: false,
            orgs: std::collections::BTreeSet::new(),
            projects: std::collections::BTreeSet::new(),
        }
    }

    /// The whole of `org`.
    pub fn org(org: &str) -> Self {
        let mut s = Self::none();
        s.add_org(org);
        s
    }

    /// The repository `org/project`.
    pub fn project(org: &str, project: &str) -> Self {
        let mut s = Self::none();
        s.add_project(org, project);
        s
    }

    /// Take in the whole of `org`.
    pub fn add_org(&mut self, org: &str) {
        self.projects.retain(|(o, _)| o != org);
        self.orgs.insert(org.to_string());
    }

    /// Take in the repository `org/project`, under any spelling of its name.
    pub fn add_project(&mut self, org: &str, project: &str) {
        if !self.every && !self.orgs.contains(org) {
            self.projects
                .insert((org.to_string(), project.to_ascii_lowercase()));
        }
    }

    /// Does it hold the Runs of `org/project`? The project's name is
    /// compared with ASCII case folded.
    pub fn holds(&self, org: &str, project: &str) -> bool {
        self.every
            || self.orgs.contains(org)
            || self
                .projects
                .contains(&(org.to_string(), project.to_ascii_lowercase()))
    }

    /// Does it hold every tenant, the untenanted Runs (inline dev
    /// submissions) among them?
    pub fn holds_every(&self) -> bool {
        self.every
    }

    /// Does it hold no tenant at all?
    pub fn is_empty(&self) -> bool {
        !self.every && self.orgs.is_empty() && self.projects.is_empty()
    }

    /// The tenants both hold.
    pub fn intersect(&self, other: &Self) -> Self {
        if self.every {
            return other.clone();
        }
        if other.every {
            return self.clone();
        }
        let mut out = Self::none();
        for org in self.orgs.intersection(&other.orgs) {
            out.add_org(org);
        }
        for (a, b) in [(self, other), (other, self)] {
            for (org, project) in &a.projects {
                if b.holds(org, project) {
                    out.add_project(org, project);
                }
            }
        }
        out
    }

    /// The query parameters a SQL store binds it as: whether it holds
    /// every tenant, its whole orgs, and its repositories as two arrays of
    /// the same length (orgs, names). The names are ASCII lowercase: a store
    /// compares them to a Run's project folded the same way.
    pub fn as_arrays(&self) -> (bool, Vec<String>, Vec<String>, Vec<String>) {
        let orgs = self.orgs.iter().cloned().collect();
        let (p_orgs, p_names) = self.projects.iter().cloned().unzip();
        (self.every, orgs, p_orgs, p_names)
    }
}

/// A gate's wait that ended failed: a `GateResolved` with `passed: false`.
/// `by` names who failed it: a person (the reject route, from a session or
/// from a token or plugin installation acting for that person, `via`), a
/// plugin answering its own gate (`plugin:<installation>`) or an external
/// gate's token (`external:<step>`); `None` when the scheduler failed it:
/// an expiry (`expired`), or a gate whose inputs did not render or whose
/// release was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateFailure {
    pub run: RunId,
    pub step: StepId,
    /// The step's key, `None` when the step row is gone.
    pub key: Option<String>,
    /// The gate's kind as the step row stores it.
    pub gate_kind: Option<String>,
    pub attempt: AttemptId,
    /// When the verdict was journalled.
    pub at: Timestamp,
    pub reason: Option<String>,
    pub by: Option<String>,
    pub via: Option<DelegationTrail>,
    /// The wait outlived its `gate.expires_after`: a `GateExpired` for the
    /// step was journalled with the verdict.
    pub expired: bool,
    pub label: GateRunLabel,
}

/// Whether a failed gate verdict's `by` names a person rather than a
/// system: not a plugin's own answer (`plugin:<installation>`) and not an
/// external gate's token (`external:<step>`).
pub fn rejected_by_a_person(by: &str) -> bool {
    !by.starts_with("plugin:") && !by.starts_with("external:")
}

impl GateResolution {
    /// The `failure_detail` (and `AttemptFinished.cause`) a failed verdict
    /// stamps on its Attempt: the reason, prefixed with who rejected it when a
    /// person or system did. `None` on a pass.
    pub fn attempt_detail(&self) -> Option<String> {
        if self.passed {
            return None;
        }
        Some(match &self.by {
            Some(by) => format!("rejected by {by}: {}", self.reason),
            None => self.reason.clone(),
        })
    }
}

/// The events one gate resolution journals, in order — the ONE definition
/// every [`Db`] implementation appends inside its `resolve_gate_wait`
/// transaction, so the Postgres and in-memory stores cannot drift:
///
/// `[AttemptStarted]` (only when the Attempt was `minted` closed),
/// `AttemptFinished`, then on a pass `GateReleased` + `StepTransitioned
/// Pending → Succeeded`, or on a fail `[GateExpired]` + `StepTransitioned
/// Pending → Failed`, and last `GateResolved`.
pub fn gate_resolution_events(
    step: &StepId,
    attempt: &AttemptId,
    minted: bool,
    res: &GateResolution,
) -> Vec<EventPayload> {
    let failure = (!res.passed).then_some(FailureKind::Gate);
    let mut out = Vec::with_capacity(6);
    if minted {
        out.push(EventPayload::AttemptStarted {
            step: step.clone(),
            attempt: attempt.clone(),
        });
    }
    out.push(EventPayload::AttemptFinished {
        step: step.clone(),
        attempt: attempt.clone(),
        failure,
        cause: res.attempt_detail(),
        exit_code: None,
        allowed_failure: false,
    });
    if res.passed {
        out.push(EventPayload::GateReleased { step: step.clone() });
    } else if res.expired {
        out.push(EventPayload::GateExpired { step: step.clone() });
    }
    out.push(EventPayload::StepTransitioned {
        step: step.clone(),
        from: StepStatus::Pending,
        to: if res.passed {
            StepStatus::Succeeded
        } else {
            StepStatus::Failed
        },
    });
    out.push(EventPayload::GateResolved {
        step: step.clone(),
        attempt: attempt.clone(),
        passed: res.passed,
        reason: Some(res.reason.clone()),
        deployment: None,
        by: res.by.clone(),
        via: res.via.clone(),
        condition: res.condition.clone(),
    });
    out
}

/// A **Run-scoped shared service** instance (ADR-0058): the durable projection
/// of one pipeline-level `services:` entry, born eagerly at Run start and torn
/// down when the Run/Take reaches terminal (namespace-per-run teardown, not a
/// refcount). Keyed `{run, take, name}` — a **fresh instance per Take**, so a
/// Rerun (a new Take) provisions a new instance that cannot see the prior Take's
/// writes. Not a `needs`-able DAG node; explicitly *unfenced* external state.
///
/// The `take` is materialized here as a stored generation integer. This is a
/// narrow, deliberate departure from ADR-0056 (which keeps Takes a *derived*
/// lens with "no take column anywhere"): a live k8s object cannot be re-derived
/// from event replay, and ADR-0058 explicitly keys the instance on `{run, take}`.
/// The engine's "current take" for a run is `max(take)` over its services.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunService {
    pub run: RunId,
    /// The Take generation this instance belongs to (1 for the first Take).
    pub take: i64,
    /// The declared service name: the host a consuming Step reaches it at.
    pub name: String,
    pub status: ServiceStatus,
    /// The executor handle once launched (`None` before launch / after a crash
    /// before the handle was recorded). Lets teardown/readiness address the unit.
    pub handle: Option<String>,
    pub created_at: Timestamp,
}

/// The lifecycle of a [`RunService`] (ADR-0058): `starting → ready → running`,
/// terminal `torn-down | failed`. `Ready` is the readiness-gate release signal;
/// `Failed` (e.g. a ready-timeout) fails opt-in steps fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServiceStatus {
    /// Provisioning; the readiness probe has not yet passed.
    Starting,
    /// The readiness probe passed — opt-in steps may proceed.
    Ready,
    /// Ready and observed live (a post-ready liveness marker).
    Running,
    /// Torn down at Run/Take terminal (namespace-per-run teardown).
    TornDown,
    /// Failed to become ready within budget (fail-closed for opt-in steps).
    Failed,
}

impl ServiceStatus {
    /// The wire token stored in the `status` column.
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceStatus::Starting => "starting",
            ServiceStatus::Ready => "ready",
            ServiceStatus::Running => "running",
            ServiceStatus::TornDown => "torn-down",
            ServiceStatus::Failed => "failed",
        }
    }

    /// Parse a stored wire token; `None` for an unknown value.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "starting" => ServiceStatus::Starting,
            "ready" => ServiceStatus::Ready,
            "running" => ServiceStatus::Running,
            "torn-down" => ServiceStatus::TornDown,
            "failed" => ServiceStatus::Failed,
            _ => return None,
        })
    }

    /// A terminal instance is never provisioned or gated on again.
    pub fn is_terminal(&self) -> bool {
        matches!(self, ServiceStatus::TornDown | ServiceStatus::Failed)
    }
}

/// The executable contract of a Step (ADR-0008): an OCI image + command, plus
/// environment. This is the minimal spec the [`Executor`] needs to launch one
/// Pod; the full IR (`scarab-pipeline`) compiles down to it. It is handed to the
/// executor at launch time rather than stored on the durable [`StepRun`], so the
/// durable instance stays lean and the "what to run" comes from the Run's IR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepSpec {
    pub image: String,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    /// The secrets the step declared (ADR-0014, 0037): each one a file under
    /// `/scarab/secrets/`, and an environment variable too when its entry has
    /// `env: true`. Resolved (with inheritance) by the launch path just before
    /// the Pod starts into [`resolved_secrets`](Self::resolved_secrets) —
    /// never persisted with a value. Empty for most steps.
    #[serde(default)]
    pub secrets: Vec<scarab_pipeline::SecretRef>,
    /// The Run's secret inputs the Step names (ADR 0108). The launch copy has
    /// each one in [`secrets`](Self::secrets) with its value in
    /// [`resolved_secrets`](Self::resolved_secrets), so a backend reads those
    /// two only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_inputs: Vec<scarab_pipeline::SecretInputRef>,
    /// The values of [`secrets`](Self::secrets), resolved at LAUNCH —
    /// **never serialized** (in-memory enrichment only). The executor writes each one as a
    /// file and never puts a value in a Pod spec or argv.
    #[serde(skip)]
    pub resolved_secrets: ResolvedSecrets,
    /// The cloud identities the Step asks for by name (ADR-0090), as its
    /// Pipeline lists them. Run creation checked that each resolves; each
    /// launch resolves and admits them again into
    /// [`admitted_identities`](Self::admitted_identities).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<String>,
    /// The target the Step names for each of [`identities`](Self::identities)
    /// that has targets, by the identity's name (ADR 0105).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub identity_targets: std::collections::BTreeMap<String, String>,
    /// The identities this launch admitted, each with the token signed for
    /// it, decided by the launch path just before the Pod starts (and again
    /// at each refresh) — **never serialized**, like
    /// [`resolved_secrets`](Self::resolved_secrets). An identity the launch
    /// withheld is not here; the Step's withheld list says why.
    #[serde(skip)]
    pub admitted_identities: Vec<AdmittedCloudIdentity>,
    /// What Run creation decided about the permissions this Step's library
    /// asks for (ADR 0099). Empty for a Step of no library, of one with no
    /// `permissions:` list, and for a spec stored before it existed.
    #[serde(default, skip_serializing_if = "LibraryStep::is_empty")]
    pub library: LibraryStep,
    /// The token a process in the Step container presents to the
    /// credential server, drawn at LAUNCH when an admitted identity is read
    /// through it ([`StepSpec::served_identities`]) and **never
    /// serialized**, like [`resolved_secrets`](Self::resolved_secrets). The
    /// ledger layer records it and the backend writes it to
    /// [`CLOUD_IDENTITY_SERVER_TOKEN_FILE`](scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE).
    /// A refresh carries none, and leaves the file as the launch wrote it.
    #[serde(skip)]
    pub credential_server_token: Option<String>,
    /// The generation of the Run's shared services this Step's
    /// [`uses`](Self::uses) reach (ADR-0058): the Run's newest service Take
    /// when its launch was still wanted, stamped at LAUNCH and **never
    /// serialized**, like [`resolved_secrets`](Self::resolved_secrets). The
    /// executor resolves each used service to that Take's own address, so a
    /// Step of an earlier Take still running after a Rerun never reaches the
    /// next Take's fresh instance (git-bug 4f40f09). `None` for a Step that
    /// uses no shared service.
    #[serde(skip)]
    pub service_take: Option<i64>,
    /// The privilege escalations **admitted** for this step (ADR-0039) — already
    /// authorized against the run's Environment whitelist and fork-lockout at run
    /// creation. The executor applies *exactly* these above the hardened baseline
    /// and nothing more (fail-closed). Default = the restricted baseline.
    #[serde(default)]
    pub run_as_root: bool,
    /// The uid the Step runs as (`security.run_as_user`), when it names a
    /// non-zero one. Self-service and not a grant: the container still runs
    /// with `runAsNonRoot`. Root is [`run_as_root`](Self::run_as_root) alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<u32>,
    #[serde(default)]
    pub add_capabilities: Vec<String>,
    #[serde(default)]
    pub privileged: bool,
    /// The step's authored execution deadline in seconds (ADR-0047), if any.
    /// `None` = the executor's configured global default (1h). The backend
    /// enforces it primarily (kubelet `activeDeadlineSeconds` / local
    /// kill-timer); the scheduler keeps an engine-side backstop.
    #[serde(default)]
    pub timeout_seconds: Option<u32>,
    /// The CAS tree roots of the workspaces this step consumes (ADR-0007/
    /// 0029/0045): the outputs of its `needs` (or its explicit `inputs:`
    /// subset), merged in order. Filled by the scheduler at launch; the
    /// executor materializes them into `/workspace` before the step starts.
    #[serde(default)]
    pub workspace_inputs: Vec<String>,
    /// The Run's file inputs this Step receives (ADR 0096 §4), fetched after
    /// [`workspace_inputs`](Self::workspace_inputs) and kept out of it, so
    /// skip signatures and root indices are unchanged. Filled at launch for a
    /// Step written in the Pipeline file; always empty for a Library Step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_file_roots: Vec<FileInputRoot>,
    /// The Run's org, `None` for a Run of no repository. Not part of the
    /// stored spec: the store fills it from the Run's row in the read that
    /// returns the spec ([`StepStore::step_spec`](crate::stores::StepStore::step_spec)).
    /// The k8s executor marks the Pods of the orgs the operator lets reach
    /// the cloud's node metadata service.
    #[serde(skip)]
    pub org: Option<String>,
    /// The Run's Project in [`org`](Self::org), filled as it is and `None`
    /// with it. The k8s executor reads both for a placement profile the
    /// operator opened to some Projects only (`only_for`).
    #[serde(skip)]
    pub project: Option<String>,
    /// The workspace-relative paths this step **publishes** downstream
    /// (ADR-0007), authored as `outputs:`. Empty = the whole workspace (the
    /// implicit default). Unlike [`workspace_inputs`](Self::workspace_inputs)
    /// these are authored at compile time, not resolved at launch: the backend
    /// prunes the post-step snapshot to exactly these paths, so a dependent
    /// receives a precise slice and the output hash is unaffected by unrelated
    /// files. A declared path the step did not produce fails the step
    /// (fail-closed — never a silently narrower publish).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspace_outputs: Vec<String>,
    /// Keyed directory Cache (ADR-0065 s1), when the step declared `cache:`.
    /// `dirs`/`key_files` are authored (persisted with the spec); `key` and
    /// `restore` are resolved by the scheduler at LAUNCH (like
    /// [`workspace_inputs`](Self::workspace_inputs)) and ride the in-memory
    /// launch copy. Best-effort end to end: an unresolvable key disables the
    /// cache for the attempt, never fails it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheConfig>,
    /// The forge credential this Step receives (ADR-0076 §9), as Run
    /// creation decided it: the access (a fork pull request's is always
    /// `read`) and the repository. The credential itself is minted when each
    /// Attempt launches and never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_token: Option<ForgeTokenConfig>,
    /// The sandbox Run creation admitted for this Step (ADR-0018, amendment
    /// of 2026-11-12), with the library the org trusted for it. Each launch
    /// checks the org still trusts that library's source for the sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxConfig>,
    /// The registry credential this Step receives (ADR-0018, amendment of
    /// 2026-11-12), as Run creation decided it. The credential itself is
    /// resolved when each Attempt launches and never stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry_auth: Option<RegistryAuthConfig>,
    /// A library Step whose `registry_auth: ${{ inputs.<name> }}` Run
    /// creation decided `false`. It asks for no registry credential
    /// ([`registry_auth`](Self::registry_auth) is `None`), and the executor
    /// leaves out of its Pod a placement profile that carries one, where a
    /// Step that never asked fails its launch. Run creation also drops such
    /// a profile from the stored list when the server holds the placement
    /// config; this covers a launch whose config holds one Run creation did
    /// not see. `false` for every other Step and for a spec stored before
    /// it existed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub registry_auth_decided_off: bool,
    /// Set on a spec stored as a `build` Step, a kind the ADR-0018
    /// amendment of 2026-11-12 removed. Kept as raw data only so the launch
    /// can refuse it naming `lib:scarab-ci::image::build`; nothing else reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<serde_json::Value>,
    /// Artifact publication globs (ADR-0052): filters what the backend
    /// collects from `/scarab/artifacts/` post-step. Empty = everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    /// Placement profile names (ADR-0055) whose admin-defined k8s overlays the
    /// executor merges onto the Pod, in listed order, atop the operator baseline.
    /// Empty = the operator's `default` profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placement_profiles: Vec<String>,
    /// Requested compute resources (ADR-0055), applied to the step container's
    /// requests/limits. Default = the operator baseline's defaults.
    #[serde(default)]
    pub resources: scarab_pipeline::Resources,
    /// The raw pod-spec overlay **admitted** for this step (ADR-0055) — already
    /// authorized against the run's Environment at run creation (a request carries
    /// no authority; fail-closed). The executor strategic-merges it onto the Pod
    /// last. `None` for almost every step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k8s_overlay: Option<serde_json::Value>,
    /// Sidecar services: throwaway backing containers co-located in
    /// this Step's Pod, reachable at `localhost:<port>`. The executor injects
    /// each as a native sidecar (an `initContainer` with `restartPolicy: Always`,
    /// reusing the ADR-0042 machinery); an optional readiness probe gates the
    /// step's main container start. Fenced by inheritance — they die with the Pod
    /// and are re-created fresh on every Attempt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<scarab_pipeline::ServiceSpec>,
    /// Shared-service opt-in (ADR-0058): the names of pipeline-level shared
    /// services this Step reaches over the network. The executor stamps an
    /// opt-in label per name on the Step's Pod so the service's NetworkPolicy
    /// admits it (least-privilege: non-opt-in Pods cannot reach the service).
    /// The scheduler readiness-gates this Step on those services becoming ready.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    /// The concrete matrix coordinate this instance was expanded from (ADR-0023),
    /// e.g. `{features: all, toolchain: stable}`. Carried through from the compiled
    /// pipeline spec (`scarab_pipeline::StepSpec::matrix_values`) so launch-time CEL
    /// interpolation can resolve `${{ matrix.<dim> }}` in the image/command/env.
    /// Empty for steps authored without a matrix. Backward-compatible on the wire
    /// (absent in older stored specs → empty).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub matrix_values: std::collections::BTreeMap<String, String>,
    /// What this Step's `${{ … }}` templates read (ADR-0076): set by the
    /// compiler on a Step inlined from a library, whose `inputs` are its
    /// invocation's bound inputs and whose `outputs` a view of the library's
    /// own Steps. `None` (every Step written in the Pipeline file, and every
    /// spec stored before scopes existed) renders as it always has: `inputs`
    /// are the Run's launch parameters, `outputs` the results of its direct
    /// needs, `matrix` its [`matrix_values`](Self::matrix_values).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<scarab_pipeline::Scope>,
    /// The exit codes with which this Step's failure does not fail the Run
    /// as compiled. `None` for a spec stored before the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_failure: Option<scarab_pipeline::AllowFailure>,
    /// The Check lane this Step counts toward, as compiled. `None` = the
    /// default lane, whose verdict is the Run's status; see [`CheckLane`].
    /// A store reads it into [`StepRun::check_lane`], so a spec without a
    /// lane is stored as it was before lanes existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_lane: Option<String>,
}

/// A step's secret values for one launch, `(name, value)` in declared order.
/// A value is bytes, as stored: a secret file carries them unchanged. Its
/// `Debug` prints the names only, so a logged [`StepSpec`] never carries a
/// value.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ResolvedSecrets(pub Vec<(String, Vec<u8>)>);

impl ResolvedSecrets {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &(String, Vec<u8>)> {
        self.0.iter()
    }

    /// The first secret that `secrets` marks `env: true` whose value is not
    /// UTF-8 text. An environment variable cannot carry it unchanged, so the
    /// launch refuses it; the file can.
    pub fn first_non_text_env(&self, secrets: &[scarab_pipeline::SecretRef]) -> Option<&str> {
        self.0
            .iter()
            .find(|(name, value)| {
                secrets.iter().any(|s| s.env && &s.name == name)
                    && std::str::from_utf8(value).is_err()
            })
            .map(|(name, _)| name.as_str())
    }
}

impl std::fmt::Debug for ResolvedSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(k, _)| format!("{k}=<redacted>")))
            .finish()
    }
}

/// The launch context of a step's keyed directory Cache (ADR-0065 s1).
///
/// `dirs`/`key_files` come from the authored `cache:` (already validated by
/// `scarab-pipeline`) and persist with the stored spec. `key` and `restore`
/// are launch-time enrichment: the scheduler resolves each key file to its
/// blob hash through the merged input roots (last-overlay-wins, the same
/// resolution the workspace materialisation uses), folds [`cache_key`], and
/// looks the key up in `cache_entries` — the restore pairs are `(dir, tree
/// root)` hints the executor turns into token claims + the fetcher's
/// `SCARAB_CACHE_ROOTS`. A hint, never a promise: a root evicted from warm
/// 404s at fetch time and degrades to a tolerated miss.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheConfig {
    /// Workspace-relative directories to cache (authored).
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Workspace-relative files whose blob hashes key the cache (authored).
    #[serde(default)]
    pub key_files: Vec<String>,
    /// The resolved cache key — launch-time only. `None` until resolved, or
    /// when resolution was impossible (no project, a key file absent from the
    /// inputs, no snapshot oracle): the cache is then disabled for the
    /// attempt (no restore claims, no save recording), never an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Launch-resolved `(dir, tree root)` restore hints, in authored dir
    /// order. Empty = nothing to restore (a cold key, or the cache disabled).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restore: Vec<(String, String)>,
    /// The key `restore` was found under when it is not `key`: the default
    /// branch's key, read because the Run's own scope missed (see
    /// [`CacheScope`]). It picks the Depot replica the restore reads from.
    /// Saves always go to `key`, so a restore read from the default branch
    /// is never written back under it. `None` = the restore came from `key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_key: Option<String>,
    /// For a Step of an Environment-governed Run: the key and restore hints
    /// under the Environment's scope (`env:<name>`). Launch-time only. The
    /// launch uses them in place of `key` and `restore` only when an
    /// approved Environment approval gate upstream admits the Step (the test
    /// that lets its cloud identities name the Environment); see
    /// [`use_approved_scope`](Self::use_approved_scope). Until then the Step
    /// reads and writes its ref's scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<CacheResolution>,
}

/// A cache key resolved for one scope, with what to restore from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheResolution {
    pub key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restore: Vec<(String, String)>,
}

impl CacheConfig {
    /// The Step is admitted by an approved Environment approval gate: read
    /// and write the Environment's scope ([`approved`](Self::approved)), with
    /// no fallback. A Step whose Run has no Environment scope keeps its own.
    pub fn use_approved_scope(&mut self) {
        if let Some(approved) = self.approved.take() {
            self.key = Some(approved.key);
            self.restore = approved.restore;
            self.fallback_key = None;
        }
    }
}

/// A Run's **cache scope**: which Runs may write what this Run restores. Fixed
/// when the Run is created and stored with it, so a rerun or retry reads and
/// writes the scope its Run started with.
///
/// - A Step uses its Run's symbolic ref (`refs/heads/x`, `refs/pull/7/head`,
///   `refs/tags/v1`): it writes only that scope and, on a miss, reads the
///   default branch's (`refs/heads/<default>`). A pull request reads
///   `main`'s Cache and never writes it.
/// - In an Environment-governed Run, a Step that an approved Environment
///   approval gate upstream admits uses `env:<name>` instead: it reads and
///   writes only that scope, with no fallback. That is the test that lets a
///   Step's cloud identities name the Environment, so only Steps with the
///   Environment's authority write what its Steps restore (git-bug
///   31a2533). A Step before the gate uses the ref's scope.
/// - A pull request never uses `env:<name>`, even when its Pipeline names an
///   Environment and the Environment admits it: the Pipeline is the pull
///   request's own YAML, so a fork could otherwise write what the next deploy
///   restores. It is scoped like any other Run.
/// - A Run with neither a ref nor an Environment (an inline submission, a
///   comment trigger) has no scope, and its Cache is off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheScope {
    /// The scope a Step reads first and the only one it writes, unless the
    /// Environment's scope applies: the Run's symbolic ref. `None` when the
    /// Run has no full ref; such a Step's Cache is off.
    pub own: Option<String>,
    /// The scope read when `own` has no entry: the default branch's scope.
    /// `None` for a Run on the default branch itself, and when the default
    /// branch was unknown at creation.
    pub fallback: Option<String>,
    /// `env:<name>` when an Environment governs the Run and it is not a pull
    /// request: the scope of a Step an approved Environment approval gate
    /// admits.
    #[serde(default)]
    pub environment: Option<String>,
}

impl CacheScope {
    /// The Environment whose scope a Run uses: `environment`, unless the Run
    /// is a pull request. `pull_request` is true when the event is a pull
    /// request or the Run is locked out of secrets as a fork; a `git_ref`
    /// naming a pull or merge request's head (`refs/pull/…`,
    /// `refs/merge-requests/…`) counts too, which covers a dispatch on a pull
    /// request's ref and a follow-up of a pull request's Run.
    pub fn environment_scope<'a>(
        environment: Option<&'a str>,
        git_ref: Option<&str>,
        pull_request: bool,
    ) -> Option<&'a str> {
        let pull_request_ref = git_ref
            .is_some_and(|r| r.starts_with("refs/pull/") || r.starts_with("refs/merge-requests/"));
        environment.filter(|_| !pull_request && !pull_request_ref)
    }

    /// The scope for a Run on `git_ref`, with `env:<name>` beside it when
    /// `environment` governs the Run (unless it is a pull request, see
    /// [`Self::environment_scope`]). A ref that is not a full `refs/…` name
    /// gives no ref scope: the two kinds of scope must never spell the same
    /// string, and a git ref cannot contain `:`. `default_branch` is the bare
    /// branch name (`main`). `None` when there is neither.
    pub fn for_run(
        environment: Option<&str>,
        git_ref: Option<&str>,
        default_branch: Option<&str>,
        pull_request: bool,
    ) -> Option<Self> {
        let environment =
            Self::environment_scope(environment, git_ref, pull_request).map(|e| format!("env:{e}"));
        let own = git_ref
            .filter(|r| r.starts_with("refs/"))
            .map(str::to_string);
        if own.is_none() && environment.is_none() {
            return None;
        }
        let fallback = own.as_ref().and_then(|own| {
            default_branch
                .filter(|b| !b.is_empty())
                .map(|b| format!("refs/heads/{b}"))
                .filter(|f| f != own)
        });
        Some(Self {
            own,
            fallback,
            environment,
        })
    }
}

/// One settled Step's **cache saves** (ADR-0065 s1), read back from the
/// backend by [`Executor::cache_saves`]: the key the launch resolved and each
/// declared-and-present cache dir's drained subtree root. The scheduler turns
/// these into best-effort `cache_entries` upserts — a failed upsert logs and
/// never fails the step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheSaves {
    pub key: String,
    /// dir → subtree root, present dirs only.
    pub roots: std::collections::BTreeMap<String, String>,
}

/// A point-in-time **infra condition** of a launched unit: the backend-side
/// narration that never reaches the step's own stdout, because it describes why
/// that stdout does not exist yet (ADR-0068).
///
/// On Kubernetes this is the Pod's own account of itself — a container `waiting`
/// reason, an `Unschedulable` scheduler verdict, a `FailedMount` Warning event —
/// the text `kubectl describe pod` shows and that the log endpoint, by
/// construction, cannot: a Pod that never started has no logs to tail.
///
/// A condition is **noteworthy or absent**. `reason` is the backend's stable
/// machine token (`ImagePullBackOff`, `Unschedulable`, `ContainerCreating`) and
/// is what change-detection keys on; `message` is the human sentence, which may
/// be long and may quote registry URLs, so it is redacted before it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InfraCondition {
    /// The backend's machine token for the condition.
    pub reason: String,
    /// The backend's human sentence, when it gave one.
    pub message: Option<String>,
}

impl InfraCondition {
    pub fn new(reason: impl Into<String>, message: Option<String>) -> Self {
        Self {
            reason: reason.into(),
            message,
        }
    }
}

/// A launch that created nothing because something the Step needs is not there
/// yet: the cloud gives no credential for its identity, a secret is not set
/// (git-bug 8faa9f4). The scheduler shows `condition` on the Step, launches it
/// again, and fails the Step with it when it gives up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchHold {
    /// Everyone who can view the Run reads it: no text of a cloud or a plugin.
    pub condition: InfraCondition,
    /// The answer was no, and stays no until a person changes something: the
    /// scheduler gives up once [`REFUSED_LAUNCH_TRIES`] tries failed in a row,
    /// for this reason or another, and the Step fails as a configuration error. Otherwise it tries as often as it does any
    /// launch that fails ([`MAX_DELIVERY_ATTEMPTS`]).
    pub refused: bool,
}

impl std::fmt::Display for LaunchHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            self.condition
                .message
                .as_deref()
                .unwrap_or(&self.condition.reason),
        )
    }
}

/// What the backend observed while **provisioning** a Step's input workspace
/// (ticket 2e1a458), read back at settle by
/// [`Executor::workspace_provisioning`](ports::Executor::workspace_provisioning).
/// On k8s this is the fetch init container's bounded termination summary; a
/// backend with no fan-in sensor answers `None`, harmlessly. Indices are into
/// the DECLARED input-root order — the same order `workspace_inputs` built —
/// and the scheduler maps them back to step ids through
/// [`workspace_input_steps`], never a parallel derivation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisioningReport {
    /// TOTAL fan-in collision count — authoritative even when `sample` was
    /// truncated to fit the transport's byte budget.
    pub collisions: u64,
    /// A bounded sample of the colliding paths (≤8 on the k8s transport).
    pub sample: Vec<ProvisioningCollision>,
}

/// One sampled fan-in collision, as the backend reported it: a path two input
/// roots both carried with differing content; the last root in declared order
/// won (ADR-0007).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvisioningCollision {
    pub path: String,
    /// Index (into the declared input-root order) of the winning root.
    pub winner: usize,
    /// Index of the root whose entry was overwritten.
    pub loser: usize,
}

/// A Step's sandbox (ADR-0018, amendment of 2026-11-12), as Run creation
/// admitted it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxConfig {
    pub sandbox: scarab_pipeline::Sandbox,
    /// The org whose trust admitted it: the Run's repository owner.
    pub org: String,
    /// The content hash of the library version that defines the Step (the
    /// last link of its `origin`), whose source the org trusted for the
    /// sandbox at Run creation.
    pub library: String,
}

/// A Step's registry credential (ADR-0018, amendment of 2026-11-12): what
/// Run creation decided, and the credential resolved for one Attempt's
/// launch. Mounted as a dockerconfigjson file, never an environment
/// variable.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryAuthConfig {
    /// The Run's repository: what the scoped `REGISTRY_AUTH` secret resolves
    /// against and what the forge derives its credential for. Empty for a
    /// Run with no repository, which gets no credential.
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub name: String,
    /// A fork pull request, or a Run locked out of its Environment's
    /// secrets: no credential at any launch. Each launch also reads the
    /// Run's recorded trigger.
    #[serde(default)]
    pub locked_out: bool,
    /// The content hash of the library version that defines the Step, when
    /// the org trusted its source with the registry credential at Run
    /// creation: only then may the Step receive any credential, and each
    /// launch checks the trust again. `None` (a Step written in the Pipeline
    /// file, a `file:` library, or an untrusted library): no credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// The same library version, when the org also trusted its source with
    /// forge credentials at Run creation: only then may the Step receive the
    /// forge-derived credential, and each launch checks both trusts again.
    /// `None`: a `REGISTRY_AUTH` secret or nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_library: Option<String>,
    /// A scoped `REGISTRY_AUTH` secret's dockerconfigjson, resolved at
    /// LAUNCH — **never serialized**. Takes precedence over
    /// [`derived_auth`](Self::derived_auth).
    #[serde(skip)]
    pub registry_auth_json: Option<String>,
    /// The forge-derived credential for the forge's own registry, resolved
    /// at LAUNCH — **never serialized**.
    #[serde(skip)]
    pub derived_auth: Option<RegistryCredential>,
    /// Set at LAUNCH, only once the launch found the Step may receive a
    /// credential: not a fork pull request, not locked out, and its library
    /// still trusted with the registry credential. `registry_auth` alone does
    /// not mean this: a Step written in the Pipeline file, or from an
    /// untrusted library, has it with no library. The executor applies a
    /// `registry_auth_only` placement profile only when it is set. Never
    /// stored, so a stored spec never carries it.
    #[serde(skip)]
    pub credential_eligible: bool,
    /// Set at LAUNCH, like `credential_eligible`: no secret resolved, and a
    /// placement profile of the Step carries its login.
    #[serde(skip)]
    pub from_placement_profile: bool,
}

impl RegistryAuthConfig {
    /// The values in the resolved credential that a log must never show:
    /// the dockerconfigjson itself, each `auth`, `password`, `identitytoken`
    /// and `registrytoken` in it, and the password half of each decoded
    /// `auth`; or the forge-derived token and the `auth` Scarab builds from
    /// it.
    fn secret_values(&self) -> Vec<String> {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD;
        let mut out = Vec::new();
        if let Some(json) = self.registry_auth_json.as_deref() {
            out.push(json.to_string());
            let parsed: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
            if let Some(auths) = parsed.get("auths").and_then(|a| a.as_object()) {
                for entry in auths.values() {
                    for key in ["auth", "password", "identitytoken", "registrytoken"] {
                        if let Some(v) = entry.get(key).and_then(|v| v.as_str()) {
                            out.push(v.to_string());
                        }
                    }
                    let decoded = entry
                        .get("auth")
                        .and_then(|v| v.as_str())
                        .and_then(|a| b64.decode(a).ok())
                        .and_then(|d| String::from_utf8(d).ok());
                    if let Some((_, password)) = decoded.as_deref().and_then(|d| d.split_once(':'))
                    {
                        out.push(password.to_string());
                    }
                }
            }
        }
        if let Some(cred) = &self.derived_auth {
            out.push(cred.token.clone());
            out.push(b64.encode(format!("{}:{}", cred.username, cred.token)));
        }
        out.retain(|v| !v.is_empty());
        out
    }
}

/// The in-memory half of a derived registry credential (mirrors the forge
/// port's type without a crate dependency; the engine stays forge-free).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryCredential {
    /// Registry host, e.g. `ghcr.io`.
    pub registry: String,
    pub username: String,
    pub token: String,
}

/// A Step's forge credential (ADR-0076 §9): what Run creation decided, and
/// the credential minted for one Attempt's launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeTokenConfig {
    /// `read` or `write`, fixed at Run creation. A fork pull request's is
    /// always `read`.
    pub access: scarab_pipeline::ForgeToken,
    /// The Run's repository, the only one the credential is for.
    pub owner: String,
    pub name: String,
    /// The Run is a fork pull request, or is locked out of its
    /// Environment's secrets: every launch gets `read`, whatever `access`
    /// says.
    #[serde(default)]
    pub read_only: bool,
    /// The content hash of the library version this Step was written in,
    /// set when Run creation let the Step hold a long-lived token because
    /// the org trusts that library. Each launch on a connection that does
    /// not mint short-lived tokens checks the org still trusts it. `None`:
    /// the Step may hold only a short-lived token, and a launch on a
    /// long-lived connection fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_library: Option<String>,
    /// The credential minted for this launch — filled at LAUNCH, **never
    /// serialized**. The executor mounts it as the files
    /// `/scarab/secrets/forge-token` and `/scarab/secrets/forge-username`,
    /// never as an environment variable.
    #[serde(skip)]
    pub credential: Option<ForgeCredential>,
}

/// The in-memory half of a minted forge credential (mirrors the forge
/// port's type without a crate dependency; the engine stays forge-free).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeCredential {
    pub username: String,
    pub token: String,
    /// The forge minted it for this launch and it can be revoked (a GitHub
    /// App installation token). `false`: the connection's long-lived token,
    /// which is never revoked.
    pub minted: bool,
}

/// The forge credential an execution's unit held, read back from the
/// backend by [`Executor::take_forge_credential`] so that whichever control
/// plane sees the Attempt end can revoke it (ADR-0076 §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountedForgeCredential {
    /// The repository the credential is for.
    pub owner: String,
    pub name: String,
    pub credential: ForgeCredential,
}

/// One artifact of record (ADR-0052): an output a step published to
/// `/scarab/artifacts/`, name-addressed per run, immutable once written.
/// The blob lives in the object store (NOT the workspace CAS — independent
/// lifecycle); this is its metadata row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactMeta {
    pub name: String,
    pub size: u64,
    pub content_type: String,
    /// Object-store key holding the bytes.
    pub object_key: String,
}

/// Whether artifact glob `pattern` (ADR-0052) matches `name`, a path
/// under `/scarab/artifacts/`: `*` matches any run of characters
/// (including `/`); everything else is literal. Enough for `dist/*`,
/// `*.tar.gz`, `coverage/*.html`. The one matcher: the k8s harvest filters
/// with it, and the settle names a glob that matched nothing with it.
pub fn artifact_glob_matches(pattern: &str, name: &str) -> bool {
    fn inner(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => inner(&p[1..], n) || (!n.is_empty() && inner(p, &n[1..])),
            (Some(pc), Some(nc)) if pc == nc => inner(&p[1..], &n[1..]),
            _ => false,
        }
    }
    inner(pattern.as_bytes(), name.as_bytes())
}

#[cfg(test)]
mod artifact_glob_tests {
    use super::artifact_glob_matches as glob_match;

    #[test]
    fn artifact_globs_match_segments_and_extensions() {
        assert!(glob_match("dist/*", "dist/app.tar.gz"));
        assert!(glob_match("*.tar.gz", "release.tar.gz"));
        assert!(glob_match("coverage/*.html", "coverage/index.html"));
        assert!(!glob_match("*.html", "coverage.txt"));
        assert!(glob_match("exact.txt", "exact.txt"));
        assert!(!glob_match("exact.txt", "other.txt"));
    }
}

/// A persisted artifact version (ADR-0056): [`ArtifactMeta`] plus the
/// provenance that makes it immutable per attempt. A retry never overwrites a
/// prior attempt's version; the name-addressed "of record" download resolves
/// to the latest version whose attempt **succeeded** (a consumer must never
/// silently receive a failed attempt's partial file), while failed-attempt
/// versions are retained as evidence and swept with the run's TTL class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub meta: ArtifactMeta,
    /// The step that published this version.
    pub step: StepId,
    /// The attempt that published this version — the evidence key.
    pub attempt: AttemptId,
    /// Whether that attempt's verdict was success (of-record candidates only).
    pub succeeded: bool,
    pub created_at: Timestamp,
}

/// A manual/approval gate that suspends a run until released.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Gate {
    pub run: RunId,
    pub step: StepId,
    pub approved: bool,
}

// ---------------------------------------------------------------------------
// Transactional outbox
// ---------------------------------------------------------------------------

/// The durable-store-assigned identity of an outbox row (a monotonic sequence).
/// `OutboxId(0)` marks a message not yet persisted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OutboxId(pub i64);

/// A message on the transactional outbox — the coordination bus between the
/// durable brain and the executor (ADR-0003). A state transition and the intent
/// to act on it are written in one transaction; a drainer later claims and
/// dispatches. `idempotency_key` is unique, so a logical effect is enqueued once
/// and any duplicate dispatch is neutralized by the fence at the consumer
/// (ADR-0021).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxMessage {
    /// Store-assigned id (`OutboxId(0)` before it is persisted).
    pub id: OutboxId,
    pub run: RunId,
    /// What kind of effect to perform (e.g. `"launch_step"`).
    pub kind: String,
    /// Effect-specific payload.
    pub payload: serde_json::Value,
    /// Unique key collapsing duplicate enqueues to a single effect.
    pub idempotency_key: String,
    pub at: Timestamp,
}

/// A deploy run's durable target: the repo it deploys, the environment it
/// targets, and the git ref it ships (ADR-0037). Recorded at run creation for
/// runs whose pipeline declared an `environment:`; absent for ordinary CI runs.
/// Lets admission find the environment's protection rules at gate-approval time
/// without parsing the stored IR blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeployContext {
    pub org: String,
    /// The owning Project's name — its repo's forge name, 1:1 in v1
    /// (ADR-0046: a Project IS the governed repo). Keys the protection-rule
    /// lookup at admission.
    #[serde(alias = "repo")]
    pub project: String,
    pub environment: String,
    pub git_ref: String,
    /// Whether this run is locked out of secrets (a fork PR, ADR-0015/0037). When
    /// true the launch path injects no secrets even for env-scoped steps.
    #[serde(default)]
    pub locked_out: bool,
    /// The id of the Environment that admitted the Run at its creation
    /// (ADR-0090): an Environment deleted and created again under the name
    /// has another id, and a launch or refresh then gives the Step none of
    /// its cloud identities. `None` for a Run created before Scarab
    /// recorded it, or on a server with no governance store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_id: Option<String>,
}

/// The Pipeline file a Run was created from, recorded at creation so the Run
/// page shows the YAML the Run compiled rather than the file as it reads now.
/// Inline Runs have none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPipelineSource {
    /// The repo-relative path (`.scarab/ci.yaml`).
    pub path: String,
    /// The file as the forge returned it.
    pub source: String,
    /// The commit the file was read at; `None` when it was read at a
    /// symbolic ref no commit was resolved for.
    pub sha: Option<String>,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors returned by the [`Db`] port.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("durable store unavailable")]
    Unavailable,
    #[error("optimistic concurrency conflict")]
    Conflict,
    /// A leader-only write was refused: the caller's [`LeaderTerm`] no longer
    /// holds the lease (git-bug aaf4e3e). Not a fault — the caller lost
    /// leadership while it was paused or slow — so the scheduler ends that
    /// leader leg quietly; it is never counted toward a dead-letter.
    #[error("not the leader: the lease moved to another owner or a later term")]
    NotLeader,
    /// A transaction hit its time bound and rolled back; nothing was written
    /// (git-bug aaf4e3e). Usually a leader-fenced one ([`LEADER_TX_BOUND_MS`]:
    /// a lock wait, a statement, or idle time inside it); any other only by
    /// sitting idle for minutes, the store's limit for every transaction.
    /// Not a fault of the run — a row lock held elsewhere, a slow database —
    /// so the scheduler defers that leader leg to the next tick: no failure
    /// streak starts or ends on it, and nothing dead-letters on it.
    #[error("a transaction hit its time bound and rolled back")]
    FenceTimeout,
    /// The index that keeps an Idempotency key to one Run is missing or was
    /// not built to the end, so a keyed Run was not written. The server
    /// builds it again when it starts.
    #[error("the index runs_start_key_idx is missing or invalid, so no Run was started with an Idempotency key")]
    StartKeysUnenforced,
    #[error("db error: {0}")]
    Other(String),
}

/// Errors returned by the [`Executor`] port.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("failed to launch step: {0}")]
    Launch(String),
    /// The launch was **refused by policy**, not failed by infrastructure:
    /// a decorator decided this step may not run at all (ADR-0071 §2 — the
    /// Deploy Run's Environment is gone or no longer admits its Project). The
    /// scheduler fails the step with `FailureKind::Config` and this reason,
    /// instead of propagating it as a tick error: a refusal is permanent until
    /// an admin acts, so retrying the tick only spins for
    /// `tick_failure_deadline_ms` and then dead-letters the whole Run with the
    /// reason buried. The `String` is the operator-facing reason.
    #[error("launch refused: {0}")]
    Refused(String),
    /// The launch created nothing, and a later try may: see [`LaunchHold`].
    #[error("{0}")]
    Held(LaunchHold),
    #[error("execution backend unavailable")]
    Unavailable,
    /// The unit was made and did not start in the time a caller waits for
    /// it (a debug shell's Pod).
    #[error("{unit} did not start within {secs} seconds")]
    NotStartedInTime { unit: String, secs: u64 },
    #[error("exec error: {0}")]
    Other(String),
    /// The unit's log may not be read: it was not made by a server that
    /// keeps a value ledger (on Kubernetes, its Pod lacks the
    /// `scarab.io/value-ledger` label), so its secret values are not known.
    #[error("the unit was not started with a value ledger: {0}")]
    NotLedgerComplete(String),
}

/// A transition the state machine refused because it is not legal from the
/// current state. This is the pure guard behind the *forward-progress* and
/// *exactly-once* invariants: terminal states are sinks, and a state can only
/// move along an edge the machine declares.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    #[error("illegal run transition {from:?} -> {to:?}")]
    IllegalRun { from: RunStatus, to: RunStatus },
    #[error("illegal step transition {from:?} -> {to:?}")]
    IllegalStep { from: StepStatus, to: StepStatus },
    #[error("run is already in terminal state {0:?}")]
    RunTerminal(RunStatus),
    #[error("step is already in terminal state {0:?}")]
    StepTerminal(StepStatus),
    #[error("no in-flight attempt to finish")]
    NoAttempt,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_step_key_is_twelve_base32_characters() {
        let key = step_key_from_bytes([0, 1, 31, 32, 33, 255, 26, 27, 7, 64, 100, 200]);
        assert_eq!(key, "ab7ab723haei");
        assert!(is_step_key_shape(&key));
        // An authored id is not a key: a capital, a `/`, the wrong length.
        assert!(!is_step_key_shape("AB7AB723HAEI"));
        assert!(!is_step_key_shape("amd64/image"));
        assert!(!is_step_key_shape("build"));
        assert!(!is_step_key_shape("ab7ab723haei2"));
        // 0, 1, 8 and 9 are not base32.
        assert!(!is_step_key_shape("ab7ab723hae1"));
    }
}
