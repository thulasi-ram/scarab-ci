//! # scarab-engine — the durable execution core
//!
//! This crate is a **pure domain crate**: it has ZERO infrastructure
//! dependencies. Its only dependencies are `serde`, `serde_json`,
//! `thiserror` and `async-trait`. There is no database driver, no HTTP
//! client, no Kubernetes client and no async runtime linked in here.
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
pub mod lease;
pub mod logstore;
pub mod ports;
pub mod render;
pub mod scheduler;
pub mod schedules;

pub use delivery::{
    DeliveryOutcome, DeliveryOutcomeKind, DeliveryPipeline, DeliveryRefusal, DeliveryRunClaim,
    HeadQuery, HeadScope, OutcomeWrite, RunCreationState, REASON_COMPILE, REASON_NOT_HEAD,
    UNFINISHED_CREATION_BOUND_MS,
};
pub use lease::{LeaderTerm, Lease, LEADER_TX_BOUND_MS};
pub use logstore::{
    marker_text, LogAppendError, LogBody, LogLease, LogLedgerRows, LogRowKind, LogStreamId,
    LogStreamRow, LogStreamState, LogUnitRow, LogWriter, MountedRepo, MountedValue,
    MountedValueKind, NewLogRow, NotStoredReason, PendingFinalRead, PendingReadCursor,
    PendingReads, PurgeCandidate, SealedGeneration, LEDGER_SETTLED_KEEP_MS, PENDING_EPOCH_SKEW_MS,
    PENDING_RECENT_WINDOW_MS,
};
pub use ports::{
    ledger_revoke_backoff_ms, Clock, Db, Executor, LogChunks, LogFrom, LogSourceRef,
    LogSourceState, RunSettlement, SnapshotRetention, StepLaunch, WorkspaceSnapshots,
    LEDGER_REVOKE_BACKOFF_MAX_MS, LEDGER_REVOKE_BACKOFF_MS, SCHEDULER_LEASE,
};
pub use scheduler::{
    cancel_run_request, environment_approval_met, fail_run_creation, gate_approvers,
    gate_released_at, note_plugin_gate, pin_run_snapshots, plan_rerun, record_gate_approval,
    reject_gate, release_gate, releases_plugin_gate, rerun_step, rerun_step_widened,
    resolve_plugin_gate, retry_step, retry_step_widened, run_status_post_key, unpin_run_snapshots,
    wait_began_at, AttemptTeardown, EnvironmentApproval, ExpiredInput, LeaderPulse, PlanReason,
    PlannedStep, PluginGateError, PluginGateVerdict, RerunError, RerunPlan, Scheduler,
    SchedulerError, Supervision, TeardownAttempt, TickHealth, CANCEL_ATTEMPT, CANCEL_RUN,
    CANCEL_SERVICES, GATE_NO_LONGER_NEEDED, LAUNCH_STEP, MAX_DELIVERY_ATTEMPTS,
    PROVISIONING_DEADLINE_SECS, RUN_FINISHED, RUN_STATUS_CHANGED, SUPERSEDE_TEARDOWN,
};
pub use schedules::{ScheduleEntry, ScheduleFire, ScheduleStore};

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
    /// For a `Failed` or `DeadLettered` run, the Failed step that failed
    /// first, and how many steps failed. `None` for any other status, and for
    /// a dead-lettered run that failed no step.
    #[serde(default)]
    pub failed_step: Option<StepId>,
    #[serde(default)]
    pub failed_steps: u32,
    /// For a `Suspended` run that an Environment governs, its `manual` gates
    /// that are Environment approval gates (ADR-0078 §1), from the stored IR.
    /// Empty for any other run.
    #[serde(default)]
    pub environment_approval_gates: Vec<StepId>,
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

/// How a concurrency group admits a new run when its single slot is already
/// held by another active run (ADR-0011, 0032).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConcurrencyPolicy {
    /// Wait: the new run stays Pending until the holder settles (serialize).
    Queue,
    /// Cancel the in-progress holder, then the new run takes the slot.
    CancelInProgress,
}

impl ConcurrencyPolicy {
    /// Wire token stored on the run.
    pub fn as_str(self) -> &'static str {
        match self {
            ConcurrencyPolicy::Queue => "queue",
            ConcurrencyPolicy::CancelInProgress => "cancel-in-progress",
        }
    }

    /// Parse the wire token; anything unrecognized defaults to the safe `Queue`.
    pub fn from_wire(s: &str) -> ConcurrencyPolicy {
        match s {
            "cancel-in-progress" => ConcurrencyPolicy::CancelInProgress,
            _ => ConcurrencyPolicy::Queue,
        }
    }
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
    /// ADR-0070 §9): nobody released it within `gate_expires_after`, a person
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
    pub fn from_str(s: &str) -> Option<Self> {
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
/// SAME commit as the CAS and its events ([`Db::commit_step_transition`],
/// git-bug 586187a). Both keep the terminal-by-intent guard of the
/// standalone writes: a `Superseded`/`Cancelled` outcome is never
/// overwritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptStamp {
    /// As [`Db::set_attempt_outcome`].
    Outcome(AttemptOutcome),
    /// As [`Db::set_attempt_failure`]: the classification, its cause, and
    /// the `Failed` outcome together.
    Failure {
        kind: FailureKind,
        detail: Option<String>,
    },
}

/// What a step transition's CAS requires of the step's **latest** Attempt,
/// besides its status ([`Db::commit_step_transition`]).
///
/// A status-only CAS is ABA-blind (red team R2-E3): a step read `Running` on
/// `a1` can be cancelled, rerun and claimed `Running` on `a2` before the
/// reader's commit, which then still matches `Running` — and stamps, and
/// tears down, the stale `a1` while `a2` runs on unowned. A transition that
/// acts on the step's in-flight attempt names the one it read, so a frontier
/// that moved is a [`DbError::Conflict`] and the caller re-reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptFrontier<'a> {
    /// No requirement: the CAS is on the status alone.
    Any,
    /// The step's latest Attempt (by mint order) is exactly this one —
    /// `None`: the step has no Attempt at all.
    Is(Option<&'a AttemptId>),
}

/// How one gate wait ends — the verdict a [`Db::resolve_gate_wait`] writes in
/// ONE transaction: the open Attempt closed, the gate step's `Pending →
/// Succeeded|Failed` CAS, and the events of [`gate_resolution_events`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateResolution {
    /// `true` → the gate step goes `Succeeded`; `false` → `Failed` with
    /// [`FailureKind::Gate`].
    pub passed: bool,
    /// The human line journalled on `GateResolved`.
    pub reason: String,
    /// A `gate_expires_after` deadline — also journal the legacy `GateExpired`.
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
}

/// One open wait of a plugin gate (ADR-0076 §7), as the pending-gates query
/// lists it: the gate, its wait's Attempt (the fence a release names), when
/// the wait began, and the inputs rendered when the gate was reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingGateWait {
    pub run: RunId,
    pub step: StepId,
    pub attempt: AttemptId,
    pub started_at: Timestamp,
    pub inputs: serde_json::Value,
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
    /// The declared service name — also the cluster DNS hostname.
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
    pub fn from_str(s: &str) -> Option<Self> {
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
    /// The values of [`secrets`](Self::secrets), resolved at LAUNCH —
    /// **never serialized** (in-memory enrichment only, like
    /// [`oidc_token`](Self::oidc_token)). The executor writes each one as a
    /// file and never puts a value in a Pod spec or argv.
    #[serde(skip)]
    pub resolved_secrets: ResolvedSecrets,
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
    /// The per-attempt OIDC token for keyless cloud federation (ADR-0015),
    /// minted at LAUNCH — **never serialized** (in-memory enrichment only;
    /// delivery to the Pod is a tmpfs file, never env/argv). `None` when the
    /// issuer is not configured.
    #[serde(skip)]
    pub oidc_token: Option<String>,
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
    /// that gives it the `env=<name>` OIDC subject); see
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
///   writes only that scope, with no fallback. That is the test that gives
///   a Step the `env=<name>` OIDC subject, so only Steps with the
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
// Append-only event log
// ---------------------------------------------------------------------------

/// An entry in the append-only event log that is the run's source of truth.
///
/// The `version` field makes the log **version-tolerant**: older events with
/// a lower `version` can still be folded by newer code, and new fields are
/// added with defaults keyed off the version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventKind {
    /// Schema version of this event's payload.
    pub version: u32,
    pub run: RunId,
    pub kind: EventPayload,
    pub at: Timestamp,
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

// ---------------------------------------------------------------------------
// Log index
// ---------------------------------------------------------------------------

/// The Postgres-side **index** of one persisted log chunk (ADR-0013). Log
/// *bodies* live only in the object store (chunked + compressed); Postgres keeps
/// just this offset metadata so the store never bloats with log text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogChunkMeta {
    /// 0-based position of this row within the step's log stream.
    pub seq: u64,
    /// Cumulative *uncompressed* byte offset where this row begins. Marker
    /// rows take no bytes.
    pub byte_offset: u64,
    /// Uncompressed length of this row's body in bytes; 0 for a marker.
    pub len: u64,
    /// Object-store key holding the compressed body; `None` for a marker.
    pub object_key: Option<String>,
    /// Output, or a marker the server wrote.
    #[serde(default)]
    pub kind: LogRowKind,
    /// Why a `not_stored` marker's log was not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<NotStoredReason>,
    /// SHA-256 of the stored body. `None` for a marker and for rows stored
    /// before 0.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<Vec<u8>>,
}

impl LogChunkMeta {
    /// An output row (it has a body).
    pub fn is_output(&self) -> bool {
        self.kind == LogRowKind::Output
    }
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

/// How a write reached Scarab when a PrincipalToken made it rather than its
/// Principal's own session (ADR-0086 §6). Recorded beside `by` on the events
/// that name who acted, so the Run page can say "Rerun by alice through API
/// token ci-bot", or "via claude.ai, through plugin:mcp". Absent for a
/// browser or CLI session.
///
/// Read-compatible both ways: an event without it reads as `None`, and a
/// binary that predates a field of it ignores that field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationTrail {
    /// The PrincipalToken's row id. Never the secret.
    pub token_id: String,
    /// The PrincipalToken's kind: `issued` or `oauth`. Text, so a binary that
    /// predates a kind still reads the event.
    pub token_kind: String,
    /// The OAuth client an `oauth` token was granted to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client: Option<String>,
    /// The Plugin installation (its id) the write came through, when a
    /// Plugin made it with a DelegatedCallerHandle (ADR-0086 §4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_installation: Option<String>,
}

/// The discriminated payload carried by an [`EventKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventPayload {
    RunCreated,
    RunTransitioned {
        from: RunStatus,
        to: RunStatus,
    },
    StepTransitioned {
        step: StepId,
        from: StepStatus,
        to: StepStatus,
    },
    AttemptStarted {
        step: StepId,
        attempt: AttemptId,
    },
    AttemptFinished {
        step: StepId,
        attempt: AttemptId,
        failure: Option<FailureKind>,
        /// The executor's human-readable cause for the failure, when it
        /// reported one (ticket 4cf03d7). Explicitly `#[serde(default)]`:
        /// this event IS persisted in the events table and replayed, so a row
        /// appended before the field existed must still deserialize.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
    },
    /// A single approval was recorded against a `manual` gate by the named
    /// principal (ADR-0037). Append-only, accumulating — the run stays suspended
    /// until enough distinct approvers satisfy the environment's rules, at which
    /// point [`GateReleased`](EventPayload::GateReleased) finalizes the gate.
    GateApproved {
        step: StepId,
        by: String,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    GateReleased {
        step: StepId,
    },
    /// The approvals of an **Environment approval gate**'s current wait met
    /// its Environment's rules (ADR-0078 §4). The server appends it when an
    /// approval completes them; it does not release the gate by itself.
    ///
    /// - `release_at` (Unix ms) — the earliest the gate releases: its wait
    ///   clock's start plus the Environment's wait timer. When that is
    ///   already past, the server releases the gate at once; otherwise the
    ///   scheduler does when it passes.
    /// - `approvers`, `required` — the Environment's approver set (sorted)
    ///   and required count at that moment. Every launch of a Step behind
    ///   the gate that uses the Environment's authority compares the set it
    ///   sees then against these, and is refused when they differ.
    ///
    /// **Forward-only**: a binary from before this variant cannot replay a
    /// log that carries it.
    EnvironmentApprovalMet {
        step: StepId,
        approvers: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required: Option<u32>,
        release_at: i64,
    },
    /// A step was skipped on restart because its inputs were unchanged — its
    /// prior output is carried forward rather than recomputed (ADR-0027). Surfaced
    /// explicitly so a "smart" skip is never mysterious.
    StepSkipped {
        step: StepId,
        reason: String,
    },
    /// The run was dead-lettered (ADR-0047): the system could not obtain a
    /// verdict (infra retries exhausted / a lost execution / poison). The
    /// **operator** signal — `reason` carries the diagnostics.
    RunDeadLettered {
        reason: String,
    },
    /// The run's creation failed after its row existed
    /// ([`Db::begin_run_creation`]): a step the trigger cannot run, a rejected
    /// privilege request, a store error. `reason` is that error. The run goes
    /// `Pending → Failed` in the same commit and is never scheduled.
    ///
    /// **Forward-only**: a binary from before this variant cannot replay a
    /// log that carries it.
    RunCreationFailed {
        reason: String,
    },
    /// An operator requested a run cancel via the API (ADR-0054). Emitted
    /// BEFORE the cancel transitions so an operator-initiated cancel is
    /// attributable and distinguishable from the system's concurrency
    /// auto-cancel (`CancelInProgress`, which emits no such event). `by` is the
    /// acting principal's subject (`None` only when auth is off), mirroring
    /// [`RunRerunRequested`](EventPayload::RunRerunRequested).
    RunCancelRequested {
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// An unapproved gate outlived its opt-in `gate_expires_after` deadline and
    /// failed the run (ADR-0047). Still emitted beside the
    /// [`GateResolved`](EventPayload::GateResolved) that now carries the
    /// verdict, so readers keyed on it keep working.
    GateExpired {
        step: StepId,
    },
    /// A gate's wait **resolved** — passed or failed — and this is the
    /// journalled verdict (slice b, criterion 3). Appended exactly once per
    /// gate Attempt, and only after the guarded step transition out of
    /// `Pending` succeeded (a racing resolver that lost the CAS appends
    /// nothing). A terminal gate is never re-evaluated: readers take the
    /// verdict from here, never by re-deriving it.
    ///
    /// - `attempt` — the gate Attempt (one per wait episode) this closes.
    /// - `passed` — `true`: the gate step went `Succeeded` (a release, an
    ///   elapsed timer); `false`: it went `Failed` with
    ///   [`FailureKind::Gate`].
    /// - `reason` — the human line: why it failed ("not released within
    ///   300s of its needs finishing"), or how it passed.
    /// - `deployment` — retired with the Deployment record (ADR-0074): a
    ///   DeploymentGate's verdict carried the Deployment it waited on. Kept
    ///   only so events already in the log decode; nothing writes it.
    /// - `by` — who decided, when a person or system did: the principal who
    ///   rejected the gate (`reject_gate`), or `external:{step}` for an
    ///   external gate failed by its token. `None` for a release, a timer and
    ///   an expiry; absent on the wire when `None`.
    ///
    /// **Forward-only**: a binary from before this variant cannot replay a
    /// log that carries it.
    GateResolved {
        step: StepId,
        attempt: AttemptId,
        passed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deployment: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A human requested a step rerun (ADR-0056) — the **Take boundary**.
    /// Emitted before any re-arming, so a Take view is a pure replay up to
    /// this event. `invalidated` is the resolved invalidation set (target +
    /// transitive descendants) recorded at press time — deterministic record,
    /// not re-derivation; `by` is the acting principal's subject (the
    /// who-reran-this audit fact, `None` only when auth is off).
    ///
    /// Serialized tag is `RunRerunRequested`; the `RunRestartRequested` alias
    /// keeps events persisted before the restart→rerun rename (2026-07-23)
    /// deserializable — zero-migration, since the DB read path is pure serde
    /// and nothing keys SQL on the tag string.
    #[serde(rename = "RunRerunRequested", alias = "RunRestartRequested")]
    RunRerunRequested {
        target: StepId,
        invalidated: Vec<StepId>,
        by: Option<String>,
        /// The members of `invalidated` that are **upstream** of the target and
        /// are there only because a Workspace Snapshot they produced is gone
        /// (ADR-0061 s5): the rerun was *widened* to regenerate expired inputs
        /// instead of failing a step that could never be provisioned. Empty on
        /// an ordinary rerun, and on every event recorded before widening
        /// existed — hence `default`, which is what keeps the read path
        /// zero-migration (ADR-0022 expand-contract).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        widened: Vec<StepId>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A human retried a **Failed** step (ADR-0056 amendment 2026-07-22) — an
    /// attribution/audit fact, **NOT a Take boundary**. A Retry re-executes the
    /// target (and its dependent cascade) as fresh Attempts *within the current
    /// Take* — `deriveTakes` deliberately ignores this event, so only
    /// `RunRerunRequested` splits Takes. `invalidated` is the resolved cascade
    /// (target + transitive descendants); `by` is the acting principal.
    StepRetryRequested {
        target: StepId,
        invalidated: Vec<StepId>,
        by: Option<String>,
        /// As on [`RunRerunRequested`](EventPayload::RunRerunRequested): the
        /// upstream steps dragged in to regenerate expired Workspace Snapshots
        /// (ADR-0061 s5). Empty on an ordinary retry.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        widened: Vec<StepId>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A control plane that did not launch this attempt resumed supervising
    /// it (ADR-0047 re-adoption, surfaced by ADR-0056). Same attempt, same
    /// fence, no re-execution, no budget consumed — this is the durability
    /// wedge made visible, and it must never render as a new execution.
    AttemptReadopted {
        step: StepId,
        attempt: AttemptId,
    },
    /// A rerun/retry re-armed a step while this attempt was still `Running`
    /// (ADR-0056 amendment): the attempt's input is being replaced, so it can
    /// never honestly finish and its Pod is torn down. Recorded as a fact
    /// (mirroring [`AttemptReadopted`](EventPayload::AttemptReadopted)) so the
    /// supersession is legible rather than a silently-abandoned green attempt;
    /// `by` is the acting principal (`None` only when auth is off).
    AttemptSuperseded {
        step: StepId,
        attempt: AttemptId,
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// The run's opt-in active-time `budget:` was exhausted (ADR-0047);
    /// in-flight steps were cancelled and the run fails.
    RunBudgetExhausted {
        active_ms: i64,
        budget_ms: i64,
    },
    /// An opt-in step (ADR-0058 `uses:`) was failed **fail-closed** because a
    /// shared service it depends on never became ready (a ready-timeout). The
    /// unbound-dependency diagnostic — `reason` names the service(s).
    StepServicesUnready {
        step: StepId,
        reason: String,
    },
    /// A human **pinned** this Run's Workspace Snapshots (ADR-0061 s5): keep
    /// them past the cold tier's retention TTL, for an investigation. The pin is
    /// a durable fact on the run row; this event is its audit half — who asked
    /// for the exception and when — mirroring [`GateApproved`](EventPayload::GateApproved).
    /// `by` is the acting principal (`None` only when auth is off).
    RunSnapshotsPinned {
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// A human released the pin, returning this Run's Workspace Snapshots to the
    /// ordinary TTL. Recorded for the same reason as the pin: an exception that
    /// costs storage should be attributable in both directions.
    RunSnapshotsUnpinned {
        by: Option<String>,
        /// How the write arrived when a token made it ([`DelegationTrail`]);
        /// absent for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// The fan-in merge of this step's input workspaces overwrote paths
    /// (ticket 2e1a458): two (or more) consumed inputs carried the same path
    /// with differing content, and the LAST input in declared order won
    /// (ADR-0007 — semantics, not an accident; this event only makes it
    /// loud). Appended at settle, on success and on step-classed failure
    /// alike (a collision explains failures too). `count` is authoritative;
    /// `sample` is bounded by the backend transport (≤8 paths on k8s — the
    /// full list lives in the fetch container's own log).
    ///
    /// **Forward-only**: like `MissingInputs`, a control plane rolled BACK
    /// past this variant hard-fails deserializing a run that carries it.
    WorkspaceInputCollisions {
        step: StepId,
        attempt: AttemptId,
        count: u64,
        sample: Vec<WorkspaceCollision>,
    },
    /// The backend reported an **infra condition** holding a launched attempt
    /// back — a Pod that cannot be scheduled, an image that will not pull, a
    /// volume that never mounts (ADR-0068). This is the missing channel: the
    /// step's own log stream is empty precisely *because* of this condition,
    /// so the diagnosis has nowhere else to live.
    ///
    /// **Narrative, never authoritative.** Nothing in the engine folds this
    /// variant — the retry budget, admission, and completion all ignore it, and
    /// must keep ignoring it. It exists to be read by a human.
    ///
    /// **Emitted on change, not on observation.** The observer polls far more
    /// often than it appends: one event when a condition first appears
    /// (`held_ms`/`observations` are `None`), and one when it clears or the
    /// attempt goes terminal (both `Some`). A condition that persists for forty
    /// minutes therefore costs two rows, not eighty — which matters because the
    /// run's event log is walked in full on every retry decision
    /// (`settle_failed_attempt`), so a chatty diagnostic would tax exactly the
    /// runs already in trouble.
    StepInfraCondition {
        step: StepId,
        attempt: AttemptId,
        /// The backend's machine token (`ImagePullBackOff`, `Unschedulable`, …).
        reason: String,
        /// The backend's human sentence, already redacted. `None` if it gave none.
        /// An episode is keyed by `reason`: the onset carries the first message,
        /// the closing event the latest one seen under the same reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// How long the condition held. `None` marks the onset event; `Some`
        /// marks the closing one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held_ms: Option<i64>,
        /// How many polls observed it, onset included. Paired with `held_ms`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observations: Option<u32>,
    },
    /// Escape hatch for forward-compatible payloads not yet modelled.
    Raw(serde_json::Value),
}

/// One sampled fan-in collision with its indices resolved to step ids —
/// resolved by the scheduler through [`workspace_input_steps`] (the one
/// consumption function, ADR-0007), so the event names producers, not
/// positions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceCollision {
    pub path: String,
    /// The consumed input whose bytes won (last in declared order).
    pub winner: StepId,
    /// The consumed input whose bytes were overwritten.
    pub loser: StepId,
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
    /// A leader-fenced transaction hit its time bound
    /// ([`LEADER_TX_BOUND_MS`]: a lock wait, a statement, or idle time
    /// inside it) and rolled back; nothing was written (git-bug aaf4e3e).
    /// Not a fault of the run — a row lock held elsewhere, a slow database —
    /// so the scheduler defers that leader leg to the next tick: no failure
    /// streak starts or ends on it, and nothing dead-letters on it.
    #[error("a leader transaction hit its time bound and rolled back")]
    FenceTimeout,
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
    #[error("execution backend unavailable")]
    Unavailable,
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

// ---------------------------------------------------------------------------
// Pure state machine
// ---------------------------------------------------------------------------
//
// Every public method below is a *pure* function of `(self, args)` — it never
// touches a port, a clock, or the outside world. It mutates the aggregate and
// returns the [`EventKind`]s a caller must durably append (state tables are the
// source of truth, the event log is the derived-but-durable record — ADR-0013).
// A caller wires these into the [`Db`] port; the machine itself is I/O-free so
// it can be exhaustively unit-tested with no infra (ADR-0002 / ADR-0017).

/// The dependencies a step actually consumes: its explicit `inputs:` subset when
/// declared, else all of its `needs` (implicit-by-default). `workspace_inputs`
/// and `input_signature` MUST resolve consumption through this one function, so
/// the workspace a step materializes and the signature that decides whether it
/// re-runs are always computed over *exactly* the same set (ADR-0007).
fn consumed<'a>(needs: &'a [StepId], inputs: Option<&'a [StepId]>) -> &'a [StepId] {
    inputs.unwrap_or(needs)
}

/// Resolve a step's **input workspace** from its dependencies.
///
/// A step consumes its explicit `inputs:` subset when declared, else all of its
/// `needs` (implicit-by-default — ADR-0007, 0029). Returns those dependencies'
/// output snapshots (CAS merkle-root hashes), in dependency order, skipping any
/// that produced no workspace. `inputs = None` is the inherit-all default;
/// `Some(subset)` restricts the workspace to just the named needs.
///
/// (The sibling `outputs:` per-path publishing selection is deliberately
/// unimplemented — see the CAS snapshot site and `docs/followups.md`.)
pub fn workspace_inputs(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    output_of: &std::collections::HashMap<StepId, String>,
) -> Vec<String> {
    workspace_input_steps(needs, inputs, output_of)
        .iter()
        .map(|n| {
            output_of
                .get(n)
                .cloned()
                .expect("workspace_input_steps filters on output presence")
        })
        .collect()
}

/// The steps behind [`workspace_inputs`], same filter, same order: the
/// consumed dependencies (via [`consumed`]) that produced an output. This IS
/// the index space of the fetcher's `SCARAB_SNAPSHOT_ROOTS` — a consumed need
/// with no output contributes no root, so index ≠ needs-index — and the
/// mapping from a `ProvisioningReport`'s root indices back to step ids MUST
/// go through this one function (`workspace_inputs` itself is derived from
/// it), never a parallel derivation (ADR-0007's one-function rule on
/// `consumed`).
pub fn workspace_input_steps(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    output_of: &std::collections::HashMap<StepId, String>,
) -> Vec<StepId> {
    consumed(needs, inputs)
        .iter()
        .filter(|n| output_of.contains_key(*n))
        .cloned()
        .collect()
}

/// Fold the **cache key** (ADR-0065 s1): sha256 over the project, the Run's
/// cache `scope` ([`CacheScope`]) and the sorted `(key-file path, blob hash)`
/// pairs, length-prefixed so no crafted path/hash pair can collide with
/// another encoding. The blob hashes come
/// from the input snapshots' tree entries (no content reads) — resolved by
/// the caller through the merged input roots, last-overlay-wins. Deterministic
/// by construction, so launch and settle agree on the key without persisting
/// it: the same inputs always fold the same key.
pub fn cache_key(project: &str, scope: &str, resolved: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut pairs: Vec<&(String, String)> = resolved.iter().collect();
    pairs.sort();
    let mut hasher = Sha256::new();
    hasher.update(format!("{}:{}\n", project.len(), project));
    hasher.update(format!("{}:{}\n", scope.len(), scope));
    for (path, blob) in pairs {
        hasher.update(format!(
            "{}:{}\n{}:{}\n",
            path.len(),
            path,
            blob.len(),
            blob
        ));
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// A deterministic signature of the workspace a step will consume: the output
/// snapshots of the dependencies it consumes (its explicit `inputs:` subset, or
/// all `needs` — resolved identically to [`workspace_inputs`]), in **declared
/// order**. Two runs of a step with the same upstream outputs *in the same
/// order* produce the same signature — the basis for restart skip-if-unchanged
/// (ADR-0027). A consumed need that has produced no output contributes an empty
/// slot, so "an upstream that gained/lost an output" also changes the signature.
/// Because the subset is resolved the same way as the materialized workspace,
/// the signature covers *exactly* the inputs the step consumes: a change in a
/// need it does not consume does not force a re-run (ADR-0007).
///
/// **Order-sensitive on purpose** (ticket 2e1a458; `v2:`). The value this
/// stands for — the fan-in-merged workspace — IS order-dependent: the last
/// root in declared order wins a collision (ADR-0007 amendment 2026-08-26),
/// so reordering `needs:`/`inputs:` can change the step's bytes and must
/// change what "unchanged" means. v1 sorted the parts; that was unreachable
/// as a bug only because the comparison scope was one run's pinned IR — a
/// property of the caller, not of this function, and a landmine for any
/// future cross-IR comparison. The `v2:` prefix makes the format bump
/// deliberate: on upgrade every stored v1 signature compares unequal (one
/// conservative re-run, uniformly), rather than v1-equals-v2 exactly for
/// runs whose needs happened to be alphabetical. The column is opaque TEXT
/// compared for equality, so no migration; a wrong skip is impossible in
/// either direction.
pub fn input_signature(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    output_of: &std::collections::HashMap<StepId, String>,
) -> String {
    let parts: Vec<String> = consumed(needs, inputs)
        .iter()
        .map(|n| {
            format!(
                "{}={}",
                n.0,
                output_of.get(n).map(|s| s.as_str()).unwrap_or("")
            )
        })
        .collect();
    format!("v2:{}", parts.join(";"))
}

/// The set of steps invalidated by restarting `target`: `target` itself plus
/// every step that (transitively) `needs` it. Computed by reverse reachability
/// over the DAG edges — so smart restart re-runs the target and its descendants,
/// leaving siblings and ancestors intact (ADR-0027).
pub fn invalidation_set(target: &StepId, steps: &[StepRun]) -> std::collections::HashSet<StepId> {
    let mut invalid = std::collections::HashSet::new();
    invalid.insert(target.clone());
    // Fixpoint: a step joins the set once any of its needs is in the set.
    let mut changed = true;
    while changed {
        changed = false;
        for s in steps {
            if !invalid.contains(&s.step) && s.needs.iter().any(|n| invalid.contains(n)) {
                invalid.insert(s.step.clone());
                changed = true;
            }
        }
    }
    invalid
}

/// Build an event stamped with the current [`EVENT_VERSION`].
fn event(run: &RunId, kind: EventPayload, at: Timestamp) -> EventKind {
    EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind,
        at,
    }
}

impl RunStatus {
    /// Terminal states are sinks: no transition leaves them. This is what makes
    /// "forward progress or explicit dead-letter" (invariant 1) hold — a run
    /// cannot loop back out of `Succeeded`/`Failed`/`Cancelled`/`DeadLettered`.
    pub fn is_terminal(self) -> bool {
        use RunStatus::*;
        matches!(self, Succeeded | Failed | Cancelled | DeadLettered)
    }

    /// The declared legal edges of the run state machine.
    fn can_transition_to(self, to: RunStatus) -> bool {
        use RunStatus::*;
        matches!(
            (self, to),
            (Pending, Running)
                | (Pending, Cancelled)
                | (Running, Suspended)
                | (Running, Succeeded)
                | (Running, Failed)
                | (Running, Cancelled)
                | (Running, DeadLettered)
                | (Suspended, Running)
                | (Suspended, Cancelled)
        )
    }
}

impl Run {
    /// Mint a fresh run in `Pending` together with its `RunCreated` event.
    pub fn new(id: RunId, created_at: Timestamp) -> (Run, EventKind) {
        let run = Run {
            id: id.clone(),
            status: RunStatus::Pending,
            created_at,
        };
        let ev = event(&id, EventPayload::RunCreated, created_at);
        (run, ev)
    }

    /// Move the run to `to`, returning the transition event to append.
    ///
    /// Rejected (leaving `self` untouched) if `self` is already terminal or the
    /// edge is not declared legal — including a no-op `from == to`, so a crashed
    /// worker replaying the same transition is refused rather than double-counted.
    pub fn transition(
        &mut self,
        to: RunStatus,
        at: Timestamp,
    ) -> Result<EventKind, TransitionError> {
        let from = self.status;
        if from.is_terminal() {
            return Err(TransitionError::RunTerminal(from));
        }
        if !from.can_transition_to(to) {
            return Err(TransitionError::IllegalRun { from, to });
        }
        self.status = to;
        Ok(event(
            &self.id,
            EventPayload::RunTransitioned { from, to },
            at,
        ))
    }
}

impl StepStatus {
    /// Terminal step states — no attempt may start from here.
    pub fn is_terminal(self) -> bool {
        use StepStatus::*;
        matches!(self, Succeeded | Failed | Skipped | Cancelled)
    }
}

impl StepRun {
    /// A step with no attempts yet and no dependencies, in `Pending`.
    pub fn new(run: RunId, step: StepId) -> StepRun {
        StepRun {
            run,
            step,
            status: StepStatus::Pending,
            attempts: Vec::new(),
            needs: Vec::new(),
            gate_kind: None,
            key: None,
        }
    }

    /// Whether this step is a gate (suspends the run rather than launching).
    pub fn is_gate(&self) -> bool {
        self.gate_kind.is_some()
    }

    /// Mark a `Pending` step as `Ready` for admission.
    pub fn mark_ready(&mut self, at: Timestamp) -> Result<EventKind, TransitionError> {
        let from = self.status;
        if from != StepStatus::Pending {
            return Err(TransitionError::IllegalStep {
                from,
                to: StepStatus::Ready,
            });
        }
        self.status = StepStatus::Ready;
        Ok(self.step_transition(from, StepStatus::Ready, at))
    }

    /// Begin a (re)attempt: push a fresh [`Attempt`] and move to `Running`.
    ///
    /// Legal only from `Pending` or `Ready` (a fresh admission or a retry that
    /// re-armed the step). Returns the `StepTransitioned` + `AttemptStarted`
    /// events. Each restart mints a *new* attempt — the at-least-once unit.
    pub fn start_attempt(
        &mut self,
        attempt: AttemptId,
        at: Timestamp,
    ) -> Result<Vec<EventKind>, TransitionError> {
        let from = self.status;
        match from {
            StepStatus::Pending | StepStatus::Ready => {}
            s if s.is_terminal() => return Err(TransitionError::StepTerminal(s)),
            other => {
                return Err(TransitionError::IllegalStep {
                    from: other,
                    to: StepStatus::Running,
                })
            }
        }
        self.status = StepStatus::Running;
        self.attempts.push(Attempt {
            id: attempt.clone(),
            started_at: at,
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
        });
        Ok(vec![
            self.step_transition(from, StepStatus::Running, at),
            event(
                &self.run,
                EventPayload::AttemptStarted {
                    step: self.step.clone(),
                    attempt,
                },
                at,
            ),
        ])
    }

    /// Finish the in-flight attempt with an optional [`FailureKind`].
    ///
    /// Outcome — and hence the *bounded* retry that guarantees forward progress:
    /// - success (`None`)            → `Succeeded`.
    /// - `Step` / `Timeout` failure  → `Failed` (a verdict was produced; retry
    ///   is only ever the author's opt-in `retry:` assertion, ADR-0047).
    /// - never-started `Infra`, attempts left (`< max_attempts`) → back to
    ///   `Ready` for an auto-retry (no side effect was possible).
    /// - never-started `Infra`, attempts exhausted → `Failed` (poison; caller
    ///   dead-letters the run).
    /// - post-start `Infra` → `Failed` (a side effect may exist; assertion-gated
    ///   retry lands with the ADR-0047 retry-loop slice).
    pub fn finish_attempt(
        &mut self,
        failure: Option<FailureKind>,
        max_attempts: u32,
        at: Timestamp,
    ) -> Result<Vec<EventKind>, TransitionError> {
        if self.status != StepStatus::Running {
            return Err(TransitionError::IllegalStep {
                from: self.status,
                to: StepStatus::Succeeded,
            });
        }
        let attempt = match self.attempts.last_mut() {
            Some(a) => {
                a.failure = failure;
                a.id.clone()
            }
            None => return Err(TransitionError::NoAttempt),
        };
        let from = StepStatus::Running;
        let to = match failure {
            None => StepStatus::Succeeded,
            // A verdict (Step/Timeout) or a permanent rejection (Config, or
            // inputs gone from every tier — MissingInputs, ticket e140121)
            // fails the step outright — never auto-retried.
            Some(
                FailureKind::Step
                | FailureKind::Timeout
                | FailureKind::Config
                | FailureKind::MissingInputs
                | FailureKind::Gate,
            ) => StepStatus::Failed,
            Some(FailureKind::Infra {
                never_started: true,
            }) => {
                if (self.attempts.len() as u32) < max_attempts {
                    StepStatus::Ready
                } else {
                    StepStatus::Failed
                }
            }
            // A started (or possibly-started, for Lost) process may have
            // side-effected: retry only on the author's `retry:` assertion —
            // the scheduler's settle path owns that decision (ADR-0047).
            Some(
                FailureKind::Infra {
                    never_started: false,
                }
                | FailureKind::Lost,
            ) => StepStatus::Failed,
        };
        self.status = to;
        Ok(vec![
            event(
                &self.run,
                EventPayload::AttemptFinished {
                    step: self.step.clone(),
                    attempt,
                    failure,
                    // The pure state machine has no executor to ask; the
                    // scheduler's settle path is where causes are known.
                    cause: None,
                },
                at,
            ),
            self.step_transition(from, to, at),
        ])
    }

    /// Cancel a non-terminal step (e.g. its run was cancelled).
    pub fn cancel(&mut self, at: Timestamp) -> Result<EventKind, TransitionError> {
        let from = self.status;
        if from.is_terminal() {
            return Err(TransitionError::StepTerminal(from));
        }
        self.status = StepStatus::Cancelled;
        Ok(self.step_transition(from, StepStatus::Cancelled, at))
    }

    /// Number of attempts made so far.
    pub fn attempt_count(&self) -> usize {
        self.attempts.len()
    }

    /// The in-flight (latest) attempt, i.e. the current fence for execution.
    pub fn current_attempt(&self) -> Option<&Attempt> {
        self.attempts.last()
    }

    fn step_transition(&self, from: StepStatus, to: StepStatus, at: Timestamp) -> EventKind {
        event(
            &self.run,
            EventPayload::StepTransitioned {
                step: self.step.clone(),
                from,
                to,
            },
            at,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn workspace_inputs_inherit_needs_outputs_in_order() {
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into())];
        // `None` = implicit-by-default: inherit every need's output workspace.
        assert_eq!(
            workspace_inputs(&needs, None, &outputs),
            vec!["hash-a", "hash-b"]
        );
    }

    #[test]
    fn workspace_inputs_skip_needs_that_produced_nothing() {
        // `b` never produced a workspace → it contributes no input.
        let outputs = HashMap::from([(StepId("a".into()), "hash-a".to_string())]);
        let needs = vec![StepId("a".into()), StepId("b".into())];
        assert_eq!(workspace_inputs(&needs, None, &outputs), vec!["hash-a"]);
    }

    #[test]
    fn workspace_inputs_explicit_subset_selects_only_named_needs() {
        // D needs [a, b] but declares `inputs: [b]` — only B's output workspace
        // flows in, in declared order, and A's is excluded.
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into())];
        let inputs = vec![StepId("b".into())];
        assert_eq!(
            workspace_inputs(&needs, Some(&inputs), &outputs),
            vec!["hash-b"],
            "explicit inputs: [b] excludes A's workspace"
        );
    }

    #[test]
    fn workspace_inputs_explicit_subset_preserves_order_and_skips_empty() {
        // Declared order is honored (c before a), and a selected need that
        // produced nothing is skipped — same skip-empty rule as the None path.
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("c".into()), "hash-c".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into()), StepId("c".into())];
        let inputs = vec![StepId("c".into()), StepId("b".into()), StepId("a".into())];
        assert_eq!(
            workspace_inputs(&needs, Some(&inputs), &outputs),
            vec!["hash-c", "hash-a"],
            "c then a in declared order; b skipped (no output)"
        );
    }

    /// `workspace_input_steps` IS the index space of the fetcher's root list
    /// (ticket 2e1a458): consumed needs that produced an output, in declared
    /// order — so root index ≠ needs index whenever a need produced nothing.
    /// The collision event's index→StepId mapping goes through this one
    /// function; this pins the filter it must reproduce.
    #[test]
    fn workspace_input_steps_is_the_root_index_space() {
        // `a` produced nothing: the root list is [b, c], so index 0 is B —
        // NOT a. Mapping through the needs list instead of through this
        // function would misattribute every collision.
        let outputs = HashMap::from([
            (StepId("b".into()), "hash-b".to_string()),
            (StepId("c".into()), "hash-c".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into()), StepId("c".into())];
        assert_eq!(
            workspace_input_steps(&needs, None, &outputs),
            vec![StepId("b".into()), StepId("c".into())]
        );
        // And `workspace_inputs` is DERIVED from it (one function, ADR-0007):
        // same filter, same order, hashes instead of ids.
        assert_eq!(
            workspace_inputs(&needs, None, &outputs),
            vec!["hash-b", "hash-c"]
        );
        // Explicit `inputs:` resolves through the same filter.
        let inputs = vec![StepId("c".into()), StepId("a".into())];
        assert_eq!(
            workspace_input_steps(&needs, Some(&inputs), &outputs),
            vec![StepId("c".into())]
        );
    }

    /// FLIPPED from `input_signature_is_stable_and_order_independent`
    /// (ticket 2e1a458): the signature stands for the fan-in-merged
    /// workspace, and that value is order-dependent (last declared root wins
    /// a collision, ADR-0007) — so reordering the declaration MUST change
    /// the signature. Same order stays stable (that is what skip-if-
    /// unchanged compares), and the `v2:` prefix pins the deliberate format
    /// bump (uniform invalidation on upgrade — never coincidental
    /// v1-equals-v2 for alphabetical needs).
    #[test]
    fn input_signature_is_order_sensitive_and_stable() {
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let ab = input_signature(&[StepId("a".into()), StepId("b".into())], None, &outputs);
        let ba = input_signature(&[StepId("b".into()), StepId("a".into())], None, &outputs);
        assert_ne!(
            ab, ba,
            "order determines the merged bytes, so it is part of what \
             'unchanged' means"
        );
        // Same order ⇒ stable: the signature is a pure function of the
        // declared order and the outputs.
        assert_eq!(
            ab,
            input_signature(&[StepId("a".into()), StepId("b".into())], None, &outputs)
        );
        // The deliberate format bump: v1 (sorted, unprefixed) can never
        // equal v2 by coincidence.
        assert!(ab.starts_with("v2:"), "{ab}");

        // A changed upstream output changes the signature (→ cascade on rerun).
        let changed = HashMap::from([
            (StepId("a".into()), "hash-a2".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        assert_ne!(
            ab,
            input_signature(&[StepId("a".into()), StepId("b".into())], None, &changed)
        );

        // A need that produced no output contributes an empty slot, so gaining an
        // output also changes the signature.
        let missing = HashMap::from([(StepId("b".into()), "hash-b".to_string())]);
        assert_ne!(
            ab,
            input_signature(&[StepId("a".into()), StepId("b".into())], None, &missing)
        );
    }

    #[test]
    fn input_signature_reflects_only_selected_inputs() {
        let needs = [StepId("a".into()), StepId("b".into())];
        // A step declaring `inputs: [b]` signs over B only — its signature is
        // computed over exactly the selected subset (ADR-0007), so it is
        // independent of A's output entirely.
        let base = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let selected = [StepId("b".into())];
        let sig = input_signature(&needs, Some(&selected), &base);

        // Change A's output: a signature over `inputs: [b]` MUST NOT move.
        let a_changed = HashMap::from([
            (StepId("a".into()), "hash-a2".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        assert_eq!(
            sig,
            input_signature(&needs, Some(&selected), &a_changed),
            "a need outside the `inputs:` subset must not affect the signature"
        );

        // Change B's output: the signature MUST move (B is consumed).
        let b_changed = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b2".to_string()),
        ]);
        assert_ne!(
            sig,
            input_signature(&needs, Some(&selected), &b_changed),
            "a change in the consumed input must change the signature"
        );

        // And the subset signature differs from the inherit-all signature.
        assert_ne!(
            sig,
            input_signature(&needs, None, &base),
            "signing over [b] differs from signing over all needs"
        );
    }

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

    /// Diamond: A -> {B, C} -> D. Rerunning B invalidates B and its descendant
    /// D, but not its sibling C nor its ancestor A.
    #[test]
    fn invalidation_set_is_target_plus_transitive_dependents() {
        fn step(id: &str, needs: &[&str]) -> StepRun {
            let mut s = StepRun::new(RunId("r".into()), StepId(id.into()));
            s.needs = needs.iter().map(|n| StepId((*n).into())).collect();
            s
        }
        let steps = vec![
            step("A", &[]),
            step("B", &["A"]),
            step("C", &["A"]),
            step("D", &["B", "C"]),
        ];
        let invalid = invalidation_set(&StepId("B".into()), &steps);
        assert_eq!(invalid.len(), 2);
        assert!(invalid.contains(&StepId("B".into())));
        assert!(invalid.contains(&StepId("D".into())));
        assert!(!invalid.contains(&StepId("A".into())), "ancestor untouched");
        assert!(!invalid.contains(&StepId("C".into())), "sibling untouched");
    }

    /// Guards the serde alias behind the restart→rerun rename (2026-07-23): an
    /// event PERSISTED under the old tag `RunRestartRequested` must still
    /// deserialize into the renamed `RunRerunRequested` variant. The DB read
    /// path is pure serde and nothing keys SQL on the tag string, so this alias
    /// is the whole zero-migration contract — do not drop
    /// `#[serde(alias = "RunRestartRequested")]` without a data migration.
    #[test]
    fn legacy_run_restart_requested_tag_deserializes_as_rerun() {
        let legacy = serde_json::json!({
            "RunRestartRequested": { "target": "b", "invalidated": ["b"], "by": null }
        });
        let payload: EventPayload =
            serde_json::from_value(legacy).expect("legacy tag deserializes via alias");
        match payload {
            EventPayload::RunRerunRequested {
                target,
                invalidated,
                by,
                widened,
                ..
            } => {
                assert_eq!(target, StepId("b".into()));
                assert_eq!(invalidated, vec![StepId("b".into())]);
                assert_eq!(by, None);
                // A pre-ADR-0061 event carries no `widened` key at all; the
                // `#[serde(default)]` is what keeps the read path zero-migration.
                assert!(widened.is_empty());
            }
            other => panic!("expected RunRerunRequested, got {other:?}"),
        }
    }

    /// ADR-0064 / ticket 4cf03d7: `AttemptFinished` gained `cause`, and the
    /// events table replays rows written before it existed. A literal
    /// pre-`cause` JSON row must still deserialize (with `cause: None`) —
    /// kills removing the field's `#[serde(default)]`, which would make every
    /// replay of an old run's log fail at the first finished attempt.
    #[test]
    fn attempt_finished_without_cause_still_deserializes() {
        let old = r#"{"AttemptFinished":{"step":"build","attempt":"a1","failure":{"Infra":{"never_started":false}}}}"#;
        let payload: EventPayload = serde_json::from_str(old).expect("pre-cause row deserializes");
        match payload {
            EventPayload::AttemptFinished {
                step,
                attempt,
                failure,
                cause,
            } => {
                assert_eq!(step, StepId("build".into()));
                assert_eq!(attempt, AttemptId("a1".into()));
                assert_eq!(
                    failure,
                    Some(FailureKind::Infra {
                        never_started: false
                    })
                );
                assert_eq!(cause, None, "an old row simply has no recorded cause");
            }
            other => panic!("expected AttemptFinished, got {other:?}"),
        }
    }

    /// And a cause that IS recorded survives the round-trip — kills a
    /// `skip_serializing` (unconditional) mutation that would accept the cause
    /// in memory and lose it in the persisted event.
    #[test]
    fn attempt_finished_cause_round_trips() {
        let payload = EventPayload::AttemptFinished {
            step: StepId("build".into()),
            attempt: AttemptId("a2".into()),
            failure: Some(FailureKind::Infra {
                never_started: false,
            }),
            cause: Some("cold tier refused: connection refused".into()),
        };
        let json = serde_json::to_string(&payload).unwrap();
        let back: EventPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, payload);
    }

    /// ADR-0074 removed the Deployment record, but events it journalled stay
    /// in the log and must still replay: a `GateResolved` carrying the
    /// Deployment it waited on, and an attempt failed with the retired
    /// `DeploymentRequestIncomplete` (read back as `Step`).
    #[test]
    fn events_from_the_deployment_record_still_decode() {
        let gate: EventPayload = serde_json::from_value(serde_json::json!({
            "GateResolved": {
                "step": "live", "attempt": "a1", "passed": true,
                "reason": "live", "deployment": 42
            }
        }))
        .expect("an old GateResolved decodes");
        assert!(matches!(
            gate,
            EventPayload::GateResolved {
                deployment: Some(42),
                passed: true,
                ..
            }
        ));
        let failed: FailureKind =
            serde_json::from_value(serde_json::json!("DeploymentRequestIncomplete"))
                .expect("the retired failure kind decodes");
        assert_eq!(failed, FailureKind::Step);
    }
}
