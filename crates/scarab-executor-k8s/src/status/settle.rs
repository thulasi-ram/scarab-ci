//! When a finished step Pod's verdict is held back: while its results drain,
//! its workspace snapshot drains, or its artifacts are harvested.

use super::{classify_failed_pod, pod_state, unschedulable_within_grace};
use crate::drain::DEPOT_WARM_FULL_CAUSE;
use crate::names::{
    ANNOTATION_ARTIFACTS, ANNOTATION_ARTIFACT_GLOBS, ANNOTATION_WS_DRAIN_DEPOT_FULL,
    ANNOTATION_WS_ROOT, RESULTS_EGRESS_CONTAINER, STEP_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
};
use k8s_openapi::api::core::v1::Pod;
use scarab_engine::ports::{ExecState, FailureClass};

pub(crate) fn init_container_running(pod: &Pod, name: &str) -> bool {
    pod.status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == name && c.state.as_ref().is_some_and(|st| st.running.is_some()))
}

/// The step container's exit code once terminated, else `None`.
pub(crate) fn step_terminated_exit(pod: &Pod) -> Option<i32> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|t| t.exit_code)
}

/// The verdict `poll` reports for a workspace Pod whose settle leg has already
/// been driven this tick — pure, so the rule is testable without a cluster.
/// `harvesting` is whether an artifact store is wired (see `artifact_harvest_owed`).
///
/// The settle (workspace snapshot + artifact harvest) runs in the egress NATIVE
/// sidecar, which does NOT gate the Pod phase: a workspace Pod reports its
/// terminal phase the instant the step container exits, BEFORE settle has
/// patched the annotations that `output()`/`artifacts()` read. The orchestrator
/// indexes those on the terminal verdict exactly once, so reporting that verdict
/// early loses them permanently. `drive_workspace` touches `egress-done` only
/// after patching, so the sidecar still running IS "settle incomplete".
///
/// Two verdicts are withheld while their settle products are still outstanding,
/// and the shapes differ because what they owe differs:
///
/// - **Succeeded** (98ea804) owes BOTH the workspace snapshot root and the
///   artifact index. The sidecar terminating is the single signal that covers
///   both, so it is withheld for the sidecar's whole lifetime.
/// - **Failed on the step's own exit code** (a28a173) owes only the artifact
///   index — a failed step's workspace is not an output — so it is withheld
///   precisely while that harvest is still owed, and not one poll longer. Once
///   the index is on the Pod the failure is reported immediately, even if the
///   sidecar has yet to drain: a wedged sidecar must not be able to hide a
///   verdict we already know.
///
/// EVERY other verdict passes through verbatim — an infra failure, a timeout, a
/// config failure or a lost Pod must never be masked as Running — and the
/// scheduler's next poll drives settle to done, so this is deterministic rather
/// than a sleep. Withholding is bounded by the engine's step-timeout backstop.
/// A **third** rule, added by ADR-0061 part 4 (s4). See
/// [`workspace_snapshot_lost`] — the short version is that the two rules above
/// withhold `Succeeded` while the sidecar *proxy* says the settle is in flight,
/// and this one refuses `Succeeded` outright when the sidecar is gone and the
/// settle's *product* is not there.
/// What `poll` does with a workspace Pod before it execs into the egress
/// sidecar (git-bug 0440e6a, red team R2-K1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceLeg {
    /// Drive the settle (`drive_workspace`): the egress is gone (a no-op) or
    /// may still answer an exec.
    Drive,
    /// Skip it: the egress still shows `running` past the
    /// [`sidecar_reporting_ceiling_passed`] — a node that stopped reporting,
    /// where no exec into it (drain, harvest, release) can land. A failed exec
    /// there is not weather to retry: returned as Transient on every poll, it
    /// errored the launch intent to its poison ceiling and dead-lettered the
    /// Run, and kept [`settled_state`]'s own ceiling verdict unreachable.
    PastCeiling,
}

pub(crate) fn workspace_leg(pod: &Pod, now_secs: i64) -> WorkspaceLeg {
    if init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
        && sidecar_reporting_ceiling_passed(pod, now_secs)
    {
        WorkspaceLeg::PastCeiling
    } else {
        WorkspaceLeg::Drive
    }
}

/// Did the step declare artifacts of record (`artifacts:`, ADR-0052)? Read
/// off the Pod (`scarab.io/artifact-globs`, set by `build_pod`), so it
/// survives a control-plane restart.
fn declares_artifacts(pod: &Pod) -> bool {
    pod.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_ARTIFACT_GLOBS))
        .and_then(|v| serde_json::from_str::<Vec<String>>(v).ok())
        .is_some_and(|globs| !globs.is_empty())
}

/// The step's own non-zero exit, as the verdict a Pod held `Running` by a
/// sidecar that will never be reported terminating can no longer deliver
/// (git-bug 0440e6a): the kubelet keeps the phase `Running` until every
/// sidecar stopped, so without this the step waits out its timeout and
/// lands as `Timeout` — a verdict about the wrong thing.
fn frozen_step_failure(pod: &Pod) -> Option<ExecState> {
    let code = step_terminated_exit(pod).filter(|c| *c != 0)?;
    let (class, cause) = classify_failed_pod(pod, Some(code));
    Some(ExecState::Failed {
        exit_code: Some(code),
        class,
        cause,
    })
}

/// How long after the step container finished a withheld verdict is worth
/// polling again within about a second (GH 287). That is right while the
/// sidecars stop after their drain (the egress helper checks its release
/// marker every 200 ms, then the kubelet reports it). A Pod still withheld
/// this long after the step exited is waiting on something slower (a long
/// drain, a node that stopped reporting), and is polled at the claim
/// window's pace again.
const SETTLING_SOON_SECS: i64 = 120;

/// `state` as the scheduler should read it: a `Running` whose step container
/// has exited is [`ExecState::Settling`] until the sidecar reporting ceiling,
/// so the step's `timeout:` does not count the time its save takes. Every
/// other state is passed through, and so is a `Running` with no exit time or
/// past the ceiling, which the step's timeout then bounds.
pub(crate) fn settling_hint(state: ExecState, pod: &Pod, now_secs: i64) -> ExecState {
    let Some(finished) = step_terminated_finished_at(pod) else {
        return state;
    };
    if state != ExecState::Running || sidecar_reporting_ceiling_passed(pod, now_secs) {
        return state;
    }
    ExecState::Settling {
        soon: now_secs < finished.saturating_add(SETTLING_SOON_SECS),
    }
}

/// What a poll of `pod` answers while its Step waits for a turn to be saved:
/// turns come free at any time, so it is asked again soon.
pub(crate) fn waiting_for_a_turn(pod: &Pod, now_secs: i64) -> ExecState {
    match settling_hint(ExecState::Running, pod, now_secs) {
        ExecState::Settling { .. } => ExecState::Settling { soon: true },
        other => other,
    }
}

pub(crate) fn settled_state(pod: &Pod, harvesting: bool, now_secs: i64) -> ExecState {
    // The results-egress drain is owed on a workspace Pod too (ADR-0042):
    // see `results_settled_state`.
    let state = results_settled_state(pod, now_secs);
    // The workspace egress still showing `running` is "settle in flight" —
    // until the sidecar reporting ceiling (red team R3 on git-bug f02588d):
    // past it a live kubelet has SIGKILLed and reported every sidecar, so a
    // status frozen at `running` is a lost node, and the sidecar is as gone
    // as if it had been seen to terminate. Withholding on it hung the step
    // `Running` until its timeout (`Timeout`, never retried) on every
    // workspace Pod — the default path.
    let settling = init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
        && !sidecar_reporting_ceiling_passed(pod, now_secs);
    // The kubelet holds the phase `Running` until every sidecar stopped, and
    // a lost node never reports them: the step's own exit 0 is the verdict
    // to settle on once the egress is gone (the snapshot rule below decides
    // whether it can stand).
    let state = match state {
        ExecState::Running
            if !settling
                && is_workspace_pod(pod)
                && sidecar_reporting_ceiling_passed(pod, now_secs)
                && step_terminated_exit(pod) == Some(0)
                && !(results_draining(pod) && !results_drain_overdue(pod, now_secs)) =>
        {
            ExecState::Succeeded
        }
        // Its non-zero twin (git-bug 0440e6a): the step's own failure is the
        // verdict once the egress can no longer be reported.
        ExecState::Running
            if !settling
                && is_workspace_pod(pod)
                && sidecar_reporting_ceiling_passed(pod, now_secs) =>
        {
            frozen_step_failure(pod).unwrap_or(ExecState::Running)
        }
        other => other,
    };
    match state {
        ExecState::Succeeded if settling => ExecState::Running,
        // ADR-0061 part 4: an Attempt is not `Succeeded` until its Workspace
        // Snapshot is durable. The sidecar being gone is not proof that it is —
        // see `workspace_snapshot_lost`.
        ExecState::Succeeded if workspace_snapshot_lost(pod, now_secs) => ExecState::Failed {
            exit_code: None,
            // The step's process DID run, so a side effect is possible: the
            // engine's retry has to be the at-least-once kind (CONTEXT.md §2),
            // not the "safe, it never started" kind.
            class: FailureClass::Infra {
                never_started: false,
            },
            cause: Some(snapshot_lost_cause(pod)),
        },
        // The artifacts twin of the rule above (git-bug 0440e6a, red team
        // K1): the egress is gone (or past the reporting ceiling) and the
        // harvest of DECLARED artifacts never recorded its index — the
        // artifacts lived on the Pod's emptyDir and can never be harvested
        // now. Reporting `Succeeded` would index none and mark the step green
        // with its artifacts of record silently missing. Same at-least-once
        // Infra verdict. A step that declared none owes only the empty index,
        // which `artifacts()` already reads as `[]`, so it may succeed.
        ExecState::Succeeded
            if artifact_harvest_owed(pod, harvesting) && declares_artifacts(pod) =>
        {
            ExecState::Failed {
                exit_code: None,
                class: FailureClass::Infra {
                    never_started: false,
                },
                cause: Some(
                    "artifacts lost: the step exited 0 but its egress sidecar was lost \
                     before the declared artifacts were harvested — they lived on the \
                     Pod's emptyDir and can never be collected (ADR-0052)"
                        .to_string(),
                ),
            }
        }
        ExecState::Failed {
            class: FailureClass::Step,
            ..
        } if settling && artifact_harvest_owed(pod, harvesting) => ExecState::Running,
        other => other,
    }
}

/// Is the results-egress drain still in flight on this Pod? (ADR-0042; slice
/// b, judge-b23 J1.) True while the Pod's **spec** declares the
/// [`RESULTS_EGRESS_CONTAINER`] native sidecar and its status does not show it
/// terminated.
///
/// On k8s a step's named results are NOT handed back through
/// `Executor::results` (the port default, empty): the sidecar, SIGTERMed by
/// the kubelet after the step container exits, drains `/scarab/results` and
/// POSTs it to the fence-scoped ingest endpoint, which answers 202 only after
/// `Db::set_step_results` committed — and the sidecar exits 0 only after that
/// 202 (any other answer, a 200 included, is retried, and when its bounded
/// retries fail it exits non-zero). So
/// "terminated" means "committed, or the drain failed"; anything before it may
/// be a drain whose results are not in the store yet. The engine completes a
/// step's DeploymentRequests from the stored results at `Succeeded`, so
/// reporting `Succeeded` before this flips false could read them before they
/// land — under either reading of whether a native sidecar gates the Pod
/// phase.
///
/// - No sidecar declared (results egress not configured) → never draining:
///   the Pod's verdict is unchanged.
/// - Terminated, exit 0 or not → not draining. A failed drain (non-zero, or
///   SIGKILLed at the grace period) reads as results missing — a Deploy Step
///   then fails `DeploymentRequestIncomplete`, its reason naming the failed
///   delivery ([`pod_results_delivery_failure`], git-bug `0cb5895`) rather
///   than the author's results.
/// - `waiting` with a previous termination (a crash-looping sidecar the
///   kubelet will not restart once the step is done) → not draining either:
///   nothing is in flight, and withholding would only run out the clock.
/// - No status entry, or `running` → draining.
///
/// This is the *observation* only; how long it may withhold a verdict is
/// bounded by [`results_drain_overdue`] (git-bug `f02588d`), applied in
/// [`results_settled_state`].
fn results_draining(pod: &Pod) -> bool {
    let declared = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == RESULTS_EGRESS_CONTAINER);
    if !declared {
        return false;
    }
    let settled = pod
        .status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.name == RESULTS_EGRESS_CONTAINER)
        .is_some_and(|c| {
            let state = c.state.as_ref();
            state.is_some_and(|st| st.terminated.is_some())
                || (state.is_some_and(|st| st.waiting.is_some())
                    && c.last_state
                        .as_ref()
                        .is_some_and(|st| st.terminated.is_some()))
        });
    !settled
}

/// How the results-egress drain **failed** on this Pod, or `None` (ADR-0042;
/// git-bug `0cb5895`). `Some` when the Pod's spec declares the
/// [`RESULTS_EGRESS_CONTAINER`] native sidecar and its status shows it
/// terminated non-zero — its bounded POST retries gave up (exit 1), or the
/// kubelet SIGKILLed it at the termination grace (137) — either now or as its
/// previous termination while it waits (a crash-looping sidecar the kubelet
/// will not restart once the step is done). The clause names the exit code and
/// the kubelet's reason when it gave one.
///
/// Also `Some` when the drain is still unobserved-as-finished (no status, or
/// `running`) but [`results_drain_overdue`] at `now_secs` (git-bug
/// `f02588d`): the verdict was released without the sidecar's word, so a
/// missing result is an UNCONFIRMED delivery — most likely a lost node — not
/// the author's omission.
///
/// `None` for no sidecar (results egress not configured), an exit 0 (the POST
/// committed), and a drain still in flight or never observed within its bound
/// — nothing proves a failure, so the author-facing reason stands.
pub(crate) fn pod_results_delivery_failure(pod: &Pod, now_secs: i64) -> Option<String> {
    let declared = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == RESULTS_EGRESS_CONTAINER);
    if !declared {
        return None;
    }
    let status = pod
        .status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.name == RESULTS_EGRESS_CONTAINER);
    let terminated = status.and_then(|status| match status.state.as_ref() {
        Some(st) if st.terminated.is_some() => st.terminated.as_ref(),
        Some(st) if st.waiting.is_some() => status
            .last_state
            .as_ref()
            .and_then(|l| l.terminated.as_ref()),
        _ => None,
    });
    let Some(terminated) = terminated else {
        // Never seen to finish. Only the bound turns that into a reason.
        if results_draining(pod) && results_drain_overdue(pod, now_secs) {
            let bound = results_drain_bound_secs(pod);
            return Some(format!(
                "the results sidecar `{RESULTS_EGRESS_CONTAINER}` never reported \
                 terminating within {bound}s of its drain beginning (its node may be \
                 lost), so the delivery is unconfirmed"
            ));
        }
        return None;
    };
    if terminated.exit_code == 0 {
        return None;
    }
    let why = terminated
        .reason
        .as_deref()
        .filter(|r| !r.trim().is_empty())
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    Some(format!(
        "the results sidecar `{RESULTS_EGRESS_CONTAINER}` exited {}{why}",
        terminated.exit_code
    ))
}

/// The Kubernetes default `terminationGracePeriodSeconds`, used when a Pod's
/// spec does not carry one (the API server defaults it, so this is only a
/// fallback for a spec read before defaulting).
const K8S_DEFAULT_TERMINATION_GRACE_SECS: i64 = 30;

/// Slack past the termination grace before a results drain that never
/// reported finishing stops withholding the verdict (git-bug `f02588d`): the
/// kubelet's status sync lag plus a margin — mostly a margin for **clock
/// skew**, since the bound compares the control plane's wall clock with a
/// `finishedAt` stamped by the node's (review safety S1): Kubernetes does not
/// keep the two in step, and a node running behind would otherwise release a
/// healthy drain's verdict early. A drain the kubelet is alive to manage is
/// SIGKILLed at the grace and reported well inside this.
const RESULTS_DRAIN_SLACK_SECS: i64 = 300;

/// Has every native sidecar of this Pod had its chance to report terminating
/// at `now_secs`? True once the step container's `finishedAt` +
/// [`results_drain_bound_secs`] has passed: the kubelet SIGKILLs a finished
/// Pod's sidecars within its `terminationGracePeriodSeconds` and reports them
/// well inside the slack, so a sidecar still showing `running` past this
/// ceiling belongs to a node that stopped reporting (red team R3 on git-bug
/// `f02588d`). No `finishedAt`, or a broken clock (`i64::MIN`), → never.
fn sidecar_reporting_ceiling_passed(pod: &Pod, now_secs: i64) -> bool {
    step_terminated_finished_at(pod)
        .is_some_and(|finished| now_secs >= finished.saturating_add(results_drain_bound_secs(pod)))
}

/// How long after its drain could begin ([`results_drain_began_at`]) a
/// results drain may withhold the verdict: the Pod's
/// `terminationGracePeriodSeconds` (the kubelet SIGKILLs the sidecar at it)
/// plus [`RESULTS_DRAIN_SLACK_SECS`].
fn results_drain_bound_secs(pod: &Pod) -> i64 {
    let grace = pod
        .spec
        .as_ref()
        .and_then(|s| s.termination_grace_period_seconds)
        .unwrap_or(K8S_DEFAULT_TERMINATION_GRACE_SECS)
        .max(0);
    grace.saturating_add(RESULTS_DRAIN_SLACK_SECS)
}

/// Has a results drain that is still not seen to finish outlived its bound at
/// `now_secs` (unix seconds)? (git-bug `f02588d`.) True once the step
/// container's `finishedAt` + [`results_drain_bound_secs`] has passed.
///
/// A live kubelet ends the sidecar inside that bound (SIGKILL at the grace)
/// and reports it, so the only Pod still showing the drain in flight past it
/// is one whose kubelet stopped reporting — a lost node. Withholding there
/// gains nothing (no status will ever arrive) and costs the step: it would sit
/// `Running` until the engine's step timeout and fail `Timeout`, which is
/// never auto-retried, although the step exited 0 and its side effect most
/// likely landed. No `finishedAt` (the step's exit not yet reported) → no
/// bound: there is no exit to measure from, and the engine's step timeout
/// remains the backstop.
///
/// A drain whose start is unknown because a later-declared sidecar (the
/// workspace egress) never reported terminating is overdue once the
/// [`sidecar_reporting_ceiling_passed`] (red team R3): before it that
/// sidecar may still be settling; past it, its status is frozen by a lost
/// node and no start will ever be observed — "no bound" there left the
/// verdict withheld until the step timeout on every workspace Pod.
fn results_drain_overdue(pod: &Pod, now_secs: i64) -> bool {
    match results_drain_began_at(pod) {
        Some(began) => now_secs >= began.saturating_add(results_drain_bound_secs(pod)),
        None => sidecar_reporting_ceiling_passed(pod, now_secs),
    }
}

/// When the results sidecar's drain could begin (unix seconds), or `None`
/// when that is not known yet — no bound applies then (review correctness
/// F5). The kubelet stops a finished Pod's native sidecars in REVERSE
/// declaration order, and the results egress is declared FIRST: every
/// sidecar declared after it — the workspace egress, whose settle may run its
/// own long grace, and any service sidecar — stops before the results sidecar
/// is even signalled. So the drain begins at the later of the step
/// container's exit and those sidecars' terminations; measured from the
/// step's exit alone, a long workspace settle used up the results drain's
/// bound and a workspace Pod was released mid-drain.
///
/// `None` while the step's exit is unreported, or while a later-declared
/// sidecar has not terminated (or terminated without a `finishedAt`): the
/// results sidecar has not started draining, so there is nothing to bound
/// yet, and the engine's step timeout stays the backstop.
fn results_drain_began_at(pod: &Pod) -> Option<i64> {
    let mut began = step_terminated_finished_at(pod)?;
    let declared = pod.spec.as_ref()?.init_containers.as_deref().unwrap_or(&[]);
    let after_results = declared
        .iter()
        .skip_while(|c| c.name != RESULTS_EGRESS_CONTAINER)
        .skip(1)
        .filter(|c| c.restart_policy.as_deref() == Some("Always"));
    let statuses = pod
        .status
        .as_ref()
        .and_then(|s| s.init_container_statuses.as_deref())
        .unwrap_or(&[]);
    for sidecar in after_results {
        let status = statuses.iter().find(|st| st.name == sidecar.name)?;
        let terminated = match status.state.as_ref() {
            Some(st) if st.terminated.is_some() => st.terminated.as_ref(),
            Some(st) if st.waiting.is_some() => status
                .last_state
                .as_ref()
                .and_then(|l| l.terminated.as_ref()),
            _ => None,
        }?;
        began = began.max(terminated.finished_at.as_ref()?.0.as_second());
    }
    Some(began)
}

/// The step container's `finishedAt` (unix seconds), once terminated.
fn step_terminated_finished_at(pod: &Pod) -> Option<i64> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?
        .state
        .as_ref()?
        .terminated
        .as_ref()?
        .finished_at
        .as_ref()
        .map(|t| t.0.as_second())
}

/// [`pod_state`] with `Succeeded` withheld (reported `Running`) while the
/// results-egress drain is in flight ([`results_draining`]) — but only until
/// that drain is [`results_drain_overdue`] at `now_secs` (git-bug `f02588d`).
/// Past the bound the step's own exit 0 is the verdict: `Succeeded`, and a
/// result that never arrived reads as missing, its reason naming the
/// unconfirmed delivery ([`pod_results_delivery_failure`], git-bug `0cb5895`).
///
/// The bound applies to both shapes a lost node leaves behind: phase
/// `Succeeded` with the sidecar still showing `running` (or no status), and —
/// the usual one, since the kubelet holds the phase non-terminal until every
/// container including native sidecars has stopped — phase `Running` with the
/// step container terminated exit 0 and the sidecar still showing in flight.
/// The latter is promoted to `Succeeded` only past the bound and only when a
/// results sidecar is declared; every other `Running` passes through.
///
/// Every other verdict passes through verbatim — a failed or lost Pod owes no
/// results the engine would read. Pure: the scheduler's next poll re-derives
/// it from the Pod.
pub(crate) fn results_settled_state(pod: &Pod, now_secs: i64) -> ExecState {
    let draining = results_draining(pod);
    let overdue = draining && results_drain_overdue(pod, now_secs);
    match pod_state(pod) {
        // Waiting for a node an autoscaler may still bring (git-bug 1166c30).
        ExecState::Failed { .. } if unschedulable_within_grace(pod, now_secs) => ExecState::Pending,
        ExecState::Succeeded if draining && !overdue => ExecState::Running,
        ExecState::Running if overdue && step_terminated_exit(pod) == Some(0) => {
            ExecState::Succeeded
        }
        // A non-zero exit held `Running` by the overdue drain (git-bug
        // 0440e6a): its own failure is the verdict, not the step timeout.
        ExecState::Running if overdue => frozen_step_failure(pod).unwrap_or(ExecState::Running),
        other => other,
    }
}

/// Is this a Pod on the workspace flow?
///
/// Derived from the Pod's **spec** — the egress barrier container exists — rather
/// than from an annotation. Two reasons: it survives a control-plane restart with
/// no in-memory state, and it does not re-create the conflation git-bug 7f05f39
/// was about (an annotation whose *presence* meant one thing and whose
/// *emptiness* meant another).
fn is_workspace_pod(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .into_iter()
        .flatten()
        .any(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
}

/// Did this Pod's Workspace Snapshot get lost? (ADR-0061 part 4.)
///
/// True when a workspace Pod's step exited **0**, its egress sidecar is **gone**,
/// and `scarab.io/workspace-root` was never recorded. That combination means the
/// snapshot does not exist and never will: the workspace lived on the Pod's
/// `emptyDir`, the barrier that held the Pod open for the drain has been released
/// or killed, and there is nothing left to drain.
///
/// # Why this is not already covered by withholding
///
/// [`settled_state`]'s first rule withholds `Succeeded` while the sidecar is
/// running, on the reasoning that `drive_workspace` releases the sidecar only
/// *after* patching the root. That is true of the release, and it is not true of
/// every way a sidecar can die:
///
/// - the node vanishes (spot reclaim, the case ADR-0061 part 4 is written about) —
///   the kubelet stops reporting, and whatever status was last observed is what
///   `settled_state` sees;
/// - the Pod is deleted and the 600 s `terminationGracePeriodSeconds` elapses, so
///   the kubelet **SIGKILL**s a sidecar that was deliberately ignoring SIGTERM;
/// - anything else that kills the container out from under the barrier.
///
/// In each of those the sidecar has terminated without the annotation, so the
/// proxy says "settled" while the product is absent. Reporting `Succeeded` there
/// puts a claim in the durable record that the record cannot back — a step marked
/// green with no evidence, and dependents launched against a snapshot that does
/// not exist. That is the one thing this product may not do (CONTEXT.md §2), and
/// it is worth restating that the engine will not catch it downstream: on
/// `Succeeded` it records `output()` *if `Some`* and finalises the step either way
/// (`scheduler/launch.rs`, the `ExecState::Succeeded` arm).
///
/// # Why a failure and not more withholding
///
/// Withholding forever would hang the Run, and there is nothing to wait for: the
/// drain leg is gated on the sidecar being alive, so a dead sidecar means the
/// snapshot can never appear. ADR-0061 part 4 names the answer — *"missing/late
/// durability report = infrastructure failure class → retry"*. So the verdict is
/// `Infra { never_started: false }`, the attempt's budget is consumed, and a
/// bounded retry re-runs the step on (probably) another node. A step that keeps
/// losing its node keeps failing and dead-letters, which is honest.
///
/// A **failed** step is deliberately not covered: its workspace is not an output
/// (`drive_workspace` snapshots successful steps only), so there is no snapshot to
/// owe. Its *artifacts* are owed, and [`artifact_harvest_owed`] is that rule.
///
/// "Gone" includes a sidecar whose status is frozen at `running` past the
/// [`sidecar_reporting_ceiling_passed`] at `now_secs` — the lost node itself
/// (red team R3 on git-bug `f02588d`): it will never be seen to terminate.
fn workspace_snapshot_lost(pod: &Pod, now_secs: i64) -> bool {
    is_workspace_pod(pod)
        && step_terminated_exit(pod) == Some(0)
        && (!init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
            || sidecar_reporting_ceiling_passed(pod, now_secs))
        && !pod
            .metadata
            .annotations
            .as_ref()
            .is_some_and(|a| a.get(ANNOTATION_WS_ROOT).is_some_and(|v| !v.is_empty()))
}

/// The cause of a lost Workspace Snapshot. When the drain failed because the
/// Data Depot's warm tier was full (the drain leg recorded
/// [`ANNOTATION_WS_DRAIN_DEPOT_FULL`]), that is the cause, not the sidecar:
/// the kubelet stopped the sidecar at its grace period while the Depot kept
/// refusing the drain (git-bug 6daae1d). Both start "workspace snapshot
/// lost", which the chaos checker reads.
fn snapshot_lost_cause(pod: &Pod) -> String {
    let depot_full = pod
        .metadata
        .annotations
        .as_ref()
        .is_some_and(|a| a.contains_key(ANNOTATION_WS_DRAIN_DEPOT_FULL));
    if depot_full {
        format!("workspace snapshot lost: {DEPOT_WARM_FULL_CAUSE}")
    } else {
        "workspace snapshot lost: the step exited 0 but its workspace was not \
         saved before the egress sidecar died (the node was lost, or the save \
         waited or took longer than the Pod's grace period) — the emptyDir is \
         gone and the snapshot can never be produced (ADR-0061 part 4)"
            .to_string()
    }
}

/// Whether the settle leg still owes an artifact harvest for this Pod (ADR-0052)
/// — pure and derived entirely from the Pod, so it survives a control-plane
/// restart and every re-poll reaches the same verdict.
///
/// Owed for EVERY terminated step, whatever its exit code (a28a173): a failing
/// step's artifacts are evidence — often THE evidence — and the scheduler indexes
/// them off the `Failed` verdict exactly as it does off `Succeeded`.
///
/// The egress barrier must stay closed while this is true: releasing it lets the
/// Pod report its terminal phase, and the orchestrator indexes a step's artifacts
/// off that verdict exactly once (98ea804). It flips false only once the harvest
/// has recorded its index on the Pod — including the EMPTY index of a step that
/// published nothing — which is also what makes a re-harvest once-only.
pub(crate) fn artifact_harvest_owed(pod: &Pod, harvesting: bool) -> bool {
    harvesting
        && step_terminated_exit(pod).is_some()
        && !pod
            .metadata
            .annotations
            .as_ref()
            .is_some_and(|a| a.contains_key(ANNOTATION_ARTIFACTS))
}

#[cfg(test)]
mod tests {
    use super::{
        artifact_harvest_owed, is_workspace_pod, pod_results_delivery_failure,
        results_drain_bound_secs, results_draining, results_settled_state, settled_state,
        settling_hint, waiting_for_a_turn, workspace_leg, workspace_snapshot_lost, WorkspaceLeg,
        RESULTS_DRAIN_SLACK_SECS, SETTLING_SOON_SECS,
    };
    use crate::names::{
        ANNOTATION_ARTIFACTS, ANNOTATION_ARTIFACT_GLOBS, ANNOTATION_WS_DRAIN_DEPOT_FULL,
        ANNOTATION_WS_ROOT, RESULTS_EGRESS_CONTAINER, STEP_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
    };
    use crate::status::{outlived_deadline, pod_state, unix_secs};
    use crate::test_support::NOW;
    use k8s_openapi::api::core::v1::{Container, Pod, PodSpec};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
    use scarab_engine::ports::{ExecState, FailureClass};

    /// A workspace Pod, with the step container terminated at `exit`, the egress
    /// sidecar either still running or terminated, and the harvested-artifact
    /// annotation optionally recorded.
    fn settling_pod(phase: &str, exit: i32, egress_running: bool, harvested: bool) -> Pod {
        // `snapshotted: true` is the normal case for the artifact-barrier tests:
        // they are about the artifact index, and a green settle records the
        // workspace root first. The ADR-0061 part 4 tests use the raw builder to
        // say otherwise.
        settling_pod_with(phase, exit, egress_running, harvested, true)
    }

    fn settling_pod_with(
        phase: &str,
        exit: i32,
        egress_running: bool,
        harvested: bool,
        snapshotted: bool,
    ) -> Pod {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
            PodStatus,
        };
        let terminated = |name: &str, code: i32| ContainerStatus {
            name: name.into(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: code,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let egress = if egress_running {
            ContainerStatus {
                name: WORKSPACE_EGRESS_CONTAINER.into(),
                state: Some(ContainerState {
                    running: Some(ContainerStateRunning::default()),
                    ..Default::default()
                }),
                ..Default::default()
            }
        } else {
            terminated(WORKSPACE_EGRESS_CONTAINER, 0)
        };
        let mut annotations = std::collections::BTreeMap::new();
        if harvested {
            annotations.insert(
                ANNOTATION_ARTIFACTS.to_string(),
                "[{\"name\":\"dist/report.html\",\"size\":11,\
                 \"content_type\":\"text/html\",\"object_key\":\"artifacts/r/dist/report.html\"}]"
                    .to_string(),
            );
        }
        if snapshotted {
            annotations.insert(ANNOTATION_WS_ROOT.to_string(), "a".repeat(64));
        }
        Pod {
            metadata: ObjectMeta {
                name: Some("scarab-x".into()),
                annotations: (!annotations.is_empty()).then_some(annotations),
                ..Default::default()
            },
            // The SPEC matters now: `is_workspace_pod` derives "is this on the
            // workspace flow?" from the egress barrier container's presence here,
            // not from an annotation (git-bug 7f05f39).
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: STEP_CONTAINER.to_string(),
                    ..Default::default()
                }],
                init_containers: Some(vec![Container {
                    name: WORKSPACE_EGRESS_CONTAINER.to_string(),
                    restart_policy: Some("Always".to_string()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some(phase.into()),
                container_statuses: Some(vec![terminated(STEP_CONTAINER, exit)]),
                init_container_statuses: Some(vec![egress]),
                ..Default::default()
            }),
        }
    }

    /// 98ea804: the settle barrier. The artifact index is patched onto the Pod by
    /// the egress sidecar AFTER the step container exits, but the orchestrator
    /// indexes artifacts off the terminal verdict exactly once — so Succeeded must
    /// be withheld until that sidecar has terminated (the settle-complete signal),
    /// while every failure verdict the settle cannot inform passes through so
    /// infra faults are never masked.
    #[test]
    fn succeeded_is_withheld_until_the_settle_sidecar_has_finished() {
        // Step exited 0, settle still in flight -> NOT terminal yet.
        assert_eq!(
            settled_state(&settling_pod("Succeeded", 0, true, false), true, NOW),
            ExecState::Running,
            "reporting Succeeded here loses the artifact index permanently"
        );
        // Sidecar gone = settle recorded -> the real verdict.
        assert_eq!(
            settled_state(&settling_pod("Succeeded", 0, false, true), true, NOW),
            ExecState::Succeeded
        );
    }

    /// `pod` with its step container's terminated state stamped
    /// `finishedAt = at` (unix seconds).
    fn step_finished_at(mut pod: Pod, at: i64) -> Pod {
        let terminated = pod
            .status
            .as_mut()
            .and_then(|s| s.container_statuses.as_mut())
            .and_then(|cs| cs.iter_mut().find(|c| c.name == STEP_CONTAINER))
            .and_then(|c| c.state.as_mut())
            .and_then(|st| st.terminated.as_mut())
            .expect("fixture has a terminated step container");
        terminated.finished_at = Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
            k8s_openapi::jiff::Timestamp::from_second(at).expect("valid timestamp"),
        ));
        pod
    }

    /// A results-egress sidecar status in `state` (with an optional previous
    /// termination).
    fn results_status(
        state: k8s_openapi::api::core::v1::ContainerState,
        last_terminated: bool,
    ) -> k8s_openapi::api::core::v1::ContainerStatus {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus,
        };
        ContainerStatus {
            name: RESULTS_EGRESS_CONTAINER.into(),
            state: Some(state),
            last_state: last_terminated.then(|| ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code: 1,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn results_running() -> k8s_openapi::api::core::v1::ContainerState {
        k8s_openapi::api::core::v1::ContainerState {
            running: Some(Default::default()),
            ..Default::default()
        }
    }

    fn results_terminated(code: i32) -> k8s_openapi::api::core::v1::ContainerState {
        k8s_openapi::api::core::v1::ContainerState {
            terminated: Some(k8s_openapi::api::core::v1::ContainerStateTerminated {
                exit_code: code,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// `pod` with the results-egress native sidecar declared in its spec and,
    /// when `status` is `Some`, that sidecar's status appended.
    fn with_results_sidecar(
        mut pod: Pod,
        status: Option<k8s_openapi::api::core::v1::ContainerStatus>,
    ) -> Pod {
        let spec = pod.spec.get_or_insert_with(Default::default);
        spec.init_containers
            .get_or_insert_with(Vec::new)
            .push(Container {
                name: RESULTS_EGRESS_CONTAINER.to_string(),
                restart_policy: Some("Always".to_string()),
                ..Default::default()
            });
        if let Some(status) = status {
            pod.status
                .get_or_insert_with(Default::default)
                .init_container_statuses
                .get_or_insert_with(Vec::new)
                .push(status);
        }
        pod
    }

    /// A non-workspace step Pod in `phase`, its step container terminated at
    /// `exit` (no workspace egress barrier in its spec).
    fn plain_pod(phase: &str, exit: i32) -> Pod {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
        };
        Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: STEP_CONTAINER.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some(phase.into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: STEP_CONTAINER.into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: exit,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// GH 287: a withheld verdict on an exited step is `Settling`, polled
    /// again within a second only near the exit, or while it waits for a turn
    /// to be saved. A step still running, a verdict already given, and a Pod
    /// past the sidecar reporting ceiling pass through.
    #[test]
    fn an_exited_step_is_settling_until_the_ceiling() {
        let exited = step_finished_at(plain_pod("Running", 0), NOW - 5);
        assert_eq!(
            settling_hint(ExecState::Running, &exited, NOW),
            ExecState::Settling { soon: true }
        );
        assert_eq!(
            settling_hint(ExecState::Succeeded, &exited, NOW),
            ExecState::Succeeded
        );

        // A save that takes minutes is still not the step's own time.
        let mut slow = step_finished_at(plain_pod("Running", 0), NOW - SETTLING_SOON_SECS);
        slow.spec
            .get_or_insert_default()
            .termination_grace_period_seconds = Some(600);
        assert_eq!(
            settling_hint(ExecState::Running, &slow, NOW),
            ExecState::Settling { soon: false }
        );
        assert_eq!(
            waiting_for_a_turn(&slow, NOW),
            ExecState::Settling { soon: true }
        );

        let past = NOW + results_drain_bound_secs(&slow);
        assert_eq!(
            settling_hint(ExecState::Running, &slow, past),
            ExecState::Running
        );
        assert_eq!(waiting_for_a_turn(&slow, past), ExecState::Running);

        // No `finishedAt` recorded: the step has not visibly exited.
        let unstamped = plain_pod("Running", 0);
        assert_eq!(
            settling_hint(ExecState::Running, &unstamped, NOW),
            ExecState::Running
        );
    }

    /// Non-workspace Pod (the `poll` branch that used to return `pod_state`
    /// verbatim): phase `Succeeded` while the results sidecar still runs —
    /// its POST may not have committed — is `Running`; once it terminated,
    /// exit 0 or not, the real verdict. A failed drain must not hang the
    /// step: it reads as results missing (D7), not as forever-Running.
    #[test]
    fn a_plain_pod_withholds_succeeded_until_the_results_drain_finished() {
        let draining = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_running(), false)),
        );
        assert!(results_draining(&draining));
        assert_eq!(results_settled_state(&draining, NOW), ExecState::Running);

        for code in [0, 1, 137] {
            let done = with_results_sidecar(
                plain_pod("Succeeded", 0),
                Some(results_status(results_terminated(code), false)),
            );
            assert!(!results_draining(&done), "exit {code}");
            assert_eq!(
                results_settled_state(&done, NOW),
                ExecState::Succeeded,
                "exit {code}"
            );
        }

        // Declared but no status entry yet: nothing proves the drain is done.
        let unknown = with_results_sidecar(plain_pod("Succeeded", 0), None);
        assert_eq!(results_settled_state(&unknown, NOW), ExecState::Running);

        // A crash-looping sidecar the kubelet will not restart (waiting, with
        // a previous termination) has nothing in flight: no withholding.
        let waiting = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(
                k8s_openapi::api::core::v1::ContainerState {
                    waiting: Some(Default::default()),
                    ..Default::default()
                },
                true,
            )),
        );
        assert_eq!(results_settled_state(&waiting, NOW), ExecState::Succeeded);
    }

    /// git-bug 0440e6a (red team R2-K1, K1): on a lost node `poll` reaches the
    /// ceiling verdict WITHOUT an exec into the frozen egress, and that verdict
    /// never reports green while the node took owed evidence with it.
    #[test]
    fn a_lost_node_past_the_ceiling_settles_without_an_exec_and_never_green_on_lost_evidence() {
        let finished = NOW - 10_000;
        let grace = 600;
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        let past = finished + bound;
        let frozen = |exit: i32, harvested: bool, snapshotted: bool, declared: bool| {
            let mut pod = step_finished_at(
                settling_pod_with("Running", exit, true, harvested, snapshotted),
                finished,
            );
            pod.spec.as_mut().unwrap().termination_grace_period_seconds = Some(grace);
            if declared {
                pod.metadata
                    .annotations
                    .get_or_insert_with(Default::default)
                    .insert(
                        ANNOTATION_ARTIFACT_GLOBS.to_string(),
                        "[\"dist/**\"]".to_string(),
                    );
            }
            pod
        };
        let infra_lost = |state: ExecState| {
            matches!(
                state,
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: false
                    },
                    ..
                }
            )
        };

        // The leg: drive inside the ceiling and on a broken clock, skip past it.
        let pod = frozen(0, false, true, true);
        assert_eq!(workspace_leg(&pod, past - 1), WorkspaceLeg::Drive);
        assert_eq!(workspace_leg(&pod, i64::MIN), WorkspaceLeg::Drive);
        assert_eq!(workspace_leg(&pod, past), WorkspaceLeg::PastCeiling);
        let gone = step_finished_at(
            settling_pod_with("Running", 0, false, false, true),
            finished,
        );
        assert_eq!(
            workspace_leg(&gone, past),
            WorkspaceLeg::Drive,
            "an egress seen to terminate is driven (a no-op exec-wise), however late"
        );

        // A root and nothing owed: the step's exit 0 stands.
        assert_eq!(
            settled_state(&frozen(0, true, true, true), true, past),
            ExecState::Succeeded
        );
        // K1: a root, but DECLARED artifacts never harvested — the retried
        // infra failure, never a green step with its artifacts silently gone.
        assert!(infra_lost(settled_state(
            &frozen(0, false, true, true),
            true,
            past
        )));
        // Nothing declared: only the empty index was owed, which reads as [].
        assert_eq!(
            settled_state(&frozen(0, false, true, false), true, past),
            ExecState::Succeeded
        );
        // No artifact store wired: no harvest is ever owed.
        assert_eq!(
            settled_state(&frozen(0, false, true, true), false, past),
            ExecState::Succeeded
        );
        // No root: the snapshot is lost (ADR-0061 part 4).
        assert!(infra_lost(settled_state(
            &frozen(0, true, false, false),
            true,
            past
        )));

        // A non-zero exit held `Running` by the frozen egress: its own failure,
        // promptly — not a `Timeout` an hour later.
        assert!(matches!(
            settled_state(&frozen(3, false, false, true), true, past),
            ExecState::Failed {
                exit_code: Some(3),
                class: FailureClass::Step,
                ..
            }
        ));
        // Inside the ceiling it is still withheld while its harvest is owed.
        assert_eq!(
            settled_state(&frozen(3, false, false, true), true, past - 1),
            ExecState::Running
        );
    }

    /// git-bug 0440e6a, non-workspace half: a non-zero exit whose Pod phase is
    /// held `Running` by a results sidecar that never reports terminating is
    /// the step's own failure once the drain is overdue — not a `Timeout`.
    #[test]
    fn a_non_zero_exit_held_running_by_an_overdue_drain_fails_promptly() {
        let finished = NOW - 10_000;
        let held = |exit: i32| {
            step_finished_at(
                with_results_sidecar(
                    plain_pod("Running", exit),
                    Some(results_status(results_running(), false)),
                ),
                finished,
            )
        };
        assert!(matches!(
            results_settled_state(&held(2), NOW),
            ExecState::Failed {
                exit_code: Some(2),
                class: FailureClass::Step,
                ..
            }
        ));
        assert_eq!(results_settled_state(&held(0), NOW), ExecState::Succeeded);
        // Not yet overdue: withheld as before.
        assert_eq!(
            results_settled_state(&step_finished_at(held(2), NOW), NOW),
            ExecState::Running
        );
    }

    /// No results egress configured (no sidecar in the spec): the verdict is
    /// `pod_state`'s, unchanged — including a `Succeeded` with no init
    /// container statuses at all.
    #[test]
    fn a_pod_without_results_egress_is_unchanged() {
        let pod = plain_pod("Succeeded", 0);
        assert!(!results_draining(&pod));
        assert_eq!(results_settled_state(&pod, NOW), ExecState::Succeeded);
        assert_eq!(results_settled_state(&pod, NOW), pod_state(&pod));
    }

    /// git-bug 0cb5895: a results sidecar that terminated non-zero is a FAILED
    /// DELIVERY — named, with its exit code and the kubelet's reason — so the
    /// engine's DeploymentRequest-incomplete reason blames the delivery, not
    /// the author. Exit 0, no sidecar, a drain still in flight, and a sidecar
    /// never observed prove no failure: `None`, the author-facing reason
    /// stands. A crash-looping sidecar reports its previous termination.
    #[test]
    fn a_results_sidecar_that_exited_non_zero_is_a_failed_delivery() {
        let failed = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_terminated(1), false)),
        );
        assert_eq!(
            pod_results_delivery_failure(&failed, NOW).as_deref(),
            Some("the results sidecar `scarab-results-egress` exited 1")
        );

        let mut killed = results_status(results_terminated(137), false);
        if let Some(t) = killed.state.as_mut().and_then(|s| s.terminated.as_mut()) {
            t.reason = Some("Error".into());
        }
        let killed = with_results_sidecar(plain_pod("Succeeded", 0), Some(killed));
        assert_eq!(
            pod_results_delivery_failure(&killed, NOW).as_deref(),
            Some("the results sidecar `scarab-results-egress` exited 137 (Error)")
        );

        // Waiting after a previous non-zero termination (results_status's
        // last_state exits 1): the failure is that previous termination.
        let crash_looped = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(
                k8s_openapi::api::core::v1::ContainerState {
                    waiting: Some(Default::default()),
                    ..Default::default()
                },
                true,
            )),
        );
        assert_eq!(
            pod_results_delivery_failure(&crash_looped, NOW).as_deref(),
            Some("the results sidecar `scarab-results-egress` exited 1")
        );

        let delivered = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_terminated(0), false)),
        );
        assert_eq!(
            pod_results_delivery_failure(&delivered, NOW),
            None,
            "exit 0"
        );
        assert_eq!(
            pod_results_delivery_failure(&plain_pod("Succeeded", 0), NOW),
            None,
            "no results sidecar declared"
        );
        let in_flight = with_results_sidecar(
            plain_pod("Succeeded", 0),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(
            pod_results_delivery_failure(&in_flight, NOW),
            None,
            "still draining"
        );
        let unseen = with_results_sidecar(plain_pod("Succeeded", 0), None);
        assert_eq!(
            pod_results_delivery_failure(&unseen, NOW),
            None,
            "no status entry"
        );
    }

    /// git-bug f02588d: a node lost after the step exited 0 but before the
    /// kubelet reported the results sidecar terminating leaves the drain
    /// "in flight" forever. The withholding is bounded at the Pod's
    /// termination grace + slack after the step container's `finishedAt`;
    /// past it the step's exit 0 is released as `Succeeded` (not left to the
    /// engine's step timeout, which fails `Timeout` and is never retried),
    /// and the missing results' reason names the unconfirmed delivery.
    #[test]
    fn a_results_drain_never_seen_to_finish_stops_withholding_past_its_bound() {
        let finished = NOW - 1_000;
        let grace = 30;
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        let with_grace = |mut pod: Pod| {
            pod.spec
                .get_or_insert_with(Default::default)
                .termination_grace_period_seconds = Some(grace);
            pod
        };
        // Both node-lost shapes: phase Succeeded (sidecar running / no
        // status), and phase Running held by the in-flight sidecar.
        for (phase, status) in [
            ("Succeeded", Some(results_status(results_running(), false))),
            ("Succeeded", None),
            ("Running", Some(results_status(results_running(), false))),
            ("Running", None),
        ] {
            let pod = with_grace(with_results_sidecar(
                step_finished_at(plain_pod(phase, 0), finished),
                status.clone(),
            ));
            let why = format!("{phase} / sidecar status {}", status.is_some());
            // Inside the bound: still withheld, and no failure is claimed.
            let inside = finished + bound - 1;
            assert_eq!(
                results_settled_state(&pod, inside),
                ExecState::Running,
                "{why}"
            );
            assert_eq!(pod_results_delivery_failure(&pod, inside), None, "{why}");
            // At / past the bound: released, the delivery named unconfirmed.
            for at in [finished + bound, NOW] {
                assert_eq!(
                    results_settled_state(&pod, at),
                    ExecState::Succeeded,
                    "{why} at +{}",
                    at - finished
                );
                assert_eq!(
                    pod_results_delivery_failure(&pod, at).as_deref(),
                    Some(
                        "the results sidecar `scarab-results-egress` never reported \
                         terminating within 330s of its drain beginning (its node may be \
                         lost), so the delivery is unconfirmed"
                    ),
                    "{why}"
                );
            }
        }

        // The Pod's own grace is honoured: a 600 s grace is not cut at 330 s.
        let long = with_results_sidecar(
            step_finished_at(plain_pod("Running", 0), finished),
            Some(results_status(results_running(), false)),
        );
        let mut long = long;
        long.spec.as_mut().unwrap().termination_grace_period_seconds = Some(600);
        assert_eq!(
            results_settled_state(&long, finished + 600 + RESULTS_DRAIN_SLACK_SECS - 1),
            ExecState::Running
        );
        assert_eq!(
            results_settled_state(&long, finished + 600 + RESULTS_DRAIN_SLACK_SECS),
            ExecState::Succeeded
        );

        // No `finishedAt` (the step's exit not reported): no bound, the
        // engine's step timeout stays the backstop.
        let unstamped = with_results_sidecar(
            plain_pod("Running", 0),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(
            results_settled_state(&unstamped, i64::MAX),
            ExecState::Running
        );

        // Never promoted to `Succeeded`: a step that exited non-zero gets its
        // own failure (git-bug 0440e6a — not the step timeout), and a Pod
        // with no results sidecar declared stays `Running` (its `Running` is
        // not a drain's).
        let failed_step = with_grace(with_results_sidecar(
            step_finished_at(plain_pod("Running", 1), finished),
            Some(results_status(results_running(), false)),
        ));
        assert!(matches!(
            results_settled_state(&failed_step, NOW),
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                ..
            }
        ));
        let no_sidecar = with_grace(step_finished_at(plain_pod("Running", 0), finished));
        assert_eq!(results_settled_state(&no_sidecar, NOW), ExecState::Running);

        // A drain seen to finish is unaffected by the clock: its verdict and
        // its failure (if any) are the sidecar's own.
        let delivered = with_grace(with_results_sidecar(
            step_finished_at(plain_pod("Succeeded", 0), finished),
            Some(results_status(results_terminated(0), false)),
        ));
        assert_eq!(results_settled_state(&delivered, NOW), ExecState::Succeeded);
        assert_eq!(pod_results_delivery_failure(&delivered, NOW), None);
    }

    /// Only `Succeeded` is withheld: a failed Pod owes no results the engine
    /// reads, so `Failed` passes through verbatim even mid-drain.
    #[test]
    fn a_failed_pod_is_never_withheld_for_results() {
        let pod = with_results_sidecar(
            plain_pod("Failed", 2),
            Some(results_status(results_running(), false)),
        );
        let state = results_settled_state(&pod, NOW);
        assert_eq!(state, pod_state(&pod));
        assert!(matches!(state, ExecState::Failed { .. }), "{state:?}");
    }

    /// Workspace Pod (`settled_state`): the workspace settle finished (egress
    /// barrier terminated, root and artifact index recorded) but the results
    /// sidecar still drains → `Running`; once it terminated → `Succeeded`.
    #[test]
    fn a_workspace_pod_withholds_succeeded_until_the_results_drain_finished() {
        let draining = with_results_sidecar(
            settling_pod("Succeeded", 0, false, true),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(settled_state(&draining, true, NOW), ExecState::Running);
        let done = with_results_sidecar(
            settling_pod("Succeeded", 0, false, true),
            Some(results_status(results_terminated(0), false)),
        );
        assert_eq!(settled_state(&done, true, NOW), ExecState::Succeeded);
    }

    /// Review safety S1: the bound compares the control plane's clock with
    /// the node's `finishedAt`, which Kubernetes does not keep in step. A node
    /// a couple of minutes behind must not release a healthy drain: the slack
    /// past the grace absorbs a skew of minutes, not of one.
    #[test]
    fn a_results_drain_bound_absorbs_minutes_of_node_clock_skew() {
        let finished = NOW - 10_000;
        let mut pod = with_results_sidecar(
            step_finished_at(plain_pod("Running", 0), finished),
            Some(results_status(results_running(), false)),
        );
        pod.spec.as_mut().unwrap().termination_grace_period_seconds = Some(30);
        // The node's clock runs 4 minutes behind: the control plane sees the
        // exit as 30 s grace + 240 s skew old while the drain is healthy.
        assert_eq!(
            results_settled_state(&pod, finished + 30 + 240),
            ExecState::Running,
            "a skewed node clock must not release a draining verdict"
        );
    }

    /// Review safety S5: a broken (pre-epoch) wall clock fails CLOSED — no
    /// drain is ever overdue on it, so `Succeeded` stays withheld while the
    /// results are in flight (it used to read as the far future, releasing
    /// every drain at once).
    #[test]
    fn a_broken_clock_never_makes_a_results_drain_overdue() {
        let broken = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        let now = unix_secs(broken);
        let pod = with_results_sidecar(
            step_finished_at(plain_pod("Running", 0), NOW - 100_000),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(results_settled_state(&pod, now), ExecState::Running);
        assert_eq!(pod_results_delivery_failure(&pod, now), None);
        let succeeded = with_results_sidecar(
            step_finished_at(plain_pod("Succeeded", 0), NOW - 100_000),
            Some(results_status(results_running(), false)),
        );
        assert_eq!(results_settled_state(&succeeded, now), ExecState::Running);
    }

    /// git-bug 4855bb0: a broken (pre-epoch) wall clock fails CLOSED for the
    /// Pod's own deadline too — it reads as the earliest instant, so a Pod
    /// that started long ago is not taken to have outlived its
    /// `activeDeadlineSeconds` (it used to read as the far future, turning
    /// every failure into a Timeout), and the subtraction from `i64::MIN`
    /// must not overflow.
    #[test]
    fn a_broken_clock_never_makes_a_pod_outlive_its_deadline() {
        let mut pod = plain_pod("Failed", 137);
        pod.spec.as_mut().unwrap().active_deadline_seconds = Some(120);
        pod.status.as_mut().unwrap().start_time =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::from_second(NOW - 100_000).unwrap(),
            ));
        let broken = std::time::UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert!(!outlived_deadline(&pod, unix_secs(broken)));
        assert!(outlived_deadline(&pod, NOW));
        assert!(!outlived_deadline(&pod, NOW - 100_000 + 119));
    }

    /// Review correctness F5: the kubelet stops a finished Pod's native
    /// sidecars in reverse declaration order, and the results egress is
    /// declared before the workspace egress — so the results sidecar only
    /// starts draining once the workspace settle has ended, which may take
    /// most of its long grace. The bound runs from THAT, not from the step's
    /// exit, so a long settle cannot use up the results drain's bound.
    #[test]
    fn a_long_workspace_settle_does_not_use_up_the_results_drain_bound() {
        use k8s_openapi::api::core::v1::ContainerState;
        let finished = NOW - 10_000;
        let grace = 600;
        let settled_at = finished + 500;
        let pod = || {
            // Declared order as `build_pod` makes it: results egress, then the
            // workspace egress.
            let mut pod = step_finished_at(settling_pod("Running", 0, false, true), finished);
            let spec = pod.spec.as_mut().unwrap();
            spec.termination_grace_period_seconds = Some(grace);
            spec.init_containers.as_mut().unwrap().insert(
                0,
                Container {
                    name: RESULTS_EGRESS_CONTAINER.to_string(),
                    restart_policy: Some("Always".to_string()),
                    ..Default::default()
                },
            );
            let statuses = pod
                .status
                .as_mut()
                .unwrap()
                .init_container_statuses
                .as_mut()
                .unwrap();
            let egress = statuses
                .iter_mut()
                .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
                .unwrap();
            egress.state = Some(ContainerState {
                terminated: Some(k8s_openapi::api::core::v1::ContainerStateTerminated {
                    exit_code: 0,
                    finished_at: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                        k8s_openapi::jiff::Timestamp::from_second(settled_at).unwrap(),
                    )),
                    ..Default::default()
                }),
                ..Default::default()
            });
            statuses.push(results_status(results_running(), false));
            pod
        };
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        // Past the step's exit + bound, but the drain began only when the
        // workspace settle ended: still withheld.
        assert_eq!(
            settled_state(&pod(), true, finished + bound),
            ExecState::Running,
            "the results drain's bound runs from the settle's end"
        );
        assert_eq!(
            settled_state(&pod(), true, settled_at + bound - 1),
            ExecState::Running
        );
        assert_eq!(
            settled_state(&pod(), true, settled_at + bound),
            ExecState::Succeeded
        );
        // While the workspace egress has not stopped, the results sidecar has
        // not begun to drain: no drain bound — only the sidecar reporting
        // ceiling (red team R3), the step's exit + grace + slack, by which a
        // live kubelet has reported every sidecar.
        let mut settling = pod();
        settling
            .status
            .as_mut()
            .unwrap()
            .init_container_statuses
            .as_mut()
            .unwrap()
            .iter_mut()
            .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
            .unwrap()
            .state = Some(results_running());
        assert_eq!(
            results_settled_state(&settling, finished + bound - 1),
            ExecState::Running
        );
        assert_eq!(
            results_settled_state(&settling, finished + bound),
            ExecState::Succeeded,
            "past the ceiling a frozen workspace egress no longer removes the bound"
        );
    }

    /// Red team R3 on git-bug f02588d: the default path. A workspace Pod on a
    /// lost node shows its workspace egress frozen at `running` forever (and
    /// its results sidecar never signalled). Within the sidecar reporting
    /// ceiling that is a settle in flight — withheld; past it, it is a lost
    /// node: with no root recorded the verdict is the existing "workspace
    /// snapshot lost" infra failure (auto-retried), not a hang until the
    /// step's timeout (`Timeout`, never retried).
    #[test]
    fn a_frozen_workspace_egress_past_the_ceiling_is_a_lost_snapshot() {
        let finished = NOW - 10_000;
        let grace = 600;
        let bound = grace + RESULTS_DRAIN_SLACK_SECS;
        let frozen = |snapshotted: bool| {
            let mut pod = with_results_sidecar(
                step_finished_at(
                    settling_pod_with("Running", 0, true, true, snapshotted),
                    finished,
                ),
                Some(results_status(results_running(), false)),
            );
            pod.spec.as_mut().unwrap().termination_grace_period_seconds = Some(grace);
            pod
        };
        // Inside the ceiling: still settling.
        assert_eq!(
            settled_state(&frozen(false), true, finished + bound - 1),
            ExecState::Running
        );
        // Past it, no root: the snapshot is lost — retried infra, not a hang.
        match settled_state(&frozen(false), true, finished + bound) {
            ExecState::Failed {
                exit_code: None,
                class:
                    FailureClass::Infra {
                        never_started: false,
                    },
                cause: Some(cause),
            } => assert!(cause.contains("workspace snapshot lost"), "{cause}"),
            other => panic!("expected the lost-snapshot infra failure, got {other:?}"),
        }
        // Past it with the root recorded: the snapshot is durable, so the
        // step's exit 0 stands.
        assert_eq!(
            settled_state(&frozen(true), true, finished + bound),
            ExecState::Succeeded
        );
        // A broken clock never reaches the ceiling (fail closed: withheld).
        assert_eq!(
            settled_state(&frozen(false), true, i64::MIN),
            ExecState::Running
        );
        // Without a results sidecar at all, the same.
        let mut bare =
            step_finished_at(settling_pod_with("Running", 0, true, true, false), finished);
        bare.spec.as_mut().unwrap().termination_grace_period_seconds = Some(grace);
        assert_eq!(
            settled_state(&bare, true, finished + bound - 1),
            ExecState::Running
        );
        assert!(matches!(
            settled_state(&bare, true, finished + bound),
            ExecState::Failed { .. }
        ));
    }

    // ------------------------------------------------------------------
    // ADR-0061 part 4 (s4): an Attempt is not `Succeeded` until its Workspace
    // Snapshot is durable.
    // ------------------------------------------------------------------

    /// The load-bearing case, and the one ADR-0061 part 4 is written about: on spot
    /// a node vanishes between "the Step exited 0" and "its evidence is safe".
    ///
    /// The pre-existing withholding rule reasons from a **proxy** — the egress
    /// sidecar is still running, therefore the settle is in flight — and that proxy
    /// is only sound for the way `drive_workspace` *releases* the sidecar. A node
    /// that disappears, or a 600 s termination grace that expires and SIGKILLs a
    /// sidecar deliberately ignoring SIGTERM, terminates it with no root recorded.
    /// The proxy then says "settled" while the product is absent, and `Succeeded`
    /// would be a claim the durable record cannot back: the step goes green with no
    /// evidence, and the engine will not catch it (on `Succeeded` it records
    /// `output()` *if `Some`* and finalises either way).
    #[test]
    fn succeeded_is_refused_when_the_snapshot_was_lost_with_the_pod() {
        // Step exited 0, sidecar gone, NO workspace root ⇒ the snapshot is gone.
        let lost = settling_pod_with("Succeeded", 0, false, true, false);
        assert!(workspace_snapshot_lost(&lost, NOW));
        match settled_state(&lost, true, NOW) {
            ExecState::Failed {
                exit_code: None,
                // The process RAN, so a side effect is possible: the retry is the
                // at-least-once kind (CONTEXT.md §2), not "safe, it never started".
                class:
                    FailureClass::Infra {
                        never_started: false,
                    },
                cause: Some(cause),
            } => assert!(
                cause.contains("workspace snapshot lost"),
                "the verdict must carry a legible cause (4cf03d7), got: {cause}"
            ),
            other => panic!(
                "green with no evidence is the one verdict this product may not \
                 issue — got {other:?}"
            ),
        }

        // The same Pod WITH the root recorded is the ordinary green path.
        let settled = settling_pod_with("Succeeded", 0, false, true, true);
        assert!(!workspace_snapshot_lost(&settled, NOW));
        assert_eq!(settled_state(&settled, true, NOW), ExecState::Succeeded);
    }

    /// A snapshot lost while the Depot refused the drain for lack of space
    /// names the full Depot, not the sidecar (git-bug 6daae1d: every Run of a
    /// production install dead-lettered with "egress sidecar died" while the
    /// `ENOSPC` showed only in the Depot's log).
    #[test]
    fn a_snapshot_lost_to_a_full_depot_names_the_depot() {
        let mut lost = settling_pod_with("Succeeded", 0, false, true, false);
        lost.metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(ANNOTATION_WS_DRAIN_DEPOT_FULL.to_string(), "true".into());
        match settled_state(&lost, true, NOW) {
            ExecState::Failed {
                class:
                    FailureClass::Infra {
                        never_started: false,
                    },
                cause: Some(cause),
                ..
            } => {
                assert!(
                    cause.starts_with(
                        "workspace snapshot lost: the Data Depot's warm tier is out of space"
                    ),
                    "{cause}"
                );
                assert!(!cause.contains("sidecar died"), "{cause}");
            }
            other => panic!("expected the lost-snapshot infra failure, got {other:?}"),
        }
    }

    /// It must not become a way to hang a Run either. While the sidecar is alive
    /// the FIRST rule still applies — withhold as `Running`, because the drain is
    /// genuinely in flight and the next poll drives it — and the failure verdict is
    /// reached only once the sidecar is gone, i.e. once the snapshot provably
    /// cannot appear. Withholding is bounded by `activeDeadlineSeconds` on the Pod
    /// and by the engine's timeout backstop; this rule is bounded by the sidecar's
    /// life.
    #[test]
    fn a_drain_still_in_flight_is_withheld_not_failed() {
        let draining = settling_pod_with("Succeeded", 0, true, false, false);
        assert_eq!(
            settled_state(&draining, true, NOW),
            ExecState::Running,
            "the drain has not run yet — this is not a lost snapshot, it is a pending one"
        );
    }

    /// A **failed** step owes no snapshot: `drive_workspace` snapshots successful
    /// steps only, because a failed step's workspace is not an output. Its
    /// artifacts ARE owed, and that is `artifact_harvest_owed`'s rule — this one
    /// must not reclassify a step's own failure as infra, which would burn the
    /// infra retry budget and mislabel a developer's broken build as an operator
    /// problem.
    #[test]
    fn a_failed_step_owes_no_snapshot() {
        let failed = settling_pod_with("Failed", 1, false, true, false);
        assert!(!workspace_snapshot_lost(&failed, NOW));
        assert_eq!(
            settled_state(&failed, true, NOW),
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                cause: None,
            }
        );
    }

    /// A non-workspace Pod (no CAS wired when it was built, so no egress barrier in
    /// its spec) has no snapshot to owe and must pass through untouched. Derived
    /// from the SPEC rather than an annotation — a control-plane restart has no
    /// in-memory state, and an annotation whose presence means one thing and whose
    /// emptiness means another is the conflation git-bug 7f05f39 was about.
    #[test]
    fn a_non_workspace_pod_owes_no_snapshot() {
        use k8s_openapi::api::core::v1::{
            ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
        };
        let pod = Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    name: STEP_CONTAINER.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some("Succeeded".into()),
                container_statuses: Some(vec![ContainerStatus {
                    name: STEP_CONTAINER.into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: 0,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!is_workspace_pod(&pod));
        assert!(!workspace_snapshot_lost(&pod, NOW));
        assert_eq!(settled_state(&pod, false, NOW), ExecState::Succeeded);
    }

    /// An EMPTY workspace still has a root — the empty tree's hash — so a step that
    /// produced nothing is `Succeeded`, not "snapshot lost". The distinction is
    /// between *no annotation* and *an annotation naming an empty tree*, and only
    /// the first is a lost snapshot.
    #[test]
    fn an_empty_but_recorded_snapshot_is_not_a_lost_one() {
        let mut pod = settling_pod_with("Succeeded", 0, false, true, false);
        pod.metadata.annotations.as_mut().unwrap().insert(
            ANNOTATION_WS_ROOT.to_string(),
            // Whatever `ingest` returns for an empty directory: still a root.
            "e".repeat(64),
        );
        assert!(!workspace_snapshot_lost(&pod, NOW));
        assert_eq!(settled_state(&pod, true, NOW), ExecState::Succeeded);

        // …whereas an EMPTY-STRING annotation is not a root and must not pass. The
        // annotation is only ever written from a real `Snapshot.root`, so this is
        // belt-and-braces against a future writer that "clears" it.
        pod.metadata
            .annotations
            .as_mut()
            .unwrap()
            .insert(ANNOTATION_WS_ROOT.to_string(), String::new());
        assert!(workspace_snapshot_lost(&pod, NOW));
    }

    /// A platform verdict about a green-looking Pod must not be reclassified. If
    /// the Pod reports `Failed`/`DeadlineExceeded`, that is the verdict — the
    /// snapshot rule only ever intercepts `Succeeded`, so a wedged drain that runs
    /// the Pod past its `activeDeadlineSeconds` surfaces as `Timeout` (which is
    /// bounded and honest) rather than as this rule's infra failure.
    #[test]
    fn the_snapshot_rule_only_intercepts_succeeded() {
        let mut pod = settling_pod_with("Failed", 137, false, true, false);
        pod.status.as_mut().unwrap().reason = Some("DeadlineExceeded".into());
        assert_eq!(
            settled_state(&pod, true, NOW),
            ExecState::Failed {
                exit_code: Some(137),
                class: FailureClass::Timeout,
                cause: Some("DeadlineExceeded".into()),
            },
            "a wedged drain that outlives the step deadline is a Timeout, not a lost \
             snapshot — and never a Succeeded"
        );
    }

    /// a28a173: the same barrier now covers the step's OWN failure verdict —
    /// otherwise the failed attempt's artifacts (the JUnit XML, the crash log) are
    /// uploaded and never indexed, because the scheduler reads `artifacts()` off
    /// the terminal verdict exactly once. It is withheld only while the harvest is
    /// genuinely owed, so a wedged sidecar can never hide a verdict we already
    /// know — and the class is always the step's own, never the harvest's.
    #[test]
    fn a_step_failure_is_withheld_only_while_its_artifact_harvest_is_owed() {
        let failed = ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        };
        // Step exited 1, index not yet on the Pod -> withhold, or the evidence
        // is uploaded-but-unindexed forever.
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, true, false), true, NOW),
            ExecState::Running,
            "reporting Failed here loses the failed attempt's artifact index"
        );
        // Index recorded -> report the failure at once; do not wait on the drain.
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, true, true), true, NOW),
            failed,
            "the harvest landed — a still-draining sidecar must not hide the verdict"
        );
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, false, true), true, NOW),
            failed
        );
        // No artifact store wired -> nothing is ever owed, nothing is withheld.
        assert_eq!(
            settled_state(&settling_pod("Failed", 1, true, false), false, NOW),
            failed
        );
    }

    /// a28a173: only the step's own verdict participates in the harvest barrier.
    /// An infra/timeout/config failure is the platform's verdict about a step that
    /// may never have produced anything, and masking it as Running would burn the
    /// step's timeout and re-classify the failure. It passes through verbatim even
    /// with the sidecar running and the harvest owed.
    #[test]
    fn a_platform_failure_is_never_masked_by_the_harvest_barrier() {
        let mut pod = settling_pod("Failed", 137, true, false);
        pod.status.as_mut().unwrap().reason = Some("DeadlineExceeded".into());
        assert!(
            artifact_harvest_owed(&pod, true),
            "precondition: the harvest is outstanding"
        );
        assert_eq!(
            settled_state(&pod, true, NOW),
            ExecState::Failed {
                exit_code: Some(137),
                class: FailureClass::Timeout,
                cause: Some("DeadlineExceeded".into()),
            },
            "a timeout must not be withheld as Running"
        );
    }

    /// 98ea804 + a28a173: the harvest is owed until its index is durably ON the
    /// Pod — which is what lets a failed harvest be retried (transiently, holding
    /// the barrier) instead of releasing the sidecar with the blobs uploaded and
    /// nothing indexed, and what makes a completed harvest once-only across
    /// re-polls. It is owed for EVERY terminated step, not just the green ones.
    #[test]
    fn the_artifact_harvest_is_owed_until_its_index_is_recorded() {
        assert!(
            artifact_harvest_owed(&settling_pod("Succeeded", 0, true, false), true),
            "no index recorded yet — the barrier still owes a harvest"
        );
        assert!(
            !artifact_harvest_owed(&settling_pod("Succeeded", 0, true, true), true),
            "index recorded — a re-poll must not re-harvest (once-only)"
        );
        assert!(
            artifact_harvest_owed(&settling_pod("Failed", 1, true, false), true),
            "a failed step's artifacts are evidence — often THE evidence (a28a173)"
        );
        assert!(
            !artifact_harvest_owed(&settling_pod("Failed", 1, true, true), true),
            "index recorded — a failed step's harvest is once-only too"
        );
        assert!(
            !artifact_harvest_owed(&settling_pod("Running", 0, true, false), false),
            "no artifact store wired — nothing is ever owed"
        );
    }
}
