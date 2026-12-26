//! The pure durable scheduler loop (ADR-0011).
//!
//! This is the durable *brain*: expressed entirely against the [`Db`],
//! [`Clock`] and [`Executor`] ports, it carries no infra and is driven in tests
//! by real Postgres + a fake executor. One `tick` per run does the whole cycle:
//!
//! 1. **Leader lease** — a single admitter per cluster (ADR-0011).
//! 2. **Admit** — start a Pending run, promote dep-satisfied steps to Ready,
//!    then atomically claim ready steps (ready→running, no double-dispatch),
//!    mint an Attempt for each, and emit a launch **intent on the outbox**
//!    (control-plane / data-plane split, ADR-0004).
//! 3. **Reconcile** — drain launch intents, launch via the executor
//!    (idempotent — re-attaches after a crash), poll, and on a terminal Pod
//!    record the step's terminal state.
//! 4. **Advance** — when every step is terminal, settle the run.
//!
//! Minimal admission only: concurrency groups / fairness / priority are deferred
//! to Slice 4 (ADR-0011). The whole thing is crash-safe by construction — every
//! step reads durable state and every transition is guarded by optimistic
//! concurrency, so a restart re-drives without duplicating work.

mod admit;
mod advance;
mod cancel;
pub mod depot_wait;
mod gate_wait;
mod gates;
mod launch;
mod reach_condition;
mod replace;
mod rerun;
mod run_status;
mod services;
mod steps;
mod teardown;

pub use self::cancel::cancel_run_request;
pub use self::gate_wait::{
    current_gate_wait, is_waiting_gate, wait_began_at, waiting_gates, CurrentGateWait,
    GateWaitState,
};
pub use self::gates::{
    approvable_gate_wait, environment_approval_met, gate_approvers, gate_released_at,
    note_plugin_gate, record_gate_approval, record_gate_approval_again, reject_gate, release_gate,
    releases_plugin_gate, resolve_plugin_gate, EnvironmentApproval, GateRejection, PluginGateError,
    PluginGateVerdict, GATE_NO_LONGER_NEEDED,
};
pub use self::reach_condition::{gate_condition_decided, ConditionDecided, APPROVED_BY_CONDITION};
pub use self::rerun::{
    ask_anyway, guarded_off_need, pin_run_snapshots, plan_rerun, rearm, rerun_step,
    rerun_step_widened, retry_step, retry_step_widened, unpin_run_snapshots, ExpiredInput,
    PlanReason, PlannedStep, RearmKind, RearmRequest, Rearmed, RerunPlan,
};
use self::run_status::{commit_run_transition, fail_run_creation_as};
pub use self::run_status::{fail_run_creation, run_status_post_key};
pub use self::services::ending_outbox_message;

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::lease::LeaderTerm;
use crate::ports::{ExecHandle, ExecState, FailureClass, StepLaunch, SCHEDULER_LEASE};
use crate::{
    ports::WorkspaceSnapshots, Attempt, AttemptFrontier, AttemptId, AttemptOutcome, AttemptStamp,
    Clock, ConcurrencyPolicy, Db, DbError, DelegationTrail, EventKind, EventPayload, ExecError,
    Executor, FailureKind, GateCondition, GateReach, GateResolution, InterventionWrite,
    OutboxMessage, RunGuard, RunId, RunIntervention, RunStatus, StepChange, StepId, StepRun,
    StepSpec, StepStatus, Timestamp, TransitionError, EVENT_VERSION,
};

/// The allowed failures among `steps` with what each consumed,
/// for [`crate::consumed_steps`] and the input functions built on it.
pub(crate) async fn pass_through(
    db: &dyn Db,
    run: &RunId,
    steps: &[StepRun],
) -> Result<crate::PassThrough, DbError> {
    let mut through = crate::PassThrough::default();
    for s in steps.iter().filter(|s| s.is_allowed_failure()) {
        let inputs = db.step_inputs(run, &s.step).await?;
        through.insert(s.step.clone(), &s.needs, inputs.as_deref());
    }
    Ok(through)
}

/// The bounded auto-retry budget for **never-started infra** failures
/// (ADR-0047): the step's main process never ran, so no side effect is
/// possible and retrying needs no author assertion. An author's `retry:` can
/// only widen this, never narrow it.
const NEVER_STARTED_AUTO_ATTEMPTS: u32 = 3;

/// How many *failed* deliveries an outbox message may accumulate before it is
/// dead-lettered (ADR-0047 poison handling). Benign redeliveries of in-flight
/// work (a Running step re-polled each tick) never count — only processing
/// errors do — so this only trips on a permanently-failing message.
pub const MAX_DELIVERY_ATTEMPTS: u32 = 10;

/// How many failed tries in a row, the refused one included, a launch gets
/// when it is refused ([`LaunchHold::refused`]): about two minutes at the
/// default outbox window of 30 s. A trust rule or a secret changed just before
/// the Run can take that long to apply. The tries that failed for another
/// reason count too, so a refusal that comes after four of them is final.
///
/// [`LaunchHold::refused`]: crate::LaunchHold::refused
pub const REFUSED_LAUNCH_TRIES: u32 = 5;

/// How long a shared service's teardown keeps its address for a Step of
/// the Run that may still run, counted from when the Run ended (its
/// teardown intent's `at`), before the teardown is abandoned: the longest
/// termination grace the k8s executor gives a step Pod (600 s, a Step with
/// a workspace) and 5 minutes more. A held teardown is a normal wait, not
/// a failed delivery, so [`MAX_DELIVERY_ATTEMPTS`] does not bound it
/// (git-bug 4f40f09).
pub const SERVICE_HOLD_LIMIT_MS: i64 = (600 + 5 * 60) * 1000;

/// How long a services teardown keeps retrying a shared service with no
/// handle recorded, by the handle the backend derives, counted from when
/// the Run ended: a launch that read the Run live may still be creating the
/// unit, or have created it and failed to record its handle (a database
/// error, a lost leader term), and the Run gets no later pass of its own
/// (git-bug 7f46a1a).
pub const UNRECORDED_HANDLE_WAIT_MS: i64 = 90 * 1000;

/// How long past a step's `timeout:` the engine waits before it stops the step
/// itself (ADR-0047). The local backend's kill-timer fires at the timeout, and
/// the slack keeps the two from racing. On Kubernetes the engine is what
/// enforces `timeout:`: the Pod's `activeDeadlineSeconds` is the timeout plus
/// [`PROVISIONING_DEADLINE_SECS`], counted from the Pod's start, so the kubelet
/// ends the step itself only when no control plane did.
const TIMEOUT_BACKSTOP_GRACE_MS: i64 = 60_000;

/// How long an attempt may take, from its claim, to get its step process
/// running (git-bug cfb5edb): the wait for a node, the image pull and the
/// workspace fetch. A step's `timeout:` is measured from when the process
/// was first seen running, so waiting for infrastructure does not use it up;
/// an attempt that never gets there fails as never started (bounded
/// auto-retry), not as a `Timeout`. The k8s executor adds the same number to
/// the Pod's `activeDeadlineSeconds`, because one Pod deadline cannot be
/// split into the two. One constant, read by both, so the two cannot drift.
pub const PROVISIONING_DEADLINE_SECS: u32 = 30 * 60;

/// Outbox `kind` for "launch this step".
pub const LAUNCH_STEP: &str = "launch_step";

/// Outbox `kind` for "this run changed status" — the notification a forge-status
/// drainer consumes to post commit statuses/checks back (ADR-0010, 0013). A
/// Rerun and a Retry write one too, with the claim on the commit status name.
/// The payload is `{ "to": <RunStatus>, "generation": <u64> }`; the key is
/// unique per (run, generation, state), or per intervention for a claim, so
/// the same transition enqueues exactly one post.
pub const RUN_STATUS_CHANGED: &str = "run_status_changed";

/// Outbox `kind` for "this run finished": written in the same commit as a
/// Run's move to `Succeeded` or `Failed` (from a status it ran in), so
/// another Pipeline's `on: upstream:` can start from it (git-bug 149b4db).
/// The payload is `{ "to": <RunStatus>, "generation": <u64> }`; the key is
/// unique per (run, generation, state), so a Rerun that finishes again is a
/// new message and a replay of the same transition is not.
pub const RUN_FINISHED: &str = "run_finished";

/// Outbox message kind: tear down a cancelled Run's **shared services**
/// (ADR-0058) — Run-scoped units that are not steps, so no Attempt names
/// them. Written by the Run's own `→ Cancelled` commit ([`cancel_run_request`],
/// [`Scheduler::cancel_run`]); the driver (which owns the executor)
/// processes it — API replicas never touch the cluster. It **never touches a
/// step's unit**: every in-flight Attempt a cancel stops is named by its own
/// [`CANCEL_ATTEMPT`] (red team R2-E1: a Run-scoped intent that tore down
/// "every step's latest attempt" at drain time killed a rerun's live `a2`).
pub const CANCEL_RUN: &str = "cancel_run";

/// Outbox message kind: tear down a cancelled Run's shared services
/// (ADR-0058), written by the Run's `→ Cancelled` commit. It used to be a
/// [`CANCEL_RUN`] row; it has its own kind because, during a rolling
/// upgrade, replicas older than the attempt-scoped cancel claim every
/// `cancel_run` row and tear down each Step's latest attempt, which after a
/// rerun is the rerun's live one (git-bug aaa559c). They never claim this
/// kind. The payload keeps its `services` field so one drain body serves
/// both kinds: `cancel_run` rows written before this kind existed are still
/// drained. That `cancel_run` claim can go once no binary older than this
/// one runs and no such row is pending.
pub const CANCEL_SERVICES: &str = "cancel_services";

/// Outbox message kind: tear down the units of named Attempts a cancel
/// stopped (ADR-0054). Each step's `→ Cancelled` commit writes one naming
/// exactly the in-flight Attempt it stamped `Cancelled`, keyed by that
/// Attempt (`cancel:{run}:{step}/{attempt}`), so a cancel that spans several
/// commits, a cancel after a rerun, and a cancel by an old binary each write
/// their own and none can be retired by, or retire, another's (red team
/// R2-E1/E2b/E3/E8). Also written for an Attempt whose unit was created after
/// it stopped being wanted (red team A2). Payload: [`AttemptTeardown`].
pub const CANCEL_ATTEMPT: &str = "cancel_attempt";

/// Outbox message kind: tear down the Pods of in-flight steps a Rerun just
/// superseded (ADR-0056 amendment). [`rerun_step`] re-arms an in-flight
/// descendant Running→Pending; its old attempt is now *superseded*, and its
/// input is being replaced, so it can never honestly finish — without this its
/// Pod runs on as an orphan (fencing keeps the late verdict harmless, but the
/// compute is wasted). Like [`CANCEL_ATTEMPT`] it is **scoped to named
/// (step, attempt) handles** — the run itself stays alive. Processed by the
/// driver (which owns the executor). Payload: [`AttemptTeardown`].
pub const SUPERSEDE_TEARDOWN: &str = "supersede_teardown";

/// The teardowns of step Pods: while one of a Run is pending, a Pod of the
/// Run may still run. An ended Run that queued for its concurrency group
/// keeps the group's slot that long
/// ([`AdmissionStore::acquire_slot`](crate::stores::AdmissionStore::acquire_slot)).
/// Not its shared services' ([`CANCEL_SERVICES`]): a service deploys nothing,
/// and its address is kept only while a step Pod that uses it runs.
pub const STEP_TEARDOWNS: [&str; 2] = [CANCEL_ATTEMPT, SUPERSEDE_TEARDOWN];

/// Payload of an attempt-scoped teardown ([`CANCEL_ATTEMPT`],
/// [`SUPERSEDE_TEARDOWN`]): the specific attempts whose units to tear down.
/// The drain tears down exactly these — never whatever a step's latest
/// attempt happens to be when it runs.
#[derive(Debug, Serialize, Deserialize)]
pub struct AttemptTeardown {
    pub attempts: Vec<TeardownAttempt>,
}

/// One attempt whose unit the driver should tear down.
#[derive(Debug, Serialize, Deserialize)]
pub struct TeardownAttempt {
    pub step: String,
    pub attempt: String,
}

/// The idempotency key of an attempt's [`LAUNCH_STEP`] intent.
fn launch_key(run: &RunId, step: &StepId, attempt: &AttemptId) -> String {
    format!("launch:{}/{}/{}", run.0, step.0, attempt.0)
}

/// The payload of a [`LAUNCH_STEP`] outbox message — the step's fence.
#[derive(Debug, Serialize, Deserialize)]
struct LaunchIntent {
    run: String,
    step: String,
    attempt: String,
}

/// Errors from a scheduler cycle.
#[derive(Debug, thiserror::Error)]
pub enum SchedulerError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Exec(#[from] ExecError),
    /// [`Executor::launch`](crate::Executor::launch) failed, and the launch is
    /// tried again.
    #[error(transparent)]
    Launch(ExecError),
    #[error(transparent)]
    Transition(#[from] TransitionError),
    #[error("run {0:?} not found")]
    RunNotFound(RunId),
    #[error("no durable spec for step {0:?}")]
    MissingSpec(StepId),
    #[error("malformed outbox payload: {0}")]
    BadPayload(String),
    /// A cancel planned again [`REPLAN_LIMIT`] times and every commit found
    /// the Run changed since its reads. Nothing was written. Mapped to 409.
    #[error("the Run changed while it was being cancelled; try again")]
    Contended(RunId),
}

/// How many times a Rerun, a Retry, a cancel or a Run ending with its Steps
/// plans again after its commit found the Run changed since its reads
/// (git-bug 05a9dc5). Each conflict is another writer's commit landing in
/// between, so a bound of 8 is reached only under a storm of them.
const REPLAN_LIMIT: usize = 8;

/// Errors from a restart/retry request.
#[derive(Debug, thiserror::Error)]
pub enum RerunError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("no such step {0:?} in run")]
    StepNotFound(StepId),
    /// Rerun/retry rejected: a prerequisite FAILED (ADR-0056 amendment), so the
    /// pipeline has a real upstream failure — rerun/retry that, not this. A
    /// Succeeded or Skipped prerequisite does not block.
    #[error(
        "cannot rerun/retry {step:?}: prerequisite {blocker:?} has not succeeded or been skipped"
    )]
    DependencyNotSatisfied { step: StepId, blocker: StepId },
    /// Retry rejected: retry is for **Failed** steps only (ADR-0056 amendment).
    /// A non-failed step is reran (a Take fork), not retried.
    #[error("cannot retry {step:?}: not a failed step (is {status:?})")]
    NotFailed { step: StepId, status: StepStatus },
    /// Gate approval rejected: the target step exists but is not a `manual`
    /// gate (a timer/external gate, or a plain step). Distinct from
    /// [`StepNotFound`](RerunError::StepNotFound) so the API returns 409 rather
    /// than conflating it with an unknown step (404).
    #[error("step {0:?} is not a manual gate")]
    NotAManualGate(StepId),
    /// Gate approval rejected: the manual gate is not currently awaiting
    /// approval — it was skipped (upstream failed), cancelled, failed, or is
    /// already released. A terminal gate cannot be reopened, so recording an
    /// approval would only forge a phantom `GateApproved` audit fact. Mapped to
    /// 409.
    #[error("gate {step:?} is not awaiting approval (is {status:?})")]
    GateNotPending { step: StepId, status: StepStatus },
    /// Gate approval, release or reject refused: the gate is `Pending` but not
    /// yet **reached** — a need has not Succeeded, so no wait is open to act
    /// on. Releasing it early would run its dependents before (or beside) the
    /// work it guards. Mapped to 409.
    #[error("gate {step:?} is not reached yet: a step it needs has not succeeded")]
    GateNotReached { step: StepId },
    /// Gate reject refused: the step is not a `manual`, `timer` or `external`
    /// gate. Mapped to 409.
    #[error("step {0:?} is not a gate that can be rejected")]
    NotARejectableGate(StepId),
    /// Gate approval, release or reject refused: the request names wait
    /// `wait`, and the gate is no longer waiting on it (a Rerun or a retry
    /// closed it, and the gate waits again, or will). A decision is about
    /// one wait, so it never moves the next one. Mapped to 409.
    #[error("gate {step:?} is no longer waiting on `{}`: read the Run again", .wait.0)]
    StaleWait { step: StepId, wait: AttemptId },
    /// Rerun, retry or a gate action refused: the run's creation never
    /// finished ([`RunCreationStore::run_creation_unfinished`]) — it failed partway, or is
    /// still being written. Its step set may be partial, and the scheduler
    /// never picks it up, so a reopened run would sit `Running` for good.
    /// Mapped to 409.
    ///
    /// [`RunCreationStore::run_creation_unfinished`]: crate::stores::RunCreationStore::run_creation_unfinished
    #[error("this Run's creation failed; start a new Run")]
    CreationUnfinished,
    /// Rerun, retry or a gate action refused: a redelivery of the webhook
    /// delivery that began this Run replaced it with the named Run, because
    /// its creation never finished (ADR-0083 §4). Mapped to 409.
    #[error("this Run's creation did not finish and Run {} replaced it", .0 .0)]
    Replaced(RunId),
    /// Rerun refused (ADR 0093): the Step is guarded off, skipped by its
    /// own `when:` when the Run was created, and stays Skipped for the whole
    /// Run. A Rerun does not evaluate `when:` again, so it would run a Step
    /// the Run's Event rules out. Mapped to 409.
    #[error(
        "`{}` is guarded off by its `when:` for this Run's Event; start a new Run to run it",
        .0 .0
    )]
    GuardedOff(StepId),
    /// Rerun refused (ADR 0093): the Step was skipped because it needs,
    /// directly or through other Steps, `guarded_off`, a guarded-off Step.
    /// That Step stays Skipped for the whole Run, so this one can never run
    /// in it. Mapped to 409.
    #[error(
        "`{}` needs `{}`, which is guarded off for this Run",
        .step.0,
        .guarded_off.0
    )]
    BehindGuardedOff { step: StepId, guarded_off: StepId },
    /// Rerun or Retry refused (ADR-0094 §7): the Step is behind `skipped`, a
    /// Step Skipped by condition, directly or through other Steps. It would
    /// be skipped again, and still count as an intervention and a new Take.
    /// A Rerun of `skipped`, or of a Step upstream of it, decides its
    /// condition again. Mapped to 409.
    #[error(
        "`{}` is behind `{}`, which was skipped by its `skip_when`; rerun `{}` or a step \
         before it to decide it again",
        .step.0,
        .skipped.0,
        .skipped.0
    )]
    BehindSkippedByCondition { step: StepId, skipped: StepId },
    /// Ask anyway refused (ADR-0094 §7): the Step is not a `manual` gate.
    /// Only a `manual` gate asks a person; a timer, external or plugin gate
    /// would pass with no one asked, and a container Step skipped by its
    /// condition is rerun from a Step before it. Mapped to 409.
    #[error(
        "`{}` is not a manual gate; only a manual gate can ask a person, so only a manual gate \
         skipped by its `skip_when` can be asked anyway",
        .0 .0
    )]
    AskAnywayNotManual(StepId),
    /// Ask anyway refused (ADR-0094 §7): the gate is not Skipped by
    /// condition now. Mapped to 409.
    #[error("gate `{}` was not skipped by its `skip_when`; there is nothing to ask anyway", .0 .0)]
    NotSkippedByCondition(StepId),
    /// Rerun, Retry, ask anyway or their preview refused (ADR 0096 §7): the
    /// file the Run took for its file input `param` is no longer stored, so
    /// a Step would run without it. A Rerun reuses the Run's own file and
    /// never asks for another. Mapped to 409.
    #[error("the file has expired; start a new Run")]
    FileExpired { param: String },
    /// Retry refused: the Run ended and tore down its shared services, and
    /// `step`, which the Retry would run again, uses `services`. A Retry
    /// stays in its Take, whose services are gone, so `step` would wait for
    /// them for good. A Rerun starts a new Take with new services. Mapped
    /// to 409.
    #[error(
        "cannot retry: step {step:?} uses shared service(s) {services:?}, which were torn \
         down when the Run ended; rerun the step instead"
    )]
    ServicesTornDown { step: StepId, services: Vec<String> },
    /// Rerun or Retry refused: it planned again [`REPLAN_LIMIT`] times and
    /// every commit found the Run changed since its reads (another Rerun, a
    /// cancel, a settle). Nothing was written. Mapped to 409.
    #[error("the Run changed while rerunning; try again")]
    Contended,
    /// Rerun, Retry or ask anyway refused: the request names the
    /// intervention count the caller read the Run at
    /// ([`RearmRequest::unchanged_since`]), and the Run has another one now.
    /// Nothing was written. Mapped to 412.
    #[error(
        "the Run was changed since it was read (a Rerun, a Retry, a cancel or another \
         intervention); read it again"
    )]
    ChangedSinceRead,
}

/// Configuration knobs (sane slice-1 defaults via [`Scheduler::new`]).
#[derive(Clone)]
struct Config {
    lease_ttl_ms: i64,
    outbox_batch: u32,
    outbox_visibility_ms: i64,
    /// How soon a launch intent whose poll said [`ExecState::Settling`] is
    /// polled again (GH 287): this replica shortens its own claim to it,
    /// instead of holding it for `outbox_visibility_ms`. Default 1 s.
    settling_repoll_ms: i64,
    /// Max `Running` runs per project (fairness, ADR-0011). `None`, the
    /// default, is no cap (`SCARAB_PROJECT_RUN_CAP`).
    project_run_cap: Option<u32>,
    /// Max in-flight runs globally (backpressure). Default unbounded.
    global_run_cap: u32,
    /// Whether the server takes the results a step writes. False on k8s
    /// with no results egress, where a step that declares results fails
    /// naming that config (flow audit 0.14.0 L3). Default true.
    collects_results: bool,
    /// The global default step deadline (ADR-0047), used when a step declares
    /// no `timeout:`. Default 1h — mandatory, so a hung Pod can never wedge a
    /// run forever.
    default_step_timeout_ms: i64,
    /// How long a shared service (ADR-0058) may stay `starting` before the
    /// scheduler fails it (and its opt-in steps) fail-closed. Default 5 min.
    service_ready_timeout_ms: i64,
    /// How long one run's per-run tick work may fail *continuously* before the
    /// run is dead-lettered (ADR-0059). Default 5 min — long enough that a db
    /// blip or a since-fixed control-plane bug self-heals on a later tick,
    /// short enough that a poison run does not hot-loop forever.
    tick_failure_deadline_ms: i64,
    /// How long after its creation began a run may stay mid-creation before
    /// the leader ends it `Failed` (git-bug ccbf7fe). Default 10 min: run
    /// creation is a handful of db writes, so a run this old is not being
    /// written by any live request — the server that began it stopped.
    unfinished_creation_bound_ms: i64,
    /// How long a step may wait for an unavailable Data Depot, from its
    /// first failure on it, before the next one fails it (GH 298,
    /// [`depot_wait`](crate::scheduler::depot_wait)). `0` turns the wait off. Default 30 min
    /// (`SCARAB_DEPOT_OUTAGE_WAIT_SECS`).
    depot_outage_wait_ms: i64,
}

/// The most launch keys an [`AttemptWakes`] holds between two reconciles.
/// Past it a wake is dropped, and its attempt is polled when its claim
/// lapses, as without wakes.
const ATTEMPT_WAKES_CAP: usize = 4_096;

/// The attempts whose unit changed since the last reconcile (GH 287), as
/// reported by an executor's watch: on k8s, a step Pod whose step container
/// exited, whose phase ended, or that was deleted. Per process, like
/// [`Supervision`]; thread one set into every cycle with
/// [`with_attempt_wakes`](Scheduler::with_attempt_wakes).
///
/// A wake only records the attempt. [`reconcile`](Scheduler::reconcile)
/// reads the set **at its start** and makes this replica's own claims on
/// those attempts' launch intents claimable now. Nothing else may shorten a
/// claim: at the start of `reconcile`, the one sequential driver task of
/// this process drives none of its claims, so no poll (or drain) of this
/// replica is in flight on them. Shortening a claim from the watch itself
/// would let another replica start a second drain of a Pod this one is
/// draining (git-bug 068cc0b).
///
/// Losing every wake changes nothing but latency: each claim lapses after
/// its window, as before.
///
/// Work dropped mid-poll (the converged driver cut a stalled cycle off, or a
/// claim renewal failed) leaves its claim to lapse. [`work_dropped`] makes
/// the next [`take`] withhold every wake for one claim window, so no wake
/// frees that claim for another replica while the dropped poll's in-Pod
/// helper may still be running. Wakes that arrive meanwhile are kept.
///
/// [`work_dropped`]: AttemptWakes::work_dropped
/// [`take`]: AttemptWakes::take
#[derive(Clone, Default)]
pub struct AttemptWakes(std::sync::Arc<std::sync::Mutex<WakeState>>);

#[derive(Default)]
struct WakeState {
    keys: std::collections::BTreeSet<String>,
    /// Work was dropped since the last `take`; its window starts there.
    dropped: bool,
    /// No wake is handed out before this time (clock milliseconds).
    withheld_until: i64,
}

impl AttemptWakes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `attempt` of `step` in `run` changed. Dropped when the
    /// set already holds [`ATTEMPT_WAKES_CAP`] attempts.
    pub fn wake(&self, run: &RunId, step: &StepId, attempt: &AttemptId) {
        let mut state = self.0.lock().expect("attempt wakes poisoned");
        if state.keys.len() < ATTEMPT_WAKES_CAP {
            state.keys.insert(launch_key(run, step, attempt));
        }
    }

    /// Record that a poll was dropped before it finished. The converged
    /// driver calls it when it cuts off a stalled cycle.
    pub fn work_dropped(&self) {
        self.0.lock().expect("attempt wakes poisoned").dropped = true;
    }

    /// The launch keys woken since the last call, removed from the set;
    /// none while a dropped poll's `window_ms` has not passed at `now_ms`.
    fn take(&self, now_ms: i64, window_ms: i64) -> Vec<String> {
        let mut state = self.0.lock().expect("attempt wakes poisoned");
        if std::mem::take(&mut state.dropped) {
            state.withheld_until = now_ms.saturating_add(window_ms.max(0));
        }
        if now_ms < state.withheld_until {
            return Vec::new();
        }
        std::mem::take(&mut state.keys).into_iter().collect()
    }
}

/// The reason a run left mid-creation by a stopped server is failed with.
pub const UNFINISHED_CREATION_REASON: &str = "the server stopped while creating this Run";

/// One control-plane instance's supervision memory (ADR-0056): the attempts
/// (keyed `{run}:{step}:{attempt}`) this PROCESS has launched or polled.
/// Deliberately in-memory — a stored launch handle first polled by an
/// instance that isn't tracking it means a control plane died and this one
/// adopted the attempt, which emits `AttemptReadopted`. Routine lease-expiry
/// re-polls by the same instance stay silent; N crashes emit N events, each a
/// real recovery.
///
/// The [`Scheduler`] borrows ports per cycle and is often constructed fresh
/// each tick, so a long-lived driver MUST create one `Supervision` at boot
/// and thread it into every cycle via
/// [`with_supervision`](Scheduler::with_supervision) — a per-cycle set would
/// make every routine re-poll look like an adoption.
#[derive(Clone, Default)]
pub struct Supervision(std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

impl Supervision {
    pub fn new() -> Self {
        Self::default()
    }

    /// Track `key`; returns `true` if this instance had never seen it.
    fn first_contact(&self, key: String) -> bool {
        self.0.lock().expect("supervision set poisoned").insert(key)
    }
}

/// What the scheduler reports each time it asks for its lease (git-bug
/// afa9f07): how many times it has asked, and whether this replica held the
/// lease the last time. A leader asks for each Run's leader legs, so the
/// count keeps moving while the scheduler works, slow or not, and stops
/// when it is stuck. Holds no time: the driver reads it against its own
/// clock.
#[derive(Debug, Default)]
pub struct LeaderPulse {
    asks: std::sync::atomic::AtomicU64,
    held: std::sync::atomic::AtomicBool,
}

impl LeaderPulse {
    /// Record one ask for the lease, and whether it was held.
    pub fn record(&self, held: bool) {
        self.held.store(held, std::sync::atomic::Ordering::Relaxed);
        self.asks.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many times the lease has been asked for.
    pub fn asks(&self) -> u64 {
        self.asks.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether this replica held the lease the last time it asked.
    pub fn held(&self) -> bool {
        self.held.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// One control-plane instance's per-run **tick health** (ADR-0059): for each
/// run whose per-run tick work is currently failing, when this PROCESS first
/// saw it fail. Drives the bound that turns a persistently poisoned run into an
/// explicit dead-letter instead of an unbounded hot-loop (CONTEXT §7.1:
/// forward progress **or** explicit dead-letter).
///
/// Deliberately in-memory and per-replica, like [`Supervision`] — ADR-0059's
/// Consequences floated a *durable* signal, and this deviates on purpose. A
/// durable marker only pays off if a matching "recovered" marker is written on
/// the healthy path too; skip that and a stale marker from an old, long-since-
/// healed episode makes the *next* single blip look like a deadline-exceeding
/// streak, dead-lettering a healthy run. Writing the recovery marker instead
/// puts an append on every clean tick of every run. In-memory has the opposite,
/// benign failure mode: a restart or failover resets the streak, so a poison
/// run dead-letters *later* than the deadline (never sooner) — and a control
/// plane that restarts faster than the deadline is itself the louder problem.
///
/// Same threading caveat as [`Supervision`]: the [`Scheduler`] is often built
/// fresh each tick, so a long-lived driver MUST create one of these at boot and
/// pass it in via [`with_tick_health`](Scheduler::with_tick_health). A
/// per-cycle map would make every failure look like the first one, and the
/// bound would never be reached.
///
/// It also remembers what this process last wrote of each run's Check lanes,
/// so a tick that changes no lane writes nothing. That memory saves writes and
/// decides nothing: after a restart, or on another replica, the messages are
/// written once more, and their keys make that add no row.
#[derive(Clone, Default)]
pub struct TickHealth {
    failing: std::sync::Arc<std::sync::Mutex<HashMap<RunId, Timestamp>>>,
    lanes_told: std::sync::Arc<std::sync::Mutex<HashMap<RunId, LanesTold>>>,
}

/// The Check lanes of a run as a process last wrote them to the outbox. The
/// round is part of it, because a Rerun can leave every verdict as it was and
/// the forge must still be told in the new round.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LanesTold {
    generation: u64,
    rearm_seq: u64,
    verdicts: Vec<(String, crate::LaneVerdict)>,
}

impl TickHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a failure at `now`; returns when the CURRENT consecutive failure
    /// streak started (`now` itself if this is the first failure).
    fn failing_since(&self, run: &RunId, now: Timestamp) -> Timestamp {
        *self
            .failing
            .lock()
            .expect("tick health map poisoned")
            .entry(run.clone())
            .or_insert(now)
    }

    /// End `run`'s failure streak — a clean per-run tick, or the run is gone.
    fn healthy(&self, run: &RunId) {
        self.failing
            .lock()
            .expect("tick health map poisoned")
            .remove(run);
    }

    /// Whether `lanes` is what this process last wrote of `run`'s lanes.
    fn told_lanes(&self, run: &RunId, lanes: &LanesTold) -> bool {
        self.lanes_told
            .lock()
            .expect("lanes told map poisoned")
            .get(run)
            == Some(lanes)
    }

    /// Remember that every message of `lanes` was written.
    fn record_lanes(&self, run: &RunId, lanes: LanesTold) {
        self.lanes_told
            .lock()
            .expect("lanes told map poisoned")
            .insert(run.clone(), lanes);
    }

    /// Forget runs that are no longer active, so neither map can grow for the
    /// life of the process.
    fn retain_active(&self, active: &[RunId]) {
        let live: std::collections::HashSet<&RunId> = active.iter().collect();
        self.failing
            .lock()
            .expect("tick health map poisoned")
            .retain(|run, _| live.contains(run));
        self.lanes_told
            .lock()
            .expect("lanes told map poisoned")
            .retain(|run, _| live.contains(run));
    }
}

/// The durable scheduler. Borrows the ports for the duration of a cycle.
pub struct Scheduler<'a> {
    db: &'a dyn Db,
    clock: &'a dyn Clock,
    executor: &'a dyn Executor,
    /// The snapshot oracle (ADR-0061 s5 / ADR-0065 s1), when the deployment
    /// has one: the launch path resolves cache-key files to their blob hashes
    /// through it. `None` (the local executor) disables the cache — correct
    /// there, because there are no snapshots to key on.
    snapshots: Option<&'a dyn WorkspaceSnapshots>,
    owner: String,
    cfg: Config,
    /// See [`Supervision`]. Defaults to a fresh set (fine when the Scheduler
    /// value itself lives as long as the process, as in tests); a per-cycle
    /// caller must inject the process-lifetime one.
    supervised: Supervision,
    /// See [`TickHealth`] — same per-process threading rule as `supervised`.
    health: TickHealth,
    /// See [`AttemptWakes`] — same per-process threading rule as `supervised`.
    wakes: AttemptWakes,
    /// The lease term this scheduler acts under, set only on the copy a
    /// leader leg runs on ([`as_leader`](Self::as_leader), git-bug
    /// aaf4e3e). Shared helpers pass it to the writes that fence on it, so
    /// the same helper is fenced in a leader leg and unfenced elsewhere.
    leader: Option<LeaderTerm>,
    /// Updated each time the scheduler lease is asked for (git-bug
    /// afa9f07), when the driver passes one in. See [`LeaderPulse`].
    leader_pulse: Option<std::sync::Arc<LeaderPulse>>,
}

impl<'a> Scheduler<'a> {
    pub fn new(
        db: &'a dyn Db,
        clock: &'a dyn Clock,
        executor: &'a dyn Executor,
        owner: impl Into<String>,
    ) -> Self {
        Self {
            db,
            clock,
            executor,
            snapshots: None,
            owner: owner.into(),
            supervised: Supervision::new(),
            health: TickHealth::new(),
            wakes: AttemptWakes::new(),
            leader: None,
            leader_pulse: None,
            cfg: Config {
                lease_ttl_ms: 30_000,
                outbox_batch: 16,
                outbox_visibility_ms: 30_000,
                settling_repoll_ms: 1_000,
                project_run_cap: None,
                global_run_cap: u32::MAX,
                collects_results: true,
                default_step_timeout_ms: 3_600_000,
                service_ready_timeout_ms: 300_000,
                tick_failure_deadline_ms: 300_000,
                unfinished_creation_bound_ms: crate::UNFINISHED_CREATION_BOUND_MS,
                depot_outage_wait_ms: crate::DEFAULT_DEPOT_OUTAGE_WAIT_MS,
            },
        }
    }

    /// Wire the snapshot oracle (ADR-0065 s1): enables launch-time cache-key
    /// resolution. Without it every step's cache is silently disabled — the
    /// correct degradation for deployments with no workspace CAS.
    pub fn with_snapshots(mut self, snapshots: Option<&'a dyn WorkspaceSnapshots>) -> Self {
        self.snapshots = snapshots;
        self
    }

    /// Override how long a step may wait for an unavailable Data Depot
    /// before it fails (GH 298); `0` turns the wait off.
    pub fn with_depot_outage_wait_ms(mut self, ms: i64) -> Self {
        self.cfg.depot_outage_wait_ms = ms;
        self
    }

    /// Override the shared-service readiness timeout (ADR-0058).
    pub fn with_service_ready_timeout_ms(mut self, ms: i64) -> Self {
        self.cfg.service_ready_timeout_ms = ms;
        self
    }

    /// Override the global default step deadline (ADR-0047).
    pub fn with_default_step_timeout_ms(mut self, ms: i64) -> Self {
        self.cfg.default_step_timeout_ms = ms;
        self
    }

    /// Inject the process-lifetime [`Supervision`] memory (ADR-0056). Required
    /// when the Scheduler is constructed per cycle, or adoption detection
    /// degrades into per-cycle noise.
    pub fn with_supervision(mut self, supervision: Supervision) -> Self {
        self.supervised = supervision;
        self
    }

    /// Inject the process-lifetime [`TickHealth`] map (ADR-0059). Required when
    /// the Scheduler is constructed per cycle, or every per-run failure looks
    /// like the first one and the dead-letter bound is never reached.
    pub fn with_tick_health(mut self, health: TickHealth) -> Self {
        self.health = health;
        self
    }

    /// Thread the process-lifetime [`AttemptWakes`] in.
    pub fn with_attempt_wakes(mut self, wakes: AttemptWakes) -> Self {
        self.wakes = wakes;
        self
    }

    /// Override how soon a settling launch intent is polled again (see
    /// `settling_repoll_ms`). Tests use 0: claimable at once.
    pub fn with_settling_repoll_ms(mut self, ms: i64) -> Self {
        self.cfg.settling_repoll_ms = ms;
        self
    }

    /// Record in `pulse` each time the scheduler lease is asked for, and
    /// whether this replica held it (git-bug afa9f07). The driver's
    /// liveness check reads it.
    pub fn with_leader_pulse(mut self, pulse: std::sync::Arc<LeaderPulse>) -> Self {
        self.leader_pulse = Some(pulse);
        self
    }

    /// Override how long a run's per-run tick work may fail continuously before
    /// the run dead-letters (ADR-0059).
    pub fn with_tick_failure_deadline_ms(mut self, ms: i64) -> Self {
        self.cfg.tick_failure_deadline_ms = ms;
        self
    }

    /// Override how long a run may stay mid-creation before the leader ends
    /// it `Failed` (git-bug ccbf7fe).
    pub fn with_unfinished_creation_bound_ms(mut self, ms: i64) -> Self {
        self.cfg.unfinished_creation_bound_ms = ms;
        self
    }

    /// Cap how many of one project's runs may be `Running` at once (fairness,
    /// ADR-0011); the rest wait `Pending`. Off by default.
    pub fn with_project_run_cap(mut self, cap: u32) -> Self {
        self.cfg.project_run_cap = Some(cap);
        self
    }

    /// Override the global in-flight cap (backpressure).
    pub fn with_global_run_cap(mut self, cap: u32) -> Self {
        self.cfg.global_run_cap = cap;
        self
    }

    /// Say whether the server collects the results steps write: false on
    /// k8s with no results egress. A step that declares results then fails
    /// naming the server's config instead of telling its author to write
    /// the file.
    pub fn with_results_collected(mut self, collects: bool) -> Self {
        self.cfg.collects_results = collects;
        self
    }

    /// Override the outbox claim-lease (visibility) window. Mainly for tests that
    /// want a crashed drainer's launch intent reclaimable quickly.
    pub fn with_outbox_visibility_ms(mut self, ms: i64) -> Self {
        self.cfg.outbox_visibility_ms = ms;
        self
    }

    /// Override the leadership lease TTL.
    pub fn with_lease_ttl_ms(mut self, ms: i64) -> Self {
        self.cfg.lease_ttl_ms = ms;
        self
    }

    /// One full cycle for a run: reconcile services → admit → reconcile → advance.
    pub async fn tick(&self, run: &RunId) -> Result<(), SchedulerError> {
        // Shared services (ADR-0058) are born + readiness-polled before admission
        // so the readiness gate reads fresh statuses this same tick.
        self.reconcile_services(run).await?;
        self.admit(run).await?;
        self.reconcile().await?;
        self.advance(run).await?;
        Ok(())
    }

    /// One cycle across *every* active run — the converged-driver tick. Admits
    /// each active run, reconciles the outbox globally (one pass covers all
    /// runs), then advances each. This is what the background loop calls.
    ///
    /// **Per-run fault isolation is a tick invariant** (ADR-0059): every per-run
    /// leg — reconcile-services, admit, advance — is collected-and-continued, so
    /// one poison run can never starve another run's progress. The isolated
    /// errors come back in the returned vec; the pure engine emits no logs, so
    /// the caller (the converged driver in `scarab-server`, which owns
    /// `tracing`) surfaces them. An empty vec = a fully clean tick.
    ///
    /// The outer `Result` is reserved for genuinely **tick-global** failure —
    /// `active_runs()` and the cross-run outbox passes, which are
    /// infrastructural rather than attributable to one run. Keep that split
    /// legible: `Err` = "the tick itself broke", vec = "these runs are stuck".
    ///
    /// Isolation alone would hot-loop a persistently broken run forever, so it
    /// is bounded: a run whose per-run legs fail continuously past
    /// `tick_failure_deadline_ms` is dead-lettered with a distinct diagnostic
    /// (see [`TickHealth`]), restoring "forward progress **or** explicit
    /// dead-letter" (CONTEXT §7.1) at the per-run grain.
    pub async fn tick_all(&self) -> Result<Vec<(RunId, SchedulerError)>, SchedulerError> {
        let mut isolated = self.sweep_unfinished_creations().await?;
        let runs = self.db.active_runs().await?;
        // Runs that finished (or dead-lettered) must not keep a failure streak
        // alive in the process-lifetime map.
        self.health.retain_active(&runs);
        let mut stuck: std::collections::HashSet<&RunId> = std::collections::HashSet::new();
        // Runs whose leader leg hit a fenced transaction's time bound
        // ([`DbError::FenceTimeout`]): retried next tick, and this tick is no
        // verdict on them — it neither starts nor ends a failure streak, so a
        // run that also fails for real still dead-letters on its first
        // streak's clock.
        let mut deferred: std::collections::HashSet<&RunId> = std::collections::HashSet::new();
        for run in &runs {
            // Shared services (ADR-0058) before admit, so the readiness gate sees
            // fresh statuses this tick.
            let leg = async {
                let services = self.reconcile_services_leg(run).await?;
                let admission = self.admit_leg(run).await?;
                Ok::<_, SchedulerError>(services == Leg::Deferred || admission == Leg::Deferred)
            }
            .await;
            match leg {
                Ok(true) => {
                    deferred.insert(run);
                }
                Ok(false) => {}
                Err(e) => {
                    if let Some(e) = self.isolate_run_failure(run, e).await {
                        isolated.push((run.clone(), e));
                    }
                    // Advancing a run whose admission just failed only re-hits the
                    // same fault: one isolated error per run per tick.
                    stuck.insert(run);
                }
            }
        }
        self.reconcile().await?;
        // API-requested cancellations (ADR-0054): tear down the Pods of runs
        // already durably Cancelled. After reconcile so a just-cancelled
        // step's launch intent settles this same tick.
        self.reconcile_cancellations().await?;
        // Rerun-superseded in-flight Pods (ADR-0056 amendment): tear down the
        // orphans left when rerun_step re-armed a running descendant.
        self.reconcile_supersessions().await?;
        for run in &runs {
            if stuck.contains(run) {
                continue;
            }
            match self.advance(run).await {
                // A clean pass over every per-run leg ends the failure streak;
                // a deferred leader leg was no pass.
                Ok(()) if deferred.contains(run) => {}
                Ok(()) => self.health.healthy(run),
                Err(e) => {
                    if let Some(e) = self.isolate_run_failure(run, e).await {
                        isolated.push((run.clone(), e));
                    }
                }
            }
        }
        Ok(isolated)
    }

    /// Apply ADR-0059's bound to one isolated per-run tick failure.
    ///
    /// Returns the error for the driver to log, or `None` when the run was
    /// dead-lettered instead: the run's event log says that, and the error is
    /// in the server's log only, since everyone who can view the Run reads the
    /// other. Deliberately infallible: a failure *inside* the dead-lettering is
    /// reported as this run's isolated error rather than propagated, because
    /// propagating would abort the tick for every other run — the exact stall
    /// this method exists to prevent.
    async fn isolate_run_failure(&self, run: &RunId, e: SchedulerError) -> Option<SchedulerError> {
        let now = self.clock.now().await;
        let since = self.health.failing_since(run, now);
        let failing_ms = now.0 - since.0;
        if failing_ms < self.cfg.tick_failure_deadline_ms {
            return Some(e);
        }
        let reason = format!(
            "scheduler tick failed continuously for {failing_ms}ms (bound: {}ms, ADR-0059) — \
             this run cannot be driven forward. An operator finds the error in the server's log",
            self.cfg.tick_failure_deadline_ms
        );
        tracing::error!(run = %run.0, failing_ms, error = %e,
            "a Run's scheduler tick kept failing; the Run is dead-lettered");
        match self.dead_letter_run(run, reason).await {
            // Streak closed: the run is terminal, so `retain_active` drops it
            // next tick — clear now so a same-tick straggler can't re-trip this.
            Ok(()) => {
                self.health.healthy(run);
                None
            }
            Err(dl) => Some(dl),
        }
    }

    /// End `Failed` every run left mid-creation longer than the bound
    /// (git-bug ccbf7fe). A server that stops between
    /// [`RunCreationStore::begin_run_creation`] and its finish or fail leaves the run
    /// `Pending` and out of [`RunStore::active_runs`]: nothing schedules it, and its
    /// rerun and gate actions refuse it. Leader-only, so replicas do not race
    /// on the same run; idempotent, because a failed run is no longer
    /// `Pending` and a lost CAS ([`DbError::Conflict`]) means a peer — or the
    /// creating request itself — already ended it. A failure to end one run is
    /// returned as that run's isolated error, never aborting the tick.
    ///
    /// [`RunCreationStore::begin_run_creation`]: crate::stores::RunCreationStore::begin_run_creation
    /// [`RunStore::active_runs`]: crate::stores::RunStore::active_runs
    pub async fn sweep_unfinished_creations(
        &self,
    ) -> Result<Vec<(RunId, SchedulerError)>, SchedulerError> {
        let Some(term) = self.leader_term().await? else {
            return Ok(Vec::new());
        };
        let now = self.clock.now().await;
        let cutoff = Timestamp(now.0 - self.cfg.unfinished_creation_bound_ms);
        let mut isolated = Vec::new();
        for run in self.db.unfinished_creations_before(cutoff).await? {
            let reason = UNFINISHED_CREATION_REASON.into();
            match fail_run_creation_as(self.db, Some(&term), &run, reason, now).await {
                Ok(()) | Err(DbError::Conflict) => {}
                // Deposed mid-sweep (git-bug aaf4e3e): the new leader sweeps.
                // Timed out: this leader sweeps again next tick.
                Err(DbError::NotLeader | DbError::FenceTimeout) => break,
                Err(e) => isolated.push((run, e.into())),
            }
        }
        Ok(isolated)
    }

    /// This replica's term as the scheduler leader, when it holds the lease
    /// right now. Re-leasing renews it (the term stays); a takeover of an
    /// expired lease starts a new term (git-bug aaf4e3e).
    async fn leader_term(&self) -> Result<Option<LeaderTerm>, SchedulerError> {
        let lease = self
            .db
            .lease(SCHEDULER_LEASE, &self.owner, self.cfg.lease_ttl_ms)
            .await?;
        let held = lease.held_by(SCHEDULER_LEASE, &self.owner);
        if let Some(pulse) = &self.leader_pulse {
            pulse.record(held.is_some());
        }
        Ok(held)
    }

    /// This scheduler as the leader of `term` (git-bug aaf4e3e): the copy a
    /// leader leg runs on. Its writes that a deposed leader could not safely
    /// commit late take the term and are fenced on it in their own
    /// transaction (see [`LeaderTerm`]): the claim with its Attempts and
    /// launch intents, slot acquisition, step promotion, gate-wait mints and
    /// inputs, every run transition, and shared-service rows. Its other
    /// writes are step transitions, Attempt closes and gate resolutions,
    /// each a compare-and-set on the state it read (status, Attempt
    /// frontier, intervention count, open wait), so a late commit lands only where it is still
    /// the move this leader's successor makes; and `release_slot`, which
    /// frees only the slot of an ended run that may not keep it. A refused
    /// write ends the leg ([`leader_leg`]).
    fn as_leader(&self, term: LeaderTerm) -> Scheduler<'a> {
        Scheduler {
            db: self.db,
            clock: self.clock,
            executor: self.executor,
            snapshots: self.snapshots,
            owner: self.owner.clone(),
            cfg: self.cfg.clone(),
            supervised: self.supervised.clone(),
            health: self.health.clone(),
            wakes: self.wakes.clone(),
            leader: Some(term),
            leader_pulse: self.leader_pulse.clone(),
        }
    }

    /// Move `run` `from → to` when nothing but `from` decides the move
    /// (admission, a suspend, a reopen of a suspended Run). `true` when this
    /// call moved it; `false` when a peer moved it first, nothing written.
    /// A writer that ends a Run uses [`settle_run`](Self::settle_run).
    async fn transition_run(
        &self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<bool, SchedulerError> {
        // The CAS, its journal entry and the exactly-once notification of
        // external observers (forge commit statuses) are one commit.
        let now = self.clock.now().await;
        won(
            commit_run_transition(self.db, self.leader.as_ref(), run, from, to, now, true, &[])
                .await,
        )
    }

    /// A guarded step transition and its `StepTransitioned` as one commit
    /// (git-bug 586187a). It lands only while the Run's intervention count is
    /// still `rearm_seq`, the one read with the steps that decided it. A lost
    /// CAS is benign (`Ok`, nothing written).
    async fn transition_step(
        &self,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        from: StepStatus,
        to: StepStatus,
    ) -> Result<(), SchedulerError> {
        self.transition_step_with(run, step, rearm_seq, from, to, Vec::new())
            .await
    }

    /// [`transition_step`](Self::transition_step), with `preceding` events
    /// (e.g. the reason for the transition) journaled in the same commit,
    /// before the `StepTransitioned`.
    async fn transition_step_with(
        &self,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        from: StepStatus,
        to: StepStatus,
        preceding: Vec<EventPayload>,
    ) -> Result<(), SchedulerError> {
        let now = self.clock.now().await;
        let events: Vec<EventKind> = preceding
            .into_iter()
            .chain([EventPayload::StepTransitioned {
                step: step.clone(),
                from,
                to,
            }])
            .map(|kind| event(run, kind, now))
            .collect();
        match self
            .db
            .commit_step_transition(
                run,
                step,
                from,
                to,
                AttemptFrontier::Any,
                Some(rearm_seq),
                None,
                &events,
                &[],
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(DbError::Conflict) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn append(
        &self,
        run: &RunId,
        kind: EventPayload,
        at: Timestamp,
    ) -> Result<(), SchedulerError> {
        self.db
            .append_event(&EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind,
                at,
            })
            .await?;
        Ok(())
    }
}

/// How a leader leg ended, for [`Scheduler::tick_all`]'s failure streaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leg {
    /// Ran, or found this replica is not (or no longer) the leader.
    Done,
    /// A fenced transaction hit its bound ([`DbError::FenceTimeout`]); the
    /// leg is retried next tick and this tick is no verdict on the run.
    Deferred,
}

/// End a leader leg quietly when its term was refused or its fenced
/// transaction timed out (git-bug aaf4e3e). Losing leadership is not a fault
/// of the run, and neither is a row lock held elsewhere: neither may count
/// toward the run's dead-letter bound or be logged as a tick error. Any
/// other error is the run's, and goes the usual way (ADR-0059).
fn leader_leg(r: Result<(), SchedulerError>) -> Result<Leg, SchedulerError> {
    match r {
        Ok(()) | Err(SchedulerError::Db(DbError::NotLeader)) => Ok(Leg::Done),
        Err(SchedulerError::Db(DbError::FenceTimeout)) => Ok(Leg::Deferred),
        Err(e) => Err(e),
    }
}

/// Which of two futures finished first; see [`first_of`].
enum First<L, R> {
    Left(L),
    Right(R),
}

/// Poll `left` and `right` together and return whichever finishes first,
/// dropping the other. `left` is polled first, so work that is ready wins
/// over a renewal that failed in the same wake-up. (The engine has no async
/// runtime dependency, so this is the one `select` it needs, written out.)
async fn first_of<L, R>(
    left: impl std::future::Future<Output = L>,
    right: impl std::future::Future<Output = R>,
) -> First<L, R> {
    use std::task::Poll;
    let mut left = std::pin::pin!(left);
    let mut right = std::pin::pin!(right);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(v) = left.as_mut().poll(cx) {
            return Poll::Ready(First::Left(v));
        }
        if let Poll::Ready(v) = right.as_mut().poll(cx) {
            return Poll::Ready(First::Right(v));
        }
        Poll::Pending
    })
    .await
}

/// Whether a guarded commit won: `Ok(false)` for a lost CAS, nothing
/// written.
fn won(r: Result<(), DbError>) -> Result<bool, SchedulerError> {
    match r {
        Ok(()) => Ok(true),
        Err(DbError::Conflict) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// An [`EventKind`] of this build's schema version.
fn event(run: &RunId, kind: EventPayload, at: Timestamp) -> EventKind {
    EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind,
        at,
    }
}
