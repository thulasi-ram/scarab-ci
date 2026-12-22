//! Mapping a step Pod's Kubernetes status to the engine's `ExecState`, its
//! failure class, and its infrastructure condition.

pub(crate) mod settle;
#[cfg(test)]
mod tests;

use crate::names::{
    made_for_process_sandbox, ANNOTATION_UNSCHEDULABLE_GRACE, STEP_CONTAINER,
    WORKSPACE_INIT_CONTAINER,
};
use k8s_openapi::api::core::v1::Pod;
use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::InfraCondition;

/// How long past its `deletionTimestamp` (its deletion request plus its
/// termination grace) a Pod still counts as one that may run: the kubelet
/// kills its containers by then, and this covers a slow kill.
const DELETION_MARGIN_SECS: i64 = 2 * 60;

/// How long a Pod in phase `Unknown` (its node unreachable) still counts as
/// one that may run, from its `Ready` condition's last change: the node
/// controller evicts a lost node's Pods after 5 minutes by default, and
/// this is twice that.
const NODE_LOST_SECS: i64 = 10 * 60;

/// Whether `pod` may still run a process at `now_secs` (unix seconds): any
/// phase but `Succeeded` or `Failed`, a Pod in its termination grace
/// (still `Running`) and a `Pending` one, which may yet start, included.
/// A Pod stuck in deletion past its `deletionTimestamp` and
/// [`DELETION_MARGIN_SECS`], or in phase `Unknown` for [`NODE_LOST_SECS`],
/// no longer counts: its node is gone or its containers are, and counting
/// it would keep what it holds forever (git-bug 4f40f09). A step Pod that
/// `uses:` a shared service keeps the service's k8s Service while it may
/// run, and the step Pod sweep leaves a running debug Pod alone.
pub(crate) fn pod_may_still_run(pod: &Pod, now_secs: i64) -> bool {
    let status = pod.status.as_ref();
    let phase = status.and_then(|s| s.phase.as_deref());
    if matches!(phase, Some("Succeeded" | "Failed")) {
        return false;
    }
    if let Some(gone_by) = &pod.metadata.deletion_timestamp {
        if now_secs > gone_by.0.as_second() + DELETION_MARGIN_SECS {
            return false;
        }
    }
    if phase == Some("Unknown") {
        // Since its newest condition changed (the node controller moves
        // `Ready` when the node is lost); with no condition, since it
        // started, or was created. Not since its start alone: a Pod that
        // started long ago and was lost a moment ago is still counted.
        let since = status
            .and_then(|s| s.conditions.as_ref())
            .and_then(|cs| {
                cs.iter()
                    .filter_map(|c| c.last_transition_time.as_ref())
                    .max_by_key(|t| t.0)
            })
            .or_else(|| status.and_then(|s| s.start_time.as_ref()))
            .or(pod.metadata.creation_timestamp.as_ref())
            .map(|t| t.0.as_second());
        if since.is_some_and(|since| now_secs > since + NODE_LOST_SECS) {
            return false;
        }
    }
    true
}

/// Wall-clock unix seconds, the `now` the pure verdict functions take.
pub(crate) fn unix_now_secs() -> i64 {
    unix_secs(std::time::SystemTime::now())
}

/// `t` as unix seconds — failing CLOSED (review safety S5): a clock before
/// the epoch is broken, and reads as the earliest possible instant, so no
/// time-based bound ([`results_drain_overdue`]) is ever past on it and the
/// verdict stays withheld (the engine's step timeout remains the backstop).
/// `i64::MAX` here made every drain "overdue" and released `Succeeded` while
/// results were still in flight.
fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(i64::MIN)
}

/// Map a Pod's observed status to the domain [`ExecState`]. For a
/// `restartPolicy: Never` Pod the phase is terminal on completion; the exit code
/// is lifted from the container's terminated state, and every terminal failure
/// carries a [`FailureClass`] (ADR-0047) — only this adapter sees the execution
/// conditions around the opaque step, so only it can classify.
pub fn pod_state(pod: &Pod) -> ExecState {
    let phase = pod
        .status
        .as_ref()
        .and_then(|s| s.phase.as_deref())
        .unwrap_or("Pending");
    match phase {
        "Succeeded" => ExecState::Succeeded,
        "Failed" => {
            let exit_code = container_exit_code(pod);
            // ADR-0061 s3-feed: the fetcher can FAIL, where the `busybox` doorstop
            // it replaced structurally could not. A Step whose workspace was never
            // provisioned has no step-container verdict at all, so without this the
            // Pod would fall into the "no verdict yet, defer" branch below and stay
            // `Pending` until the engine's timeout backstop — an hour, by default,
            // for a failure we already know about.
            //
            // The class comes from the fetcher's exit code (ticket e140121,
            // `classify_fetch_exit`): transient/auth failures are
            // `Infra { never_started: true }` — the Step's main process never
            // ran, so no side effect is possible, and a bounded retry may land
            // on a node (or a moment) that can reach the service — while a
            // permanently-missing snapshot is `MissingInputs` (one attempt,
            // run Failed, Rerun/Retry named) and env/skew is `Config`.
            if let Some((fetch_exit, fetch_message)) = workspace_fetch_failed(pod) {
                if exit_code.is_none() {
                    let (class, cause) = classify_fetch_exit(
                        fetch_exit,
                        fetch_message.as_deref(),
                        fetch_retry_window(pod),
                    );
                    return ExecState::Failed {
                        exit_code: None,
                        class,
                        cause: Some(cause),
                    };
                }
            }
            // A just-killed Pod can surface `phase: Failed` BEFORE the kubelet
            // finishes writing the verdict — no status reason, no terminated
            // container state (observed on k3s enforcing
            // activeDeadlineSeconds). Classifying that snapshot would misread
            // a timeout as never-started infra. A Failed phase never reverts,
            // so defer and classify on the next poll, when the settled status
            // (e.g. `reason: DeadlineExceeded`) has landed. While deferring,
            // report Running if the step container ever started and Pending
            // only if it did not: the engine reads Pending as "the step has
            // not started" and fails an attempt still Pending at its
            // provisioning deadline as never started, which is auto-retried
            // (git-bug cfb5edb). A step that ran must instead fall to its
            // timeout, which is not.
            let reason = pod.status.as_ref().and_then(|s| s.reason.as_deref());
            // `ContainerStatusUnknown` means the kubelet could not locate the
            // container when the Pod was killed — its exit code (137) is
            // synthesized, not the step's verdict.
            let synthetic =
                step_terminated_reason(pod).as_deref() == Some("ContainerStatusUnknown");
            let no_verdict = exit_code.is_none() && step_terminated_reason(pod).is_none();
            if reason.is_none() && (no_verdict || synthetic) {
                return if step_container_started(pod) {
                    ExecState::Running
                } else {
                    ExecState::Pending
                };
            }
            let (class, cause) = classify_failed_pod(pod, exit_code);
            ExecState::Failed {
                exit_code,
                class,
                cause,
            }
        }
        "Running" => ExecState::Running,
        // "Unknown" means the node stopped reporting — the backend lost it.
        // Conservatively post-start (ADR-0047): can't prove it never ran.
        "Unknown" => ExecState::Lost,
        // A Pending Pod is normally still scheduling or pulling — but some
        // states are terminal-while-Pending: a container `waiting` reason the
        // kubelet can never recover from (bad config, unpullable image), or a
        // scheduler verdict of Unschedulable. Such a Pod stays Pending forever,
        // hanging the run, so surface it now (ADR-0047). The main process never
        // ran, so no side effect is possible; the class splits by whether the
        // rejection is permanent (`Config`, fail fast) or possibly transient
        // (`Infra { never_started }`, bounded auto-retry).
        _ => {
            // Also checked while Pending: an init container that exited non-zero
            // under `restartPolicy: Never` is never retried by the kubelet, so
            // there is nothing to wait for even before the phase flips to Failed.
            if let Some((fetch_exit, fetch_message)) = workspace_fetch_failed(pod) {
                let (class, cause) = classify_fetch_exit(
                    fetch_exit,
                    fetch_message.as_deref(),
                    fetch_retry_window(pod),
                );
                ExecState::Failed {
                    exit_code: None,
                    class,
                    cause: Some(cause),
                }
            } else if let Some((class, cause)) = terminal_waiting_class(pod) {
                ExecState::Failed {
                    exit_code: None,
                    class,
                    cause: Some(cause),
                }
            } else if let Some(cause) = is_unschedulable(pod) {
                ExecState::Failed {
                    exit_code: None,
                    class: FailureClass::Infra {
                        never_started: true,
                    },
                    cause: Some(cause),
                }
            } else {
                ExecState::Pending
            }
        }
    }
}

/// The Pod's own account of why it is not running yet, or `None` when it has
/// nothing noteworthy to say (ADR-0068).
///
/// Pure over a `Pod` on purpose: the same fixture-driven testability as
/// [`pod_state`], and — more importantly — this observer must never be able to
/// change a verdict. It reads status only, and the Event message `poll` adds
/// to it is for display. One Event read does decide a verdict, outside this
/// function: a Pod made for BuildKit's process sandbox that the kubelet
/// cannot create a sandbox for ([`user_namespace_sandbox_failure`], git-bug
/// dfa1b5f).
///
/// Ordering is by how *actionable* the condition is, not by severity: a
/// scheduler rejection explains everything downstream of it, so it wins over a
/// container that is merely still waiting to be created.
pub fn pod_infra_condition(pod: &Pod) -> Option<InfraCondition> {
    // Never scheduled: nothing else about this Pod is meaningful yet.
    if let Some(c) = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")
    {
        return Some(InfraCondition::new(
            c.reason.clone().unwrap_or_else(|| "NotScheduled".into()),
            c.message.clone().map(|m| truncate_message(&m)),
        ));
    }
    let status = pod.status.as_ref()?;
    // A container the kubelet cannot get to Running. Reported whether or not it
    // is terminal: a *benign* `ContainerCreating` that never ends is precisely
    // the case with no terminal classifier at all, which today burns the full
    // step timeout in silence. The observer's job is to make the waiting
    // visible; deciding it is fatal remains `pod_state`'s.
    for w in status
        .init_container_statuses
        .iter()
        .flatten()
        .chain(status.container_statuses.iter().flatten())
        .filter_map(|c| c.state.as_ref()?.waiting.as_ref())
    {
        let Some(reason) = w.reason.as_deref() else {
            continue;
        };
        return Some(InfraCondition::new(
            reason,
            w.message.clone().map(|m| truncate_message(&m)),
        ));
    }
    None
}

/// When the Pod was bound to a node: its `PodScheduled=True` condition's
/// transition time. `None` while it is unscheduled.
pub(crate) fn pod_scheduled_at(pod: &Pod) -> Option<k8s_openapi::jiff::Timestamp> {
    pod.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == "PodScheduled" && c.status == "True")?
        .last_transition_time
        .as_ref()
        .map(|t| t.0)
}

/// When a Kubernetes Event last fired. A core/v1 `lastTimestamp` is unset on
/// events written through `events.k8s.io/v1` (the scheduler's
/// `FailedScheduling` is one), which carry `series.lastObservedTime` or
/// `eventTime` instead.
fn event_last_seen(e: &k8s_openapi::api::core::v1::Event) -> Option<k8s_openapi::jiff::Timestamp> {
    e.last_timestamp
        .as_ref()
        .map(|t| t.0)
        .or_else(|| e.series.as_ref()?.last_observed_time.as_ref().map(|t| t.0))
        .or_else(|| e.event_time.as_ref().map(|t| t.0))
        .or_else(|| e.first_timestamp.as_ref().map(|t| t.0))
}

/// The message of the newest `Warning` Event about a Pod, bounded — the
/// message for an infra condition whose Pod status gave none.
///
/// Once the Pod is scheduled (`scheduled_at` is `Some`), a scheduler event
/// describes a wait that is over. Without this filter a Pod that was
/// `Unschedulable` and then sat in `PodInitializing` reported the scheduler's
/// "0/14 nodes are available" sentence under the `PodInitializing` reason,
/// since that stale `FailedScheduling` was still the newest Warning. So after
/// scheduling, `FailedScheduling` events and any event last seen before the
/// Pod was bound are dropped.
pub(crate) fn latest_warning_message(
    events: Vec<k8s_openapi::api::core::v1::Event>,
    scheduled_at: Option<k8s_openapi::jiff::Timestamp>,
) -> Option<String> {
    // Newest wins: a Pod that failed to schedule and then failed to mount
    // should report the mount, and the API does not guarantee list order.
    events
        .into_iter()
        .filter(|e| e.type_.as_deref() == Some("Warning"))
        .filter(|e| e.message.as_deref().is_some_and(|m| !m.trim().is_empty()))
        .filter(|e| match scheduled_at {
            None => true,
            Some(bound) => {
                e.reason.as_deref() != Some("FailedScheduling")
                    && event_last_seen(e).is_some_and(|seen| seen >= bound)
            }
        })
        .max_by_key(event_last_seen)
        .and_then(|e| e.message)
        .map(|m| truncate_message(m.trim()))
}

/// Classify a `phase: Failed` Pod (ADR-0047).
///
/// Order matters: the kubelet's own verdicts (deadline, eviction, OOM-kill)
/// take precedence over the container exit code — an OOM-killed container also
/// reports exit 137, but the *platform* killed it, not the step's own logic.
fn classify_failed_pod(pod: &Pod, exit_code: Option<i32>) -> (FailureClass, Option<String>) {
    // The Pod's own `message` accompanies its `reason` (an eviction names the
    // resource that ran out); the step container's terminated `message` carries
    // the kubelet's account of the kill.
    let pod_message = pod.status.as_ref().and_then(|s| s.message.as_deref());
    let pod_reason = pod.status.as_ref().and_then(|s| s.reason.as_deref());
    match pod_reason {
        // activeDeadlineSeconds elapsed — the kubelet killed the Pod.
        Some("DeadlineExceeded") => {
            return (
                deadline_class(pod),
                Some(render_cause("DeadlineExceeded", pod_message)),
            )
        }
        // Evicted: infra reclaimed the Pod. Whether a side effect is possible
        // depends on whether the step's process had started.
        Some("Evicted") => {
            return (
                FailureClass::Infra {
                    never_started: !step_container_started(pod),
                },
                Some(render_cause("Evicted", pod_message)),
            )
        }
        _ => {}
    }
    // The platform OOM-killed the started process: post-start infra.
    if step_terminated_reason(pod).as_deref() == Some("OOMKilled") {
        return (
            FailureClass::Infra {
                never_started: false,
            },
            Some(render_cause(
                "OOMKilled",
                Some("the step container exceeded its memory limit and was killed by the kernel"),
            )),
        );
    }
    // `reason: DeadlineExceeded` can propagate a beat AFTER the kubelet kills
    // the containers (observed on k3s: the first Failed observation carries
    // only the SIGKILL exit 137). The Pod itself is authoritative: if it
    // outlived its own spec'd deadline, the kill is a timeout — never the
    // step's verdict.
    if outlived_deadline(pod, unix_now_secs()) {
        return (
            deadline_class(pod),
            Some(render_cause(
                "DeadlineExceeded",
                Some("the Pod outlived its activeDeadlineSeconds"),
            )),
        );
    }
    // Something outside the step stopped it: a delete (a node drain, a
    // preemption, a scale-down, `kubectl delete`) or a disruption. A step
    // that traps SIGTERM and exits 1 or 2 then reports a code that is not
    // its verdict, and an allowed one must not turn the Run green
    // (ADR-0088). A step that had exited before the request keeps its own.
    if stopped_from_outside(pod) {
        return (
            FailureClass::Infra {
                never_started: !step_container_started(pod),
            },
            Some(render_cause(
                "Disrupted",
                Some("the Pod was deleted or disrupted while the step ran"),
            )),
        );
    }
    match exit_code {
        // The step's own code produced a verdict — its own logs are the
        // evidence, so there is no infra cause to add.
        Some(_) => (FailureClass::Step, None),
        // Failed with no exit code: the container never produced a verdict —
        // infra, with side-effect possibility keyed on whether it started.
        None => (
            FailureClass::Infra {
                never_started: !step_container_started(pod),
            },
            Some(render_cause(
                "NoVerdict",
                Some("the Pod failed without the step container reporting an exit code"),
            )),
        ),
    }
}

/// Whether the Pod was asked to stop before its step container exited: it
/// has a `deletionTimestamp` (the request was that less its grace period) or
/// a `DisruptionTarget` condition that is `True`, and the step container had
/// not finished before that. A step container with no finish time counts as
/// not finished.
///
/// A finish in the same second as the request counts as after it. These
/// times have one-second resolution, so the two cannot be ordered, and the
/// SIGTERM may have produced the exit code. Counting it as after means a step
/// that did end on its own in that second fails as infra and fails the Run;
/// counting it as before would let a code the signal produced pass as an
/// allowed failure.
///
/// Not detected: a graceful node shutdown on a cluster that does not set
/// `DisruptionTarget` (Pod reason `Terminated`, no `deletionTimestamp`). The
/// failure is classed by its exit code, so a step that traps SIGTERM and
/// exits with an allowed code is an allowed failure.
fn stopped_from_outside(pod: &Pod) -> bool {
    let deleted_at = pod.metadata.deletion_timestamp.as_ref().map(|t| {
        t.0.as_second()
            - pod
                .metadata
                .deletion_grace_period_seconds
                .unwrap_or(0)
                .max(0)
    });
    let disrupted_at = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.type_ == "DisruptionTarget" && c.status == "True")
        .map(|c| {
            c.last_transition_time
                .as_ref()
                .map_or(i64::MIN, |t| t.0.as_second())
        });
    let Some(requested) = [deleted_at, disrupted_at].into_iter().flatten().min() else {
        return false;
    };
    let finished = step_container_status(pod).and_then(|c| {
        c.state
            .as_ref()
            .and_then(|s| s.terminated.as_ref())
            .and_then(|t| t.finished_at.as_ref())
            .map(|t| t.0.as_second())
    });
    finished.is_none_or(|f| f >= requested)
}

/// The class of a Pod killed at its `activeDeadlineSeconds`. The deadline
/// covers provisioning as well as the step (see [`pod_deadline_secs`]), so a
/// Pod whose step container never ran did not time out: it never started.
fn deadline_class(pod: &Pod) -> FailureClass {
    if step_container_started(pod) {
        FailureClass::Timeout
    } else {
        FailureClass::Infra {
            never_started: true,
        }
    }
}

/// True if the Pod ran past its own `activeDeadlineSeconds` — the
/// deterministic timeout signal, independent of the (sometimes-late)
/// `DeadlineExceeded` status reason.
///
/// `now` is unix seconds from [`unix_secs`], which fails closed: a broken
/// (pre-epoch) clock reads as `i64::MIN`, so no Pod looks overdue on it
/// (git-bug 4855bb0). The subtraction saturates for the same reason.
fn outlived_deadline(pod: &Pod, now: i64) -> bool {
    let Some(deadline) = pod.spec.as_ref().and_then(|s| s.active_deadline_seconds) else {
        return false;
    };
    let Some(start) = pod.status.as_ref().and_then(|s| s.start_time.as_ref()) else {
        return false;
    };
    now.saturating_sub(start.0.as_second()) >= deadline
}

/// True once the step container's main process has (ever) started: a running
/// or terminated state now, a prior terminated state, or the kubelet's
/// `started` flag. Point-in-time observations of an evicted/failed Pod retain
/// these fields, so this distinguishes never-started from post-start.
pub(crate) fn step_container_started(pod: &Pod) -> bool {
    let Some(c) = step_container_status(pod) else {
        return false;
    };
    c.started == Some(true)
        || c.state
            .as_ref()
            .is_some_and(|s| s.running.is_some() || s.terminated.is_some())
        || c.last_state
            .as_ref()
            .is_some_and(|s| s.terminated.is_some())
}

/// The workspace fetcher's non-zero exit code, if it failed (ADR-0061 s3-feed).
///
/// Scoped to `scarab-workspace-init` **by name**, and that narrowness is the
/// point: the other entries in `init_container_statuses` are *native sidecars*
/// (the egress barrier, the results sidecar, `service-*`), which the kubelet
/// terminates when the Pod ends and which routinely exit non-zero (137) while the
/// Step itself succeeded or failed on its own terms. Treating any non-zero init
/// container as a provisioning failure would report `never_started: true` for a
/// Step that had in fact run — the exact misclassification `never_started` exists
/// to prevent (ADR-0047: it is what tells the engine whether a side effect was
/// possible).
///
/// `last_state` is consulted too, so a status snapshot taken after the Pod moved
/// on still yields the verdict.
/// Map a failed workspace fetcher's exit code to a failure class + cause
/// (ticket e140121) — the executor's half of the exit-code table pinned on
/// [`scarab_workspace_client::EXIT_FETCH_TRANSIENT`] and siblings. Runs only
/// after [`workspace_fetch_failed`] said the FETCHER failed, so `exit` is that
/// container's own code, never the step's. `retry_window` is how long the
/// fetcher retried before it gave up ([`fetch_retry_window`]).
fn classify_fetch_exit(
    exit: i32,
    message: Option<&str>,
    retry_window: std::time::Duration,
) -> (FailureClass, String) {
    match exit {
        // The Depot itself was unavailable for the whole retry window
        // (GH 298): its last request got no HTTP answer or a 5xx/429/408.
        // Its own class, so the engine waits for the Depot instead of
        // spending the step's attempts, and a cause that points at the
        // Depot, not at the inputs. Exit 1 (any other transient, a local
        // fault among them) stays in the pinned default arm below: only
        // this code is blamed on the Depot, and a fetcher image from before
        // it, which exits 1 for both, keeps its old verdict.
        code if code == scarab_workspace_client::EXIT_FETCH_DEPOT_UNAVAILABLE => (
            FailureClass::DepotUnavailable,
            format!(
                "workspace service (Data Depot) unreachable or failing for {}s; the step's \
                 inputs were not fetched (transient)",
                retry_window.as_secs()
            ),
        ),
        // NotFound-only: a LIVE Depot answered 404, so warm, the pack index
        // and the cold archive all miss the snapshot (a cold-tier outage is a
        // 5xx → exit 1). Retrying the identical spec burns pods on content
        // that cannot come back — the old Infra class did exactly that, 3
        // times, then dead-lettered a run the operator could not fix.
        //
        // Rolling-skew window: a wsfetch image from BEFORE the e140121 split
        // exits 2 for its env-missing permanents too, which this arm would
        // misread as evicted content (run Failed, Rerun advice — bounded, but
        // pointing at the wrong remedy). Same rollout rule the drain side
        // already prescribes for its exit codes: publish the matching
        // scarab-wsfetch image BEFORE rolling the control plane.
        code if code == scarab_workspace_client::EXIT_FETCH_MISSING_INPUTS => (
            FailureClass::MissingInputs,
            "an input snapshot was evicted from the workspace service, its pack index \
             and its cold archive (fetch exit 2) — re-running the identical spec cannot \
             re-create it; Rerun/Retry regenerates it (the rerun planner widens to the \
             steps whose snapshots expired, ADR-0061 s5)"
                .to_string(),
        ),
        // Denied: still never-started infra — the retry budget is what mints
        // a fresh fence token (each auto-attempt's token is re-minted with
        // exp = launch + step timeout + 600s grace, capped at 24h), so an
        // expired token heals on the next attempt, while persistent
        // secret-skew exhausts the 3 attempts and dead-letters naming auth. So
        // does a read outside the token's roots, which the Depot refuses under
        // `workspace.blobAuthz: enforce`.
        code if code == scarab_workspace_client::EXIT_FETCH_DENIED => (
            FailureClass::Infra {
                never_started: true,
            },
            "the workspace service refused this Pod's token (fetch exit 3, 401/403). \
             A fresh attempt mints a fresh fence token (exp = launch + step timeout \
             + 600s grace, capped at 24h), which heals an expired one; if all \
             attempts fail THIS way, either the workspace token secret is skewed \
             between the control plane and the Depot, or the Step read content \
             outside its own inputs and Caches: the Depot log then names the Run \
             and the Step"
                .to_string(),
        ),
        // Env/skew permanents (previously lumped into exit 2): the fetch
        // container's env is incomplete or the image cannot understand its
        // invocation. Author didn't cause it, but re-launching the identical
        // spec can never succeed — the Config fail-fast is the honest verdict
        // and it names the operator-owned remedy.
        code if code == scarab_workspace_client::EXIT_FETCH_CONFIG => (
            FailureClass::Config,
            "the workspace fetch container refused its own configuration (fetch exit \
             4): required env absent or an invocation this wsfetch image cannot parse \
             — control-plane/image skew or a broken deployment, not the pipeline. \
             Fix the deployment (matching wsfetch image + workspace env), then retry"
                .to_string(),
        ),
        // Fan-in type conflict (ticket 2e1a458): two input snapshots carry
        // the same path as incompatible kinds (directory vs file/symlink —
        // either direction, the symlink case being a closed traversal
        // hazard). Refused by the fetcher BEFORE any write; permanent and
        // author-fixable, so Config — re-launching the identical spec
        // re-refuses identically. The cause carries the fetcher's own
        // termination message, which names the path and both roots.
        //
        // Rollout: aligned with the recorded image-first rule — old wsfetch
        // images never emit 5, and an old control plane reading a new
        // image's 5 lands in the pinned default arm below (bounded infra
        // retry, tolerable).
        code if code == scarab_workspace_client::EXIT_FETCH_INPUT_CONFLICT => (
            FailureClass::Config,
            match message.map(str::trim).filter(|m| !m.is_empty()) {
                Some(cause) => format!(
                    "the step's input workspaces cannot merge (fetch exit 5): {cause}. \
                     Fix the producers (rename one side), or declare `inputs:` to \
                     consume only one of them"
                ),
                None => "the step's input workspaces cannot merge (fetch exit 5): two \
                         inputs carry the same path as incompatible kinds (directory vs \
                         file/symlink). The fetch container's log names the path; fix \
                         the producers, or declare `inputs:` to consume only one of them"
                    .to_string(),
            },
        ),
        // PINNED default (binding amendment 1): exit 1 (transient after the
        // in-Pod retry window, on anything but the Depot itself) and EVERY
        // unlisted code — 137 (OOM/SIGKILL),
        // signal deaths, codes a newer image might add — stay
        // `Infra { never_started: true }`. This arm PREEMPTS
        // `classify_failed_pod` (the caller returns before reaching it), so
        // narrowing it would silently reclassify kills of the FETCHER; the
        // step's main process never ran either way, so bounded auto-retry is
        // always safe here.
        other => (
            FailureClass::Infra {
                never_started: true,
            },
            format!(
                "workspace fetch init container failed (exit {other}) — the step's \
                 inputs were never provisioned (ADR-0061 s3-feed)"
            ),
        ),
    }
}

/// How long the workspace fetcher of `pod` retried a transient failure
/// before it gave up: [`scarab_workspace_client::retry_window`] of the step
/// timeout the executor stamped on that container
/// ([`scarab_workspace_client::STEP_TIMEOUT_ENV`]). The fetcher reads the same
/// env var through the same parse, so the two cannot disagree; a Pod without
/// it gets the fetcher's own default.
fn fetch_retry_window(pod: &Pod) -> std::time::Duration {
    let stamped = pod
        .spec
        .as_ref()
        .and_then(|s| s.init_containers.as_ref())
        .and_then(|cs| cs.iter().find(|c| c.name == WORKSPACE_INIT_CONTAINER))
        .and_then(|c| c.env.as_ref())
        .and_then(|env| {
            env.iter()
                .find(|e| e.name == scarab_workspace_client::STEP_TIMEOUT_ENV)
        })
        .and_then(|e| e.value.clone());
    scarab_workspace_client::retry_window(scarab_workspace_client::parse_step_timeout_secs(stamped))
}

/// The workspace fetch init container's terminated state (current or
/// `last_state`, so a snapshot taken after the Pod moved on still yields the
/// verdict), whatever its exit code. The single source for both readers: the
/// failure classifier ([`workspace_fetch_failed`]) and the settle-time
/// collision evidence (`Executor::workspace_provisioning`, ticket 2e1a458).
pub(crate) fn workspace_fetch_terminated(
    pod: &Pod,
) -> Option<&k8s_openapi::api::core::v1::ContainerStateTerminated> {
    pod.status
        .as_ref()?
        .init_container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == WORKSPACE_INIT_CONTAINER)
        .and_then(|c| {
            c.state
                .as_ref()
                .and_then(|s| s.terminated.as_ref())
                .or_else(|| c.last_state.as_ref().and_then(|s| s.terminated.as_ref()))
        })
}

/// A FAILED fetch: the exit code plus the container's termination message
/// (the fetcher writes its exit-5 cause there — path + both roots — so the
/// verdict can name what conflicted without a log excavation).
fn workspace_fetch_failed(pod: &Pod) -> Option<(i32, Option<String>)> {
    workspace_fetch_terminated(pod)
        .filter(|t| t.exit_code != 0)
        .map(|t| (t.exit_code, t.message.clone()))
}

/// The step container's terminated `reason` (e.g. `OOMKilled`), current or last.
fn step_terminated_reason(pod: &Pod) -> Option<String> {
    let c = step_container_status(pod)?;
    c.state
        .as_ref()
        .and_then(|s| s.terminated.as_ref())
        .or_else(|| c.last_state.as_ref().and_then(|s| s.terminated.as_ref()))
        .and_then(|t| t.reason.clone())
}

/// The step container's status — by name, falling back to the first (mirrors
/// [`container_exit_code`]'s selection).
fn step_container_status(pod: &Pod) -> Option<&k8s_openapi::api::core::v1::ContainerStatus> {
    let statuses = pod.status.as_ref()?.container_statuses.as_ref()?;
    statuses
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .or_else(|| statuses.first())
}

/// The default for [`K8sExecutor::with_unschedulable_grace_secs`]: long
/// enough for Karpenter or Cluster Autoscaler to launch a node and for it to
/// join (typically 30 to 90 seconds, more for a large instance), short
/// enough that a Pod no node can ever hold fails within minutes.
pub const DEFAULT_UNSCHEDULABLE_GRACE_SECS: u32 = 300;

/// `pod` with its Unschedulable grace stamped on as
/// [`ANNOTATION_UNSCHEDULABLE_GRACE`].
pub(crate) fn with_unschedulable_grace(mut pod: Pod, secs: u32) -> Pod {
    pod.metadata
        .annotations
        .get_or_insert_with(Default::default)
        .insert(ANNOTATION_UNSCHEDULABLE_GRACE.to_string(), secs.to_string());
    pod
}

/// Whether `pod` is still Pending only because the scheduler has no node
/// for it yet, and its grace ([`ANNOTATION_UNSCHEDULABLE_GRACE`]) has not
/// run out at `now_secs` (git-bug 1166c30). On an autoscaling cluster
/// Unschedulable is the first state of every Pod that needs a new node, so
/// failing it at once failed every Run on a node pool scaled to zero before
/// the autoscaler could act. Counted from when `PodScheduled` turned False,
/// else from the Pod's creation. A Pod Pending for another terminal reason
/// (a failed workspace fetch, an unpullable image) is not held.
fn unschedulable_within_grace(pod: &Pod, now_secs: i64) -> bool {
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    if !matches!(phase, None | Some("Pending"))
        || is_unschedulable(pod).is_none()
        || workspace_fetch_failed(pod).is_some()
        || terminal_waiting_class(pod).is_some()
    {
        return false;
    }
    let grace = pod
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_UNSCHEDULABLE_GRACE))
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    if grace == 0 {
        return false;
    }
    let since = pod
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")
        .and_then(|c| c.last_transition_time.as_ref())
        .or(pod.metadata.creation_timestamp.as_ref())
        .map(|t| t.0.as_second());
    match since {
        Some(since) => now_secs < since.saturating_add(i64::from(grace)),
        // No time to count from: keep waiting; the engine's provisioning
        // deadline (30 minutes from claim) bounds it.
        None => true,
    }
}

/// True if the scheduler has verdict-ed the Pod `Unschedulable`
/// (`PodScheduled=False`). The Pod would otherwise sit Pending indefinitely;
/// ADR-0047 treats it as never-started infra churn to self-heal via bounded
/// auto-retry, after [`unschedulable_within_grace`] stops holding it.
fn is_unschedulable(pod: &Pod) -> Option<String> {
    pod.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .into_iter()
        .flatten()
        .find(|c| {
            c.type_ == "PodScheduled"
                && c.status == "False"
                && c.reason.as_deref() == Some("Unschedulable")
        })
        // The condition's `message` is the whole diagnosis — "0/3 nodes are
        // available: 3 Insufficient cpu" is the answer to the operator's actual
        // question, and it is already in hand here. Dropping it (as this
        // returned-bool predicate used to) is what left a demo box reporting
        // `Infra { never_started: true }` and an empty log pane.
        .map(|c| render_cause("Unschedulable", c.message.as_deref()))
}

/// Classify a container (step or native sidecar) stuck in a `waiting` state the
/// kubelet cannot recover from on its own — these keep the Pod `Pending`
/// indefinitely, so we treat them as terminal rather than waiting forever.
/// Returns `None` when no such reason is present (the Pod is legitimately still
/// scheduling / pulling / initializing).
///
/// The split drives retry policy (ADR-0047):
/// - **Config rejection** (bad securityContext, invalid image name, container-
///   config error) is permanent — re-running the identical spec can never
///   succeed — so it is `Config`: fail fast with a developer verdict, no retry.
/// - **Image-pull** failure can be a transient registry/network blip, so it
///   stays `Infra { never_started }` (bounded auto-retry). A genuinely absent
///   image simply exhausts that budget and dead-letters — an operator concern.
///
/// A config reason is definitive and wins over a co-occurring pull reason.
fn terminal_waiting_class(pod: &Pod) -> Option<(FailureClass, String)> {
    let status = pod.status.as_ref()?;
    let mut pull = None;
    for w in status
        .container_statuses
        .iter()
        .flatten()
        .chain(status.init_container_statuses.iter().flatten())
        .filter_map(|c| c.state.as_ref()?.waiting.as_ref())
    {
        let Some(reason) = w.reason.as_deref() else {
            continue;
        };
        if WAITING_CONFIG.contains(&reason) {
            let cause = render_cause(reason, w.message.as_deref());
            return Some((
                FailureClass::Config,
                with_config_hint(pod, cause, w.message.as_deref()),
            ));
        }
        if WAITING_IMAGE_PULL.contains(&reason) {
            pull = Some((
                FailureClass::Infra {
                    never_started: true,
                },
                render_cause(reason, w.message.as_deref()),
            ));
        }
    }
    pull
}

/// What a step author should change, appended to a config rejection the kubelet
/// words for an operator. A step runs `runAsNonRoot` with no user id of its own
/// (the restricted baseline), and the image's user is never overridden: the
/// kubelet refuses an image whose `USER` is a name, since it cannot check that
/// the name is not root (git-bug c87bc8e).
///
/// A Pod Scarab made for BuildKit's process sandbox (git-bug dfa1b5f) whose
/// container the runtime cannot create for want of user namespace support
/// ([`names_user_namespace_support`]) is the operator's to fix, with
/// [`PROCESS_SANDBOX_HINT`]. Another Pod with `hostUsers: false` (an
/// operator's baseline can set it on any step) gets no such hint: the chart
/// value would not change it.
fn with_config_hint(pod: &Pod, cause: String, message: Option<&str>) -> String {
    if message.is_some_and(|m| m.contains("non-numeric user")) {
        return format!("{cause} — {NUMERIC_USER_HINT}");
    }
    if is_process_sandbox_pod(pod) && message.is_some_and(names_user_namespace_support) {
        return format!("{cause} — {PROCESS_SANDBOX_HINT}");
    }
    cause
}

/// The hint for a build step's Pod the node cannot run in a user namespace
/// of its own (git-bug dfa1b5f).
pub const PROCESS_SANDBOX_HINT: &str = "the node cannot run this build step's Pod in a user \
     namespace of its own (hostUsers: false), which BuildKit's process sandbox needs. This \
     cluster cannot run BuildKit's process sandbox: it needs containerd 2.0 or later with runc \
     1.2 or later, Linux 6.3 or later, and volumes that support ID-mapped mounts on the nodes. \
     Set the Scarab chart value `scarab.build.processSandbox: \"off\"` \
     (`SCARAB_BUILDKIT_PROCESS_SANDBOX=off` on the server) to build without it";

/// Whether `pod` is a Pod Scarab made for BuildKit's process sandbox
/// ([`made_for_process_sandbox`]: the reserved annotation, which an author
/// cannot set) that runs in a user namespace of its own (`hostUsers: false`).
fn is_process_sandbox_pod(pod: &Pod) -> bool {
    made_for_process_sandbox(pod) && pod.spec.as_ref().and_then(|s| s.host_users) == Some(false)
}

/// Whether a kubelet or runtime message is about running a Pod in its own
/// user namespace: user namespaces themselves, ID-mapped mounts, the uid or
/// gid map, or the `sysfs` mount a user namespace refuses on some nodes (a
/// kind node: `error mounting "sysfs" to rootfs at "/sys" ... operation not
/// permitted`, measured 2026-12-01).
fn names_user_namespace_support(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "user namespace",
        "usernamespace",
        "userns",
        "idmap",
        "id-mapped",
        "id mapped",
        "uid_map",
        "gid_map",
        "\"sysfs\"",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// The Event reason the kubelet gives when it cannot create a Pod's sandbox.
pub(crate) const FAILED_CREATE_POD_SANDBOX: &str = "FailedCreatePodSandBox";

/// Why a Pod Scarab made for BuildKit's process sandbox (git-bug dfa1b5f)
/// can never start, read from the Pod's `FailedCreatePodSandBox` Events: the
/// kubelet could not create the Pod's sandbox for a reason
/// [`names_user_namespace_support`] matches. The Pod then sits in
/// `ContainerCreating` with no container status to say why, and without this
/// it waits out the engine's provisioning deadline (30 minutes), then is
/// retried as never started, on the same nodes.
///
/// An Event decides a verdict here, so it must be about this Pod's sandbox
/// now, not a failure the kubelet has since got past:
/// - the Pod is still waiting for its sandbox ([`waiting_for_its_sandbox`]):
///   in phase `Pending`, no container of it created, and the kubelet has not
///   reported the sandbox ready;
/// - the Event is about this Pod by its uid (not an earlier Pod of the same
///   name) and is a `Warning` that names the kubelet of the Pod's node as
///   its writer ([`names_the_pods_kubelet`]);
/// - it is the newest `FailedCreatePodSandBox` Event about the Pod, or the
///   kubelet has seen it at least twice (`count`, or `series.count`, 2 or
///   more), so a later attempt with another cause does not hide behind it;
/// - the kubelet last saw it at most [`SANDBOX_EVENT_MAX_AGE_SECS`] before
///   `now` (unix seconds; a clock before the epoch gives no verdict): an
///   older one is likely about an attempt the
///   kubelet has since got past. On a cluster that does not report
///   `PodReadyToStartContainers` (before Kubernetes 1.29), this is what keeps
///   an Event from before the sandbox was made deciding the state of a Pod
///   still pulling its first image.
///
/// `None` for any other Pod, an ordinary step's with `hostUsers: false`
/// included. The failure is [`FailureClass::Config`]: not retried, and its
/// cause names [`PROCESS_SANDBOX_HINT`].
pub(crate) fn user_namespace_sandbox_failure(
    pod: &Pod,
    events: &[k8s_openapi::api::core::v1::Event],
    now: i64,
) -> Option<ExecState> {
    if !is_process_sandbox_pod(pod) || !waiting_for_its_sandbox(pod) {
        return None;
    }
    // A clock before the epoch reads as `i64::MIN` ([`unix_secs`]): no age
    // can be told, so no verdict.
    let oldest = now.checked_sub(SANDBOX_EVENT_MAX_AGE_SECS)?;
    let uid = pod.metadata.uid.as_deref()?;
    let sandbox_events: Vec<&k8s_openapi::api::core::v1::Event> = events
        .iter()
        .filter(|e| e.reason.as_deref() == Some(FAILED_CREATE_POD_SANDBOX))
        .filter(|e| e.involved_object.uid.as_deref() == Some(uid))
        .collect();
    let newest = sandbox_events
        .iter()
        .map(|e| event_last_seen(e))
        .max()
        .flatten();
    let message = sandbox_events
        .iter()
        .filter(|e| e.type_.as_deref() == Some("Warning"))
        .filter(|e| names_the_pods_kubelet(e, pod))
        .filter(|e| event_count(e) >= 2 || event_last_seen(e) >= newest)
        .filter(|e| event_last_seen(e).is_some_and(|seen| seen.as_second() >= oldest))
        .filter_map(|e| e.message.as_deref())
        .find(|m| names_user_namespace_support(m))?;
    Some(ExecState::Failed {
        exit_code: None,
        class: FailureClass::Config,
        cause: Some(format!(
            "{} — {PROCESS_SANDBOX_HINT}",
            render_cause(FAILED_CREATE_POD_SANDBOX, Some(message))
        )),
    })
}

/// How long after the kubelet last saw a `FailedCreatePodSandBox` Event it
/// may still decide a verdict ([`user_namespace_sandbox_failure`]): 5
/// minutes. The kubelet retries a sandbox it cannot create every few seconds
/// and updates the Event each time, so the first poll after the failure sees
/// it well inside that. Later the kubelet's Event rate limit can hold an
/// update back for up to 5 minutes, so a poll then may give no verdict; the
/// engine's provisioning deadline still bounds such a Pod.
const SANDBOX_EVENT_MAX_AGE_SECS: i64 = 5 * 60;

/// How many times the kubelet saw an Event: its `count`, or its
/// `series.count` (an Event written through `events.k8s.io/v1`). An Event
/// with neither was seen once.
fn event_count(e: &k8s_openapi::api::core::v1::Event) -> i32 {
    e.count
        .into_iter()
        .chain(e.series.as_ref().and_then(|s| s.count))
        .max()
        .unwrap_or(1)
}

/// Whether `e` names the kubelet of `pod`'s node as its writer: its
/// `source.component` or its `reportingComponent` is `kubelet`, and its
/// `source.host` is the Pod's `spec.nodeName` when both are set.
///
/// This keeps out Events other controllers write about the Pod. It is not a
/// defence: anyone who may create Events in the step namespace can write
/// one with any source, reason and message.
fn names_the_pods_kubelet(e: &k8s_openapi::api::core::v1::Event, pod: &Pod) -> bool {
    let source = e.source.as_ref();
    let kubelet = source.and_then(|s| s.component.as_deref()) == Some("kubelet")
        || e.reporting_component.as_deref() == Some("kubelet");
    let host = source.and_then(|s| s.host.as_deref());
    let node = pod.spec.as_ref().and_then(|s| s.node_name.as_deref());
    kubelet && host.zip(node).is_none_or(|(host, node)| host == node)
}

/// Whether `pod` is still waiting for the kubelet to create its sandbox: in
/// phase `Pending`, no container of it created (none started
/// ([`any_container_started`]) and none has a `containerID`), and its
/// `PodReadyToStartContainers` condition is not `True`. A Pod whose sandbox
/// the kubelet once failed to create and then created is past the failure,
/// though it may stay `Pending` with no `containerID` while its first image
/// is pulled; the condition (Kubernetes 1.29 and later) says so.
fn waiting_for_its_sandbox(pod: &Pod) -> bool {
    let Some(status) = pod.status.as_ref() else {
        return false;
    };
    let sandbox_ready = status
        .conditions
        .iter()
        .flatten()
        .any(|c| c.type_ == "PodReadyToStartContainers" && c.status == "True");
    status.phase.as_deref() == Some("Pending")
        && !sandbox_ready
        && !any_container_started(pod)
        && status
            .container_statuses
            .iter()
            .flatten()
            .chain(status.init_container_statuses.iter().flatten())
            .all(|c| c.container_id.as_deref().is_none_or(str::is_empty))
}

/// Whether [`user_namespace_sandbox_failure`] is worth an Event read for
/// `pod`: Scarab made it for BuildKit's process sandbox, it is bound to a
/// node (the kubelet creates the sandbox only then), it is still waiting for
/// its sandbox ([`waiting_for_its_sandbox`]), and nothing else decided its
/// state yet. Any other Pod, an ordinary step's with `hostUsers: false`
/// included, costs no Event read.
pub(crate) fn may_have_user_namespace_sandbox_failure(pod: &Pod) -> bool {
    is_process_sandbox_pod(pod)
        && is_bound(pod)
        && waiting_for_its_sandbox(pod)
        && pod_state(pod) == ExecState::Pending
}

/// Whether `pod` is bound to a node: its `nodeName` is set, or its
/// `PodScheduled` condition is `True` (with or without a transition time).
fn is_bound(pod: &Pod) -> bool {
    pod.spec.as_ref().is_some_and(|s| s.node_name.is_some())
        || pod
            .status
            .as_ref()
            .and_then(|s| s.conditions.as_ref())
            .into_iter()
            .flatten()
            .any(|c| c.type_ == "PodScheduled" && c.status == "True")
}

/// Whether any container of `pod`, init and sidecar containers included,
/// has ever started.
pub(crate) fn any_container_started(pod: &Pod) -> bool {
    let Some(status) = &pod.status else {
        return false;
    };
    status
        .container_statuses
        .iter()
        .flatten()
        .chain(status.init_container_statuses.iter().flatten())
        .any(|c| {
            c.restart_count > 0
                || c.state
                    .as_ref()
                    .is_some_and(|s| s.running.is_some() || s.terminated.is_some())
                || c.last_state
                    .as_ref()
                    .is_some_and(|s| s.terminated.is_some())
        })
}

/// The hint for an image whose `USER` is a name.
pub const NUMERIC_USER_HINT: &str = "steps run as non-root, and the kubelet can check only a \
     numeric user: build the image with a numeric non-zero USER (for example `USER 65532`), \
     use an image that has one, or set `security: { run_as_root: true }` where the Environment \
     grants it";

/// Container `waiting` reasons the kubelet can never recover from on its own.
const WAITING_CONFIG: &[&str] = &[
    "CreateContainerConfigError",
    "CreateContainerError",
    "RunContainerError",
    "InvalidImageName",
];

const WAITING_IMAGE_PULL: &[&str] = &["ErrImagePull", "ImagePullBackOff"];

/// Render a backend reason + optional message into the one human line that
/// travels as `ExecState::Failed { cause }` and lands on `attempts.failure_detail`.
///
/// The message is where the *answer* lives — `Unschedulable` alone says nothing,
/// `0/3 nodes are available: 3 Insufficient cpu` says everything — so it is kept
/// whole rather than summarised, only bounded. Bounding matters: a scheduler
/// message enumerating every node of a large cluster is unbounded in principle,
/// and this string is persisted in Postgres and served on the API.
fn render_cause(reason: &str, message: Option<&str>) -> String {
    match message.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!("{reason}: {}", truncate_message(m)),
        None => reason.to_string(),
    }
}

/// Longest backend message kept verbatim. Generous enough for a real
/// `FailedScheduling` verdict across a double-digit node count, short enough
/// that a pathological one cannot bloat the event log or the attempt row.
const MAX_MESSAGE_BYTES: usize = 1024;

fn truncate_message(m: &str) -> String {
    if m.len() <= MAX_MESSAGE_BYTES {
        return m.to_string();
    }
    // Cut on a char boundary, never mid-codepoint.
    let mut end = MAX_MESSAGE_BYTES;
    while end > 0 && !m.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… (truncated)", &m[..end])
}

fn container_exit_code(pod: &Pod) -> Option<i32> {
    // The step's exit code — explicitly the `step` container, never the egress
    // sidecar (ADR-0042). The sidecar is a native sidecar (initContainer), so it
    // is not in `container_statuses`, but selecting by name keeps this correct
    // regardless of ordering or future containers.
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .or_else(|| {
            pod.status
                .as_ref()
                .unwrap()
                .container_statuses
                .as_ref()
                .unwrap()
                .first()
        })?
        .state
        .as_ref()?
        .terminated
        .as_ref()
        .map(|t| t.exit_code)
}
