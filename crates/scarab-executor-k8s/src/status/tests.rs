use super::{
    classify_fetch_exit, latest_warning_message, pod_infra_condition, pod_scheduled_at, pod_state,
    truncate_message, workspace_fetch_failed, MAX_MESSAGE_BYTES, NUMERIC_USER_HINT,
};
use crate::names::{
    ANNOTATION_UNSCHEDULABLE_GRACE, STEP_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
    WORKSPACE_INIT_CONTAINER,
};
use crate::status::settle::{results_settled_state, settled_state};
use k8s_openapi::api::core::v1::Pod;
use scarab_engine::ports::{ExecState, FailureClass};

#[test]
fn pod_state_maps_phases_and_exit_code() {
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
    };

    let with_phase = |phase: &str, exit: Option<i32>| {
        let container_statuses = exit.map(|code| {
            vec![ContainerStatus {
                name: "step".into(),
                state: Some(ContainerState {
                    terminated: Some(ContainerStateTerminated {
                        exit_code: code,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]
        });
        Pod {
            status: Some(PodStatus {
                phase: Some(phase.into()),
                container_statuses,
                ..Default::default()
            }),
            ..Default::default()
        }
    };

    assert_eq!(pod_state(&with_phase("Pending", None)), ExecState::Pending);
    assert_eq!(pod_state(&with_phase("Running", None)), ExecState::Running);
    assert_eq!(
        pod_state(&with_phase("Succeeded", Some(0))),
        ExecState::Succeeded
    );
    // A container exit code is the step's own verdict (ADR-0047).
    assert_eq!(
        pod_state(&with_phase("Failed", Some(1))),
        ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        }
    );
    assert_eq!(pod_state(&with_phase("Unknown", None)), ExecState::Lost);
    // No status yet -> not scheduled -> Pending.
    assert_eq!(pod_state(&Pod::default()), ExecState::Pending);
}

/// The fetcher can FAIL where the doorstop it replaced structurally could not,
/// so a Pod whose workspace was never provisioned must get a verdict instead
/// of sitting `Pending` until the step timeout. A fetch that spent its window
/// on the Depot (exit 6) is `DepotUnavailable` (GH 298); any other transient
/// (exit 1) and a killed fetcher are `Infra { never_started: true }` — the step's process never ran, so no side effect is possible —
/// while exit 2 is `MissingInputs` since ticket
/// e140121 (the full table lives in
/// [`fetch_exit_codes_map_to_the_e140121_table`]; this test pins the two
/// PHASES — Failed and still-Pending — sharing the classification).
#[test]
fn a_failed_workspace_fetch_is_never_started_infra_not_a_hang() {
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStateWaiting, ContainerStatus, PodStatus,
    };
    let fetch_exited = |code: i32| ContainerStatus {
        name: WORKSPACE_INIT_CONTAINER.into(),
        state: Some(ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code: code,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    // The step container exists but never ran — it is `waiting: PodInitializing`.
    let step_waiting = ContainerStatus {
        name: STEP_CONTAINER.into(),
        state: Some(ContainerState {
            waiting: Some(ContainerStateWaiting {
                reason: Some("PodInitializing".into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let pod = |phase: &str, code: i32| Pod {
        status: Some(PodStatus {
            phase: Some(phase.into()),
            container_statuses: Some(vec![step_waiting.clone()]),
            init_container_statuses: Some(vec![fetch_exited(code)]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let never_started = |fetch_exit: i32| ExecState::Failed {
        exit_code: None,
        class: FailureClass::Infra {
            never_started: true,
        },
        // The cause names the failed fetch and its exit (4cf03d7).
        cause: Some(format!(
            "workspace fetch init container failed (exit {fetch_exit}) — \
             the step's inputs were never provisioned (ADR-0061 s3-feed)"
        )),
    };
    // A killed fetcher (137) is never-started infra: bounded auto-retry.
    assert_eq!(pod_state(&pod("Failed", 137)), never_started(137));
    // And before the phase flips: an init container that exited non-zero under
    // `restartPolicy: Never` is never retried, so there is nothing to wait for.
    assert_eq!(pod_state(&pod("Pending", 137)), never_started(137));
    // Exit 1 (a local fault, a torn read) is never-started infra as before:
    // it uses an attempt, and is not blamed on the Depot.
    assert_eq!(pod_state(&pod("Failed", 1)), never_started(1));
    assert_eq!(pod_state(&pod("Pending", 1)), never_started(1));
    let depot = scarab_workspace_client::EXIT_FETCH_DEPOT_UNAVAILABLE;
    // The Depot's own exit is its class (GH 298), in both phases. With no
    // step timeout stamped the window is the fetcher's own default, 30s.
    let depot_unavailable = |window_secs: u64| ExecState::Failed {
        exit_code: None,
        class: FailureClass::DepotUnavailable,
        cause: Some(format!(
            "workspace service (Data Depot) unreachable or failing for {window_secs}s; the \
             step's inputs were not fetched (transient)"
        )),
    };
    assert_eq!(pod_state(&pod("Failed", depot)), depot_unavailable(30));
    assert_eq!(pod_state(&pod("Pending", depot)), depot_unavailable(30));
    // The window named is the one the fetcher waited: a tenth of the step
    // timeout the executor stamped on the fetch container.
    let stamped = |timeout_secs: &str| {
        let mut p = pod("Pending", depot);
        p.spec = Some(k8s_openapi::api::core::v1::PodSpec {
            init_containers: Some(vec![k8s_openapi::api::core::v1::Container {
                name: WORKSPACE_INIT_CONTAINER.into(),
                env: Some(vec![k8s_openapi::api::core::v1::EnvVar {
                    name: scarab_workspace_client::STEP_TIMEOUT_ENV.into(),
                    value: Some(timeout_secs.into()),
                    ..Default::default()
                }]),
                ..Default::default()
            }]),
            ..Default::default()
        });
        p
    };
    assert_eq!(pod_state(&stamped("120")), depot_unavailable(12));
    assert_eq!(pod_state(&stamped("7200")), depot_unavailable(60));
    // A fetcher that SUCCEEDED is not a failure signal.
    assert_eq!(pod_state(&pod("Pending", 0)), ExecState::Pending);
    // Exit 2 stopped being infra (ticket e140121): NotFound-only means the
    // snapshot is gone from every tier — MissingInputs, one attempt, and
    // the cause names the recovery that exists (Rerun/Retry widening).
    match pod_state(&pod("Failed", 2)) {
        ExecState::Failed {
            class: FailureClass::MissingInputs,
            cause: Some(cause),
            ..
        } => assert!(
            cause.contains("Rerun/Retry") && cause.contains("evicted"),
            "the cause must name the recovery: {cause}"
        ),
        other => panic!("fetch exit 2 must classify MissingInputs, got {other:?}"),
    }
}

/// The e140121 exit-code table at the fn grain, both phases sharing it via
/// `classify_fetch_exit`. Mutations killed: 2→Infra burns 3 pods on
/// evicted content then dead-letters a run the operator cannot fix;
/// 4→Infra grinds a broken deployment against the auto-retry budget;
/// 3→Config makes an EXPIRED token permanent when the next attempt's
/// fresh mint would have healed it; and any unlisted code (137!) leaving
/// `Infra{never_started: true}` is pinned because this classification
/// PREEMPTS `classify_failed_pod` — narrowing the default arm would
/// silently reclassify kills of the fetcher.
#[test]
fn fetch_exit_codes_map_to_the_e140121_table() {
    use scarab_workspace_client as wc;
    let infra = FailureClass::Infra {
        never_started: true,
    };
    let window = std::time::Duration::from_secs(60);
    // 1: transient for the whole in-Pod window on anything but the Depot
    // (a full disk, a torn read): never-started infra, uses an attempt.
    let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_TRANSIENT, None, window);
    assert_eq!(class, infra);
    assert!(cause.contains("exit 1"), "{cause}");
    // 6: the Depot itself unavailable for the whole window — its own class
    // (GH 298), and a cause naming the Depot and the window, not the inputs.
    let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_DEPOT_UNAVAILABLE, None, window);
    assert_eq!(class, FailureClass::DepotUnavailable);
    assert!(
        cause.contains("Data Depot") && cause.contains("60s") && cause.contains("transient"),
        "{cause}"
    );
    assert!(!cause.contains("never provisioned"), "{cause}");
    // 2: gone from every tier.
    let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_MISSING_INPUTS, None, window);
    assert_eq!(class, FailureClass::MissingInputs);
    assert!(cause.contains("Rerun/Retry"), "{cause}");
    // 3: denied — infra (a fresh attempt mints a fresh token), cause
    // names the token's exp story so persistent skew is diagnosable.
    let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_DENIED, None, window);
    assert_eq!(class, infra);
    assert!(
        cause.contains("token") && cause.contains("24h"),
        "the auth cause must name the credential and its exp: {cause}"
    );
    // 4: env/skew permanents — Config, fail fast.
    let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_CONFIG, None, window);
    assert_eq!(class, FailureClass::Config);
    assert!(cause.contains("skew"), "{cause}");
    // 5 (ticket 2e1a458): a fan-in type conflict — Config, fail fast,
    // and the cause carries the fetcher's own termination message (path
    // + both roots) when it is there.
    let (class, cause) = classify_fetch_exit(
        wc::EXIT_FETCH_INPUT_CONFLICT,
        Some("workspace input conflict: type conflict at \"dist\": root[0] … root[1] …"),
        window,
    );
    assert_eq!(class, FailureClass::Config);
    assert!(
        cause.contains("dist") && cause.contains("root[0]") && cause.contains("root[1]"),
        "the exit-5 cause must carry the message naming path + both roots: {cause}"
    );
    let (class, cause) = classify_fetch_exit(wc::EXIT_FETCH_INPUT_CONFLICT, None, window);
    assert_eq!(
        class,
        FailureClass::Config,
        "exit 5 is Config even without a message"
    );
    assert!(cause.contains("inputs:"), "{cause}");
    // PINNED default: 137 (OOM/SIGKILL of the fetcher) and unknown codes
    // stay never-started infra.
    for code in [137, 42, 255] {
        assert_eq!(
            classify_fetch_exit(code, None, window).0,
            infra,
            "exit {code}"
        );
    }
}

/// The narrowness of `workspace_fetch_failed` is load-bearing: the egress
/// barrier and the results sidecar are ALSO `init_container_statuses` entries,
/// they are terminated by the kubelet when the Pod ends, and they routinely
/// exit non-zero (137) for a step that ran and produced a real verdict.
/// Reading them as provisioning failures would report `never_started: true`
/// for a step that had side effects — the one thing that classification exists
/// to get right (ADR-0047).
#[test]
fn a_dying_sidecar_is_not_a_failed_workspace_fetch() {
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateTerminated, ContainerStatus, PodStatus,
    };
    let killed = |name: &str| ContainerStatus {
        name: name.into(),
        state: Some(ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code: 137,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let pod = Pod {
        status: Some(PodStatus {
            phase: Some("Failed".into()),
            container_statuses: Some(vec![ContainerStatus {
                name: STEP_CONTAINER.into(),
                state: Some(ContainerState {
                    terminated: Some(ContainerStateTerminated {
                        exit_code: 1,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            init_container_statuses: Some(vec![
                killed(WORKSPACE_EGRESS_CONTAINER),
                killed("scarab-results-egress"),
                killed("service-0"),
                // The fetcher itself SUCCEEDED.
                ContainerStatus {
                    name: WORKSPACE_INIT_CONTAINER.into(),
                    state: Some(ContainerState {
                        terminated: Some(ContainerStateTerminated {
                            exit_code: 0,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(workspace_fetch_failed(&pod).is_none());
    assert_eq!(
        pod_state(&pod),
        ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        },
        "the step's own verdict, not a sidecar's exit code"
    );
}

#[test]
fn pod_state_fails_fast_on_terminal_waiting_reason() {
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateWaiting, ContainerStatus, PodStatus,
    };

    // The kubelet's `message` alongside the reason — the sentence that says
    // WHICH image or WHICH setting, and the whole reason this fixture carries
    // one: a reason without its message is a diagnosis an operator cannot act
    // on (ADR-0068).
    let waiting_with = |reason: &str, message: Option<&str>| Pod {
        status: Some(PodStatus {
            // A stuck container keeps the Pod in Pending.
            phase: Some("Pending".into()),
            container_statuses: Some(vec![ContainerStatus {
                name: "step".into(),
                state: Some(ContainerState {
                    waiting: Some(ContainerStateWaiting {
                        reason: Some(reason.into()),
                        message: message.map(Into::into),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let waiting = |reason: &str| waiting_with(reason, None);

    // Un-recoverable container/image errors surface as a terminal failure so
    // the run does not hang forever (and the log tail stops retrying). The
    // class splits by whether re-running the identical spec could ever help.

    // Permanent config/admission rejections: fail fast as a developer
    // verdict (`Config`), never auto-retried (ADR-0047).
    for reason in [
        "CreateContainerConfigError",
        "CreateContainerError",
        "RunContainerError",
        "InvalidImageName",
    ] {
        assert_eq!(
            pod_state(&waiting(reason)),
            ExecState::Failed {
                exit_code: None,
                class: FailureClass::Config,
                cause: Some(reason.to_string()),
            },
            "{reason} is a permanent config rejection, and names itself"
        );
    }

    // git-bug c87bc8e: an image whose USER is a name fails under the
    // non-root baseline. The failure keeps the kubelet's words and says
    // what to change: a numeric user. The image's user is not overridden.
    let named_user = "container has runAsNonRoot and image has non-numeric user \
                      (curl_user), cannot verify user is non-root (pod: \"scarab-x\", \
                      container: step)";
    let ExecState::Failed { class, cause, .. } = pod_state(&waiting_with(
        "CreateContainerConfigError",
        Some(named_user),
    )) else {
        panic!("a named USER is a terminal failure");
    };
    assert_eq!(class, FailureClass::Config);
    assert_eq!(
        cause.as_deref(),
        Some(format!("CreateContainerConfigError: {named_user} — {NUMERIC_USER_HINT}").as_str())
    );
    assert!(NUMERIC_USER_HINT.contains("numeric"));
    // Any other config rejection carries no such hint.
    let ExecState::Failed { cause, .. } = pod_state(&waiting_with(
        "CreateContainerConfigError",
        Some("secret \"db\" not found"),
    )) else {
        panic!("terminal");
    };
    assert_eq!(
        cause.as_deref(),
        Some("CreateContainerConfigError: secret \"db\" not found")
    );

    // Image-pull failures may be a transient registry/network blip: the main
    // process never ran, so never-started infra — safe to bounded-auto-retry.
    for reason in ["ErrImagePull", "ImagePullBackOff"] {
        // The message names the image that could not be pulled. Without it
        // the operator is told only that "infra" failed, which on a demo box
        // is indistinguishable from a node being too small — the exact
        // confusion ADR-0068 exists to end.
        let message = "Back-off pulling image \"ghcr.io/acme/builder:v9\"";
        assert_eq!(
            pod_state(&waiting_with(reason, Some(message))),
            ExecState::Failed {
                exit_code: None,
                class: FailureClass::Infra {
                    never_started: true
                },
                cause: Some(format!("{reason}: {message}")),
            },
            "{reason} is (possibly transient) never-started infra, and names the image"
        );
    }

    // A benign transient wait (e.g. still pulling) stays Pending.
    assert_eq!(pod_state(&waiting("ContainerCreating")), ExecState::Pending);
    assert_eq!(pod_state(&waiting("PodInitializing")), ExecState::Pending);
}

/// One fixture per ADR-0047 classification rule.
/// The observer's read of a Pod (ADR-0068). Pure over a fixture, like
/// `pod_state` — the observer must never be able to change a verdict, and
/// keeping this a total function of the Pod is what makes that structural
/// rather than a promise.
mod infra_condition {
    use super::*;
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateRunning, ContainerStateWaiting, ContainerStatus, Event,
        PodCondition, PodStatus,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    fn pod(status: PodStatus) -> Pod {
        Pod {
            status: Some(status),
            ..Default::default()
        }
    }

    fn waiting(name: &str, reason: &str, message: Option<&str>) -> ContainerStatus {
        ContainerStatus {
            name: name.into(),
            state: Some(ContainerState {
                waiting: Some(ContainerStateWaiting {
                    reason: Some(reason.into()),
                    message: message.map(Into::into),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A running Pod has nothing to narrate. This is the common case and it
    /// must stay silent, or the observer would append on every healthy step.
    #[test]
    fn a_running_pod_reports_no_condition() {
        let p = pod(PodStatus {
            phase: Some("Running".into()),
            container_statuses: Some(vec![ContainerStatus {
                name: "step".into(),
                state: Some(ContainerState {
                    running: Some(ContainerStateRunning { started_at: None }),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        });
        assert_eq!(pod_infra_condition(&p), None);
    }

    /// The scheduler's verdict carries its message — "0/3 nodes are
    /// available: 3 Insufficient cpu" is the answer to the operator's actual
    /// question, and the reason alone is not.
    #[test]
    fn an_unschedulable_pod_reports_the_scheduler_message() {
        let p = pod(PodStatus {
            phase: Some("Pending".into()),
            conditions: Some(vec![PodCondition {
                type_: "PodScheduled".into(),
                status: "False".into(),
                reason: Some("Unschedulable".into()),
                message: Some("0/3 nodes are available: 3 Insufficient cpu.".into()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        let c = pod_infra_condition(&p).expect("a condition");
        assert_eq!(c.reason, "Unschedulable");
        assert_eq!(
            c.message.as_deref(),
            Some("0/3 nodes are available: 3 Insufficient cpu.")
        );
    }

    /// A scheduler rejection explains everything downstream of it, so it
    /// wins over a container that is merely still waiting to be created.
    #[test]
    fn the_scheduler_verdict_outranks_a_waiting_container() {
        let p = pod(PodStatus {
            phase: Some("Pending".into()),
            conditions: Some(vec![PodCondition {
                type_: "PodScheduled".into(),
                status: "False".into(),
                reason: Some("Unschedulable".into()),
                message: Some("insufficient memory".into()),
                ..Default::default()
            }]),
            container_statuses: Some(vec![waiting("step", "ContainerCreating", None)]),
            ..Default::default()
        });
        assert_eq!(pod_infra_condition(&p).unwrap().reason, "Unschedulable");
    }

    /// A BENIGN wait is reported too. `ContainerCreating` has no terminal
    /// classifier at all, so a mount that never completes burns the full
    /// step timeout in silence today — making the waiting visible is the
    /// whole point. Deciding it is fatal remains `pod_state`'s job.
    #[test]
    fn a_benign_wait_is_still_narrated() {
        let p = pod(PodStatus {
            phase: Some("Pending".into()),
            container_statuses: Some(vec![waiting("step", "ContainerCreating", None)]),
            ..Default::default()
        });
        let c = pod_infra_condition(&p).expect("a benign wait is still a condition");
        assert_eq!(c.reason, "ContainerCreating");
        assert_eq!(c.message, None, "the kubelet often gives no message here");
    }

    /// An init container holds the Pod exactly as the step container does —
    /// the workspace fetcher and the clone step both run there, so missing
    /// them would blind the observer to a whole class of stall.
    #[test]
    fn an_init_container_wait_is_reported() {
        let p = pod(PodStatus {
            phase: Some("Pending".into()),
            init_container_statuses: Some(vec![waiting(
                "scarab-workspace-fetch",
                "ImagePullBackOff",
                Some("Back-off pulling image \"ghcr.io/acme/wsfetch:v2\""),
            )]),
            ..Default::default()
        });
        let c = pod_infra_condition(&p).expect("a condition");
        assert_eq!(c.reason, "ImagePullBackOff");
        assert!(c.message.unwrap().contains("wsfetch:v2"));
    }

    fn warning(reason: &str, message: &str, seen: i64) -> Event {
        Event {
            type_: Some("Warning".into()),
            reason: Some(reason.into()),
            message: Some(message.into()),
            last_timestamp: Some(Time(
                k8s_openapi::jiff::Timestamp::from_second(seen).unwrap(),
            )),
            ..Default::default()
        }
    }

    /// Seen on a real run: a Pod was `Unschedulable`, got a node, then sat in
    /// `PodInitializing` (no status message), and the observer reported
    /// `PodInitializing: 0/14 nodes are available …` because the stale
    /// `FailedScheduling` was still the Pod's newest Warning. Once the Pod
    /// is scheduled, scheduler events and events from before the binding
    /// are not its message.
    #[test]
    fn a_scheduled_pod_does_not_take_a_stale_scheduler_message() {
        let p = pod(PodStatus {
            phase: Some("Pending".into()),
            conditions: Some(vec![PodCondition {
                type_: "PodScheduled".into(),
                status: "True".into(),
                last_transition_time: Some(Time(
                    k8s_openapi::jiff::Timestamp::from_second(1_000).unwrap(),
                )),
                ..Default::default()
            }]),
            init_container_statuses: Some(vec![waiting(
                "scarab-workspace-fetch",
                "PodInitializing",
                None,
            )]),
            ..Default::default()
        });
        let condition = pod_infra_condition(&p).expect("a condition");
        assert_eq!(condition.reason, "PodInitializing");
        let bound = pod_scheduled_at(&p);
        assert!(bound.is_some(), "the binding time is read from the Pod");

        let scheduler = warning(
            "FailedScheduling",
            "0/14 nodes are available: 12 node(s) had untolerated taint(s).",
            990,
        );
        let earlier = warning("BackOff", "an event from before the binding", 995);
        assert_eq!(
            latest_warning_message(vec![scheduler.clone(), earlier], bound),
            None,
            "no Warning from after the binding: no message"
        );

        let mount = warning(
            "FailedMount",
            "MountVolume.SetUp failed for volume \"ws\"",
            1_010,
        );
        assert_eq!(
            latest_warning_message(vec![scheduler.clone(), mount], bound).as_deref(),
            Some("MountVolume.SetUp failed for volume \"ws\""),
            "a Warning after the binding is the message"
        );

        // While unscheduled the scheduler's event is the diagnosis.
        assert_eq!(
            latest_warning_message(vec![scheduler], None).as_deref(),
            Some("0/14 nodes are available: 12 node(s) had untolerated taint(s).")
        );
    }

    /// A backend message is bounded before it is stored. A `FailedScheduling`
    /// verdict enumerating every node of a large cluster is unbounded in
    /// principle, and this string is persisted and served on the API.
    #[test]
    fn an_enormous_message_is_truncated() {
        let huge = "x".repeat(MAX_MESSAGE_BYTES * 3);
        let p = pod(PodStatus {
            phase: Some("Pending".into()),
            container_statuses: Some(vec![waiting("step", "ErrImagePull", Some(&huge))]),
            ..Default::default()
        });
        let message = pod_infra_condition(&p).unwrap().message.unwrap();
        assert!(
            message.len() < MAX_MESSAGE_BYTES + 32,
            "message was not bounded: {} bytes",
            message.len()
        );
        assert!(message.ends_with("… (truncated)"));
    }

    /// Truncation cuts on a char boundary — a multi-byte codepoint spanning
    /// the limit must not panic or produce invalid UTF-8.
    #[test]
    fn truncation_never_splits_a_codepoint() {
        let m = "é".repeat(MAX_MESSAGE_BYTES);
        let out = truncate_message(&m);
        assert!(out.ends_with("… (truncated)"));
        assert!(out.is_char_boundary(out.len()));
    }
}

mod failure_classification {
    use super::*;
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus,
        PodCondition, PodStatus,
    };

    fn class_of(pod: &Pod) -> FailureClass {
        match pod_state(pod) {
            ExecState::Failed { class, .. } => class,
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    fn failed_pod(reason: Option<&str>, container: Option<ContainerStatus>) -> Pod {
        Pod {
            status: Some(PodStatus {
                phase: Some("Failed".into()),
                reason: reason.map(String::from),
                container_statuses: container.map(|c| vec![c]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn terminated(exit_code: i32, reason: Option<&str>) -> ContainerStatus {
        ContainerStatus {
            name: STEP_CONTAINER.into(),
            state: Some(ContainerState {
                terminated: Some(ContainerStateTerminated {
                    exit_code,
                    reason: reason.map(String::from),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn deadline_exceeded_is_timeout() {
        let pod = failed_pod(Some("DeadlineExceeded"), Some(terminated(137, None)));
        assert_eq!(class_of(&pod), FailureClass::Timeout);
    }

    /// git-bug cfb5edb: the Pod deadline covers provisioning as well as
    /// the step, so a Pod killed at it before its step container ran
    /// never started; its timeout was not used.
    #[test]
    fn deadline_exceeded_before_the_step_ran_is_never_started_infra() {
        let pod = failed_pod(Some("DeadlineExceeded"), None);
        assert_eq!(
            class_of(&pod),
            FailureClass::Infra {
                never_started: true
            }
        );
    }

    #[test]
    fn oom_kill_is_post_start_infra_despite_exit_code() {
        let pod = failed_pod(None, Some(terminated(137, Some("OOMKilled"))));
        assert_eq!(
            class_of(&pod),
            FailureClass::Infra {
                never_started: false
            },
            "the platform killed the process — not the step's verdict"
        );
    }

    #[test]
    fn evicted_while_running_is_post_start_infra() {
        // An evicted Pod whose step container had started (terminated state
        // exists) — a side effect may have occurred.
        let pod = failed_pod(Some("Evicted"), Some(terminated(137, None)));
        assert_eq!(
            class_of(&pod),
            FailureClass::Infra {
                never_started: false
            }
        );
    }

    #[test]
    fn evicted_before_start_is_never_started_infra() {
        // Evicted with no container ever started: no side effect possible.
        let pod = failed_pod(Some("Evicted"), None);
        assert_eq!(
            class_of(&pod),
            FailureClass::Infra {
                never_started: true
            }
        );
    }

    /// A Pod deleted from outside (a node drain, a preemption) whose step
    /// traps SIGTERM and exits 2 reports a code that is not its verdict:
    /// post-start infra, so an allowed failure cannot turn the Run green.
    /// A step that had exited before the delete keeps its own verdict.
    #[test]
    fn a_step_stopped_from_outside_is_infra_not_its_exit_code() {
        let at = |s: i64| {
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::from_second(s).expect("valid timestamp"),
            )
        };
        let exited = |finished: Option<i64>| {
            let mut c = terminated(2, Some("Error"));
            if let Some(t) = c.state.as_mut().and_then(|s| s.terminated.as_mut()) {
                t.finished_at = finished.map(at);
            }
            c
        };
        // Delete requested at 1000 (deletionTimestamp 1600, grace 600).
        let deleted = |finished: Option<i64>| {
            let mut pod = failed_pod(None, Some(exited(finished)));
            pod.metadata.deletion_timestamp = Some(at(1600));
            pod.metadata.deletion_grace_period_seconds = Some(600);
            pod
        };
        let post_start = FailureClass::Infra {
            never_started: false,
        };
        assert_eq!(class_of(&deleted(Some(1005))), post_start);
        assert_eq!(class_of(&deleted(None)), post_start);
        assert_eq!(
            class_of(&deleted(Some(990))),
            FailureClass::Step,
            "it exited on its own before the delete"
        );
        assert_eq!(
            class_of(&deleted(Some(1000))),
            post_start,
            "a finish in the same second as the request counts as after it"
        );
        assert_eq!(class_of(&deleted(Some(999))), FailureClass::Step);

        // A graceful node shutdown with no DisruptionTarget condition is not
        // seen: the exit code decides.
        let shutdown = failed_pod(Some("Terminated"), Some(exited(Some(1005))));
        assert_eq!(class_of(&shutdown), FailureClass::Step);

        let mut disrupted = failed_pod(None, Some(exited(Some(2005))));
        disrupted.status.as_mut().unwrap().conditions = Some(vec![PodCondition {
            type_: "DisruptionTarget".into(),
            status: "True".into(),
            reason: Some("PreemptionByScheduler".into()),
            last_transition_time: Some(at(2000)),
            ..Default::default()
        }]);
        assert_eq!(class_of(&disrupted), post_start);
        let ExecState::Failed { exit_code, .. } = pod_state(&disrupted) else {
            panic!("expected Failed");
        };
        assert_eq!(exit_code, Some(2), "the code is still recorded");
    }

    #[test]
    fn verdictless_failed_snapshot_defers_classification() {
        // phase=Failed but the kubelet hasn't written the verdict yet (no
        // reason, no exit code, no terminated state) — classification is
        // deferred to the next poll rather than misread (observed on k3s
        // enforcing activeDeadlineSeconds).
        let pod = failed_pod(None, None);
        assert_eq!(pod_state(&pod), ExecState::Pending);
    }

    /// git-bug cfb5edb: the same deferred snapshot of a step that DID run
    /// (here the kubelet lost the container) reports Running, not
    /// Pending. Pending tells the engine the step never started, and an
    /// attempt still Pending at its provisioning deadline is retried
    /// automatically as never started, so a step that ran would run
    /// again.
    #[test]
    fn a_deferred_snapshot_of_a_step_that_ran_reports_running() {
        let pod = failed_pod(None, Some(terminated(137, Some("ContainerStatusUnknown"))));
        assert_eq!(pod_state(&pod), ExecState::Running);
    }

    #[test]
    fn running_container_counts_as_started() {
        // Failed phase but the container status still shows `running`
        // (point-in-time race): post-start.
        let container = ContainerStatus {
            name: STEP_CONTAINER.into(),
            state: Some(ContainerState {
                running: Some(ContainerStateRunning::default()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pod = failed_pod(Some("Evicted"), Some(container));
        assert_eq!(
            class_of(&pod),
            FailureClass::Infra {
                never_started: false
            }
        );
    }

    #[test]
    fn unschedulable_is_never_started_infra() {
        let pod = Pod {
            status: Some(PodStatus {
                phase: Some("Pending".into()),
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: "False".into(),
                    reason: Some("Unschedulable".into()),
                    message: Some("0/3 nodes are available: 3 Insufficient cpu.".into()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            pod_state(&pod),
            ExecState::Failed {
                exit_code: None,
                class: FailureClass::Infra {
                    never_started: true
                },
                // The scheduler's own message, carried through verbatim: it
                // is the answer to "why", and the class alone is not.
                cause: Some("Unschedulable: 0/3 nodes are available: 3 Insufficient cpu.".into()),
            }
        );
    }

    /// git-bug 1166c30: on a node pool scaled to zero the scheduler calls
    /// every new Pod Unschedulable until the autoscaler's node joins. The
    /// Pod waits out its grace (counted from PodScheduled=False), then
    /// fails with the scheduler's message as before. No grace stamped (a
    /// Pod from before the setting) or a grace of 0 fails at once.
    #[test]
    fn an_unschedulable_pod_waits_out_its_grace_for_a_new_node() {
        use k8s_openapi::api::core::v1::ContainerStateWaiting;
        const NOW: i64 = 1_800_000_000;
        let at = |s: i64| {
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::from_second(s).expect("valid timestamp"),
            )
        };
        let waiting = |since: Option<i64>, grace: Option<&str>| {
            let mut pod = Pod {
                status: Some(PodStatus {
                    phase: Some("Pending".into()),
                    conditions: Some(vec![PodCondition {
                        type_: "PodScheduled".into(),
                        status: "False".into(),
                        reason: Some("Unschedulable".into()),
                        message: Some(
                            "0/9 nodes are available: 9 node(s) had untolerated taint(s).".into(),
                        ),
                        last_transition_time: since.map(at),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            };
            pod.metadata.creation_timestamp = Some(at(NOW - 1_000));
            if let Some(g) = grace {
                pod.metadata.annotations =
                    Some([(ANNOTATION_UNSCHEDULABLE_GRACE.into(), g.into())].into());
            }
            pod
        };
        let failed = |s: ExecState| matches!(s, ExecState::Failed { .. });

        // Within the grace: still Pending, through both verdict paths.
        let fresh = waiting(Some(NOW - 30), Some("300"));
        assert_eq!(results_settled_state(&fresh, NOW), ExecState::Pending);
        assert_eq!(settled_state(&fresh, true, NOW), ExecState::Pending);
        // Past it: the scheduler's message, as before.
        match results_settled_state(&waiting(Some(NOW - 301), Some("300")), NOW) {
            ExecState::Failed { cause, .. } => assert_eq!(
                cause.as_deref(),
                Some("Unschedulable: 0/9 nodes are available: 9 node(s) had untolerated taint(s).")
            ),
            other => panic!("expected Failed, got {other:?}"),
        }
        // No transition time: counted from the Pod's creation (NOW-1000).
        assert!(failed(results_settled_state(
            &waiting(None, Some("300")),
            NOW
        )));
        assert_eq!(
            results_settled_state(&waiting(None, Some("1200")), NOW),
            ExecState::Pending
        );
        // No grace stamped, an unreadable one, or 0: fails at once.
        for grace in [None, Some("soon"), Some("0")] {
            assert!(
                failed(results_settled_state(&waiting(Some(NOW - 1), grace), NOW)),
                "{grace:?}"
            );
        }
        // Another terminal Pending reason is not held by the grace.
        let mut bad_image = waiting(Some(NOW - 1), Some("300"));
        bad_image.status.as_mut().unwrap().container_statuses = Some(vec![ContainerStatus {
            name: STEP_CONTAINER.into(),
            state: Some(ContainerState {
                waiting: Some(ContainerStateWaiting {
                    reason: Some("InvalidImageName".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }]);
        assert!(failed(results_settled_state(&bad_image, NOW)));
    }

    #[test]
    fn scheduled_pending_pod_stays_pending() {
        // PodScheduled=True (or no verdict yet) must NOT fail the step.
        let pod = Pod {
            status: Some(PodStatus {
                phase: Some("Pending".into()),
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: "True".into(),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(pod_state(&pod), ExecState::Pending);
    }
}

/// A Pod stuck in deletion past its deletion time and a margin, or in
/// phase `Unknown` (its node lost) for longer than the node-lost bound,
/// no longer counts as one that may run; before then it does.
/// Kills: a consumer Pod stuck Terminating or on a lost node that held
/// its Run's Service and NetworkPolicy, and kept the sweep from
/// removing them, forever (git-bug 4f40f09).
#[test]
fn a_stuck_pod_stops_counting_once_its_bounds_pass() {
    use k8s_openapi::api::core::v1::{PodCondition, PodStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    let at = |secs: i64| Time(k8s_openapi::jiff::Timestamp::from_second(secs).unwrap());
    let mut deleting = Pod {
        status: Some(PodStatus {
            phase: Some("Running".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    deleting.metadata.deletion_timestamp = Some(at(1_000));
    assert!(crate::status::pod_may_still_run(&deleting, 1_000));
    assert!(crate::status::pod_may_still_run(&deleting, 1_000 + 120));
    assert!(!crate::status::pod_may_still_run(&deleting, 1_000 + 121));

    let lost = Pod {
        status: Some(PodStatus {
            phase: Some("Unknown".into()),
            conditions: Some(vec![PodCondition {
                type_: "Ready".into(),
                status: "Unknown".into(),
                last_transition_time: Some(at(1_000)),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(crate::status::pod_may_still_run(&lost, 1_000 + 600));
    assert!(!crate::status::pod_may_still_run(&lost, 1_000 + 601));

    // Lost with no Ready condition: the bound runs from its start, or
    // from its creation.
    let mut bare = Pod {
        status: Some(PodStatus {
            phase: Some("Unknown".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    bare.metadata.creation_timestamp = Some(at(2_000));
    assert!(crate::status::pod_may_still_run(&bare, 2_000 + 600));
    assert!(!crate::status::pod_may_still_run(&bare, 2_000 + 601));
    bare.status.as_mut().unwrap().start_time = Some(at(3_000));
    assert!(crate::status::pod_may_still_run(&bare, 3_000 + 600));
    assert!(!crate::status::pod_may_still_run(&bare, 3_000 + 601));

    // Started long ago and lost a moment ago, with no Ready condition: the
    // bound runs from its newest condition change, not from its start.
    let late = Pod {
        status: Some(PodStatus {
            phase: Some("Unknown".into()),
            start_time: Some(at(1_000)),
            conditions: Some(vec![
                PodCondition {
                    type_: "PodScheduled".into(),
                    status: "True".into(),
                    last_transition_time: Some(at(1_000)),
                    ..Default::default()
                },
                PodCondition {
                    type_: "ContainersReady".into(),
                    status: "Unknown".into(),
                    last_transition_time: Some(at(50_000)),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }),
        ..Default::default()
    };
    assert!(crate::status::pod_may_still_run(&late, 50_000 + 600));
    assert!(!crate::status::pod_may_still_run(&late, 50_000 + 601));
}

/// git-bug dfa1b5f: a Pod Scarab made for BuildKit's process sandbox (its
/// reserved annotation, `hostUsers: false`) that the node cannot run fails
/// at once, not after the engine's 30-minute provisioning deadline, and is
/// not retried: the same nodes refuse it again. The cause keeps the
/// kubelet's words and names the chart value that turns BuildKit's process
/// sandbox off. Any other Pod, `hostUsers: false` or not, is not read.
mod user_namespace_sandbox {
    use super::super::{
        may_have_user_namespace_sandbox_failure, pod_state, PROCESS_SANDBOX_HINT,
        SANDBOX_EVENT_MAX_AGE_SECS,
    };
    use crate::names::ANNOTATION_BUILDKIT_SUBID;
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateWaiting, ContainerStatus, Event, EventSeries, EventSource,
        ObjectReference, Pod, PodCondition, PodSpec, PodStatus,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
    use scarab_engine::ports::{ExecState, FailureClass};

    /// kind's node (2026-12-01): runc cannot mount sysfs in the Pod's user
    /// namespace, so the sandbox is never created.
    const SYSFS: &str = "Failed to create pod sandbox: rpc error: code = Unknown desc = \
        failed to create containerd task: failed to create shim task: OCI runtime create \
        failed: runc create failed: unable to start container process: error during \
        container init: error mounting \"sysfs\" to rootfs at \"/sys\": mount sysfs:/sys \
        (via /proc/self/fd/7), flags: 0xf: operation not permitted";

    /// A network plugin's sandbox failure: not about user namespaces.
    const CNI: &str = "Failed to create pod sandbox: plugin type=\"aws-cni\" failed (add): \
        add cmd: failed to assign an IP address to container";

    /// A scheduled Pod still in `ContainerCreating`, `hostUsers` as given,
    /// made for the sandbox (the reserved annotation) when `made` is set.
    fn creating_pod(host_users: Option<bool>, made: bool) -> Pod {
        Pod {
            metadata: ObjectMeta {
                name: Some("scarab-image-a1".into()),
                uid: Some("uid-1".into()),
                annotations: made.then(|| {
                    [(
                        ANNOTATION_BUILDKIT_SUBID.to_string(),
                        "1000:1:999\n1000:1001:64535\n".to_string(),
                    )]
                    .into()
                }),
                ..Default::default()
            },
            spec: Some(PodSpec {
                host_users,
                ..Default::default()
            }),
            status: Some(PodStatus {
                phase: Some("Pending".into()),
                conditions: Some(vec![PodCondition {
                    type_: "PodScheduled".into(),
                    status: "True".into(),
                    ..Default::default()
                }]),
                container_statuses: Some(vec![ContainerStatus {
                    name: "step".into(),
                    state: Some(ContainerState {
                        waiting: Some(ContainerStateWaiting {
                            reason: Some("ContainerCreating".into()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
        }
    }

    /// A Pod made for the sandbox, still in `ContainerCreating`.
    fn creating() -> Pod {
        creating_pod(Some(false), true)
    }

    /// The unix second the test Events' times count from.
    const EPOCH: i64 = 1_800_000_000;

    fn at(secs: i64) -> Time {
        Time(k8s_openapi::jiff::Timestamp::from_second(EPOCH + secs).unwrap())
    }

    /// The poll time of most cases: two minutes after the first Event.
    const NOW: i64 = EPOCH + 120;

    /// The verdict for `pod` and `events` polled at [`NOW`].
    fn user_namespace_sandbox_failure(pod: &Pod, events: &[Event]) -> Option<ExecState> {
        super::super::user_namespace_sandbox_failure(pod, events, NOW)
    }

    /// A kubelet `Warning` Event about the Pod of uid `uid`, seen once at
    /// `secs`.
    fn event_at(reason: &str, message: &str, uid: &str, secs: i64) -> Event {
        Event {
            type_: Some("Warning".into()),
            reason: Some(reason.into()),
            message: Some(message.into()),
            source: Some(EventSource {
                component: Some("kubelet".into()),
                ..Default::default()
            }),
            count: Some(1),
            last_timestamp: Some(at(secs)),
            involved_object: ObjectReference {
                kind: Some("Pod".into()),
                name: Some("scarab-image-a1".into()),
                uid: Some(uid.into()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn event(reason: &str, message: &str, uid: &str) -> Event {
        event_at(reason, message, uid, 0)
    }

    fn sysfs() -> Event {
        event("FailedCreatePodSandBox", SYSFS, "uid-1")
    }

    #[test]
    fn a_sandbox_the_node_cannot_create_fails_the_step_at_once() {
        let pod = creating();
        assert_eq!(pod_state(&pod), ExecState::Pending);
        assert!(may_have_user_namespace_sandbox_failure(&pod));
        let state = user_namespace_sandbox_failure(&pod, &[sysfs()]);
        let Some(ExecState::Failed {
            exit_code: None,
            class: FailureClass::Config,
            cause: Some(cause),
        }) = state
        else {
            panic!("a Config failure: {state:?}");
        };
        assert!(cause.starts_with("FailedCreatePodSandBox: "), "{cause}");
        assert!(cause.contains("mounting \"sysfs\""), "{cause}");
        assert!(cause.ends_with(PROCESS_SANDBOX_HINT), "{cause}");
        assert!(PROCESS_SANDBOX_HINT.contains("scarab.build.processSandbox: \"off\""));

        // The other messages a node without user namespaces for Pods gives.
        for message in [
            "Failed to create pod sandbox: user namespaces are not supported by the runtime",
            "failed to create containerd container: idmap mounts not supported",
            "write /proc/1234/uid_map: operation not permitted",
        ] {
            assert!(
                user_namespace_sandbox_failure(
                    &pod,
                    &[event("FailedCreatePodSandBox", message, "uid-1")]
                )
                .is_some(),
                "{message}"
            );
        }

        // An Event written through events.k8s.io/v1 names its writer in
        // `reportingComponent`, and is read the same.
        let mut reported = sysfs();
        reported.source = None;
        reported.reporting_component = Some("kubelet".into());
        assert!(user_namespace_sandbox_failure(&pod, &[reported]).is_some());
    }

    #[test]
    fn only_this_pods_user_namespace_failure_counts() {
        let own = creating();
        // An Event about an earlier Pod of the same name.
        assert_eq!(
            user_namespace_sandbox_failure(&own, &[event("FailedCreatePodSandBox", SYSFS, "old")]),
            None
        );
        // A sandbox failure for another cause (the network plugin) waits.
        assert_eq!(
            user_namespace_sandbox_failure(&own, &[event("FailedCreatePodSandBox", CNI, "uid-1")]),
            None
        );
        // Another Event reason, or a Normal Event, is not read.
        assert_eq!(
            user_namespace_sandbox_failure(&own, &[event("FailedMount", SYSFS, "uid-1")]),
            None
        );
        let mut normal = sysfs();
        normal.type_ = Some("Normal".into());
        assert_eq!(user_namespace_sandbox_failure(&own, &[normal]), None);

        // Nor a Pod not yet on a node, or one whose state is decided.
        let mut unscheduled = creating();
        unscheduled.status.as_mut().unwrap().conditions = None;
        assert!(!may_have_user_namespace_sandbox_failure(&unscheduled));
        let mut running = creating();
        running.status.as_mut().unwrap().phase = Some("Running".into());
        assert!(!may_have_user_namespace_sandbox_failure(&running));
    }

    /// An operator's placement baseline can set `hostUsers: false` on any
    /// step. Such a Pod is not one Scarab made for the sandbox: no Event
    /// read, no verdict from one, and the chart value is not its hint.
    #[test]
    fn a_pod_not_made_for_the_sandbox_is_never_read_for_it() {
        for (host_users, made) in [(Some(false), false), (None, false), (Some(true), false)] {
            let pod = creating_pod(host_users, made);
            assert!(
                !may_have_user_namespace_sandbox_failure(&pod),
                "{host_users:?}"
            );
            assert_eq!(
                user_namespace_sandbox_failure(&pod, &[sysfs()]),
                None,
                "{host_users:?}"
            );
        }
        // The annotation with the Pod in the node's user namespace is not
        // read either: the launch refuses such a Pod.
        let dropped = creating_pod(None, true);
        assert!(!may_have_user_namespace_sandbox_failure(&dropped));
        assert_eq!(user_namespace_sandbox_failure(&dropped, &[sysfs()]), None);
    }

    /// A Pod bound by `nodeName` alone (no `PodScheduled` condition yet, as
    /// the API server shows a Pod right after the scheduler binds it) is
    /// read.
    #[test]
    fn a_pod_bound_by_node_name_is_read() {
        let mut pod = creating();
        pod.status.as_mut().unwrap().conditions = None;
        assert!(!may_have_user_namespace_sandbox_failure(&pod));
        pod.spec.as_mut().unwrap().node_name = Some("node-1".into());
        assert!(may_have_user_namespace_sandbox_failure(&pod));
    }

    /// A stale Event does not fail a Pod that is past it: the Pod must still
    /// be `Pending` with no container created, and the Event the newest
    /// sandbox failure about it or seen at least twice. An Event that names
    /// another writer than the kubelet is not read either.
    #[test]
    fn a_stale_sandbox_event_does_not_fail_a_pod_that_is_starting() {
        // Not Pending (a Failed phase `pod_state` defers on is not either).
        for phase in ["Running", "Failed", "Unknown"] {
            let mut pod = creating();
            pod.status.as_mut().unwrap().phase = Some(phase.into());
            assert_eq!(
                user_namespace_sandbox_failure(&pod, &[sysfs()]),
                None,
                "{phase}"
            );
            assert!(!may_have_user_namespace_sandbox_failure(&pod), "{phase}");
        }

        // A container created (a `containerID`), or one that started, in
        // the main or the init containers: the sandbox exists.
        let with_status = |init: bool, edit: &dyn Fn(&mut ContainerStatus)| {
            let mut pod = creating();
            let status = pod.status.as_mut().unwrap();
            let mut c = ContainerStatus {
                name: if init { "workspace-fetch" } else { "step" }.into(),
                ..Default::default()
            };
            edit(&mut c);
            if init {
                status.init_container_statuses = Some(vec![c]);
            } else {
                status.container_statuses = Some(vec![c]);
            }
            pod
        };
        for init in [false, true] {
            let created = with_status(init, &|c| {
                c.container_id = Some("containerd://abc".into());
                c.state = Some(ContainerState {
                    waiting: Some(ContainerStateWaiting {
                        reason: Some("PodInitializing".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                });
            });
            let restarted = with_status(init, &|c| c.restart_count = 1);
            for pod in [created, restarted] {
                assert_eq!(
                    user_namespace_sandbox_failure(&pod, &[sysfs()]),
                    None,
                    "{init}"
                );
                assert!(!may_have_user_namespace_sandbox_failure(&pod), "{init}");
            }
        }

        // A newer sandbox failure about the Pod for another cause: the user
        // namespace one, seen once, is not the Pod's state now.
        let pod = creating();
        let old = event_at("FailedCreatePodSandBox", SYSFS, "uid-1", 0);
        let newer = event_at("FailedCreatePodSandBox", CNI, "uid-1", 60);
        assert_eq!(
            user_namespace_sandbox_failure(&pod, &[old.clone(), newer.clone()]),
            None
        );
        // Seen twice, it is: the kubelet failed the same way again.
        let mut twice = old.clone();
        twice.count = Some(2);
        assert!(user_namespace_sandbox_failure(&pod, &[twice, newer.clone()]).is_some());
        let mut series = old.clone();
        series.count = None;
        series.series = Some(EventSeries {
            count: Some(3),
            ..Default::default()
        });
        assert!(user_namespace_sandbox_failure(&pod, &[series, newer.clone()]).is_some());
        // The newest of them, seen once, is.
        let newest = event_at("FailedCreatePodSandBox", SYSFS, "uid-1", 120);
        assert!(user_namespace_sandbox_failure(&pod, &[old, newer, newest]).is_some());

        // An Event with the kubelet's reason and words that names another
        // writer.
        let mut other_writer = sysfs();
        other_writer.source = Some(EventSource {
            component: Some("someone".into()),
            ..Default::default()
        });
        assert_eq!(
            user_namespace_sandbox_failure(&pod, &[other_writer.clone()]),
            None
        );
        other_writer.source = None;
        other_writer.reporting_component = Some("my-controller".into());
        assert_eq!(user_namespace_sandbox_failure(&pod, &[other_writer]), None);
    }

    /// After the kubelet creates the sandbox, the Pod stays `Pending` with
    /// no `containerID` while its first image is pulled. Its
    /// `PodReadyToStartContainers` condition says the sandbox exists, so an
    /// earlier sandbox failure, recent or not, decides nothing.
    #[test]
    fn a_pod_whose_sandbox_is_ready_gets_no_verdict_from_an_earlier_failure() {
        let mut pod = creating();
        pod.status
            .as_mut()
            .unwrap()
            .conditions
            .as_mut()
            .unwrap()
            .push(PodCondition {
                type_: "PodReadyToStartContainers".into(),
                status: "True".into(),
                ..Default::default()
            });
        assert!(!may_have_user_namespace_sandbox_failure(&pod));
        let mut twice = sysfs();
        twice.count = Some(5);
        let recent = event_at("FailedCreatePodSandBox", SYSFS, "uid-1", 120);
        for events in [vec![sysfs()], vec![twice], vec![recent]] {
            assert_eq!(user_namespace_sandbox_failure(&pod, &events), None);
        }
        // `False` is a sandbox not made yet: the Event decides.
        let status = pod.status.as_mut().unwrap();
        status
            .conditions
            .as_mut()
            .unwrap()
            .last_mut()
            .unwrap()
            .status = "False".into();
        assert!(may_have_user_namespace_sandbox_failure(&pod));
        assert!(user_namespace_sandbox_failure(&pod, &[sysfs()]).is_some());
    }

    /// An Event the kubelet last saw more than five minutes before the poll
    /// is about an attempt it has since got past (on a cluster that does not
    /// report `PodReadyToStartContainers`): no verdict, however often it was
    /// seen. One with no time at all decides nothing either, nor does any
    /// Event on a clock before the epoch.
    #[test]
    fn a_sandbox_event_older_than_five_minutes_decides_nothing() {
        let pod = creating();
        let verdict = |event: &Event, now: i64| {
            super::super::user_namespace_sandbox_failure(&pod, std::slice::from_ref(event), now)
        };
        let mut old = sysfs();
        old.count = Some(9);
        assert!(verdict(&old, EPOCH + SANDBOX_EVENT_MAX_AGE_SECS).is_some());
        assert_eq!(verdict(&old, EPOCH + SANDBOX_EVENT_MAX_AGE_SECS + 1), None);
        assert_eq!(verdict(&old, EPOCH + 3600), None);
        // A clock behind the kubelet's: the Event is recent.
        assert!(verdict(&old, EPOCH - 30).is_some());

        // With no `lastTimestamp`, `series.lastObservedTime` is read (an
        // Event written through events.k8s.io/v1).
        let mut series = sysfs();
        series.last_timestamp = None;
        series.series = Some(EventSeries {
            count: Some(9),
            last_observed_time: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime(
                at(3600).0,
            )),
        });
        assert!(verdict(&series, EPOCH + 3600).is_some());
        assert_eq!(
            verdict(&series, EPOCH + 3600 + SANDBOX_EVENT_MAX_AGE_SECS + 1),
            None
        );

        let mut untimed = sysfs();
        untimed.last_timestamp = None;
        assert_eq!(verdict(&untimed, EPOCH), None);

        // A clock before the epoch (`unix_now_secs` gives `i64::MIN`)
        // cannot tell an Event's age.
        assert_eq!(verdict(&old, i64::MIN), None);
    }

    /// The kubelet that writes a Pod's sandbox Event is the one on the
    /// Pod's node: an Event whose `source.host` names another node decides
    /// nothing. This keeps out noise; it is not a defence, as anyone who may
    /// create Events in the namespace can set the host too.
    #[test]
    fn a_sandbox_event_from_another_nodes_kubelet_decides_nothing() {
        let mut pod = creating();
        pod.spec.as_mut().unwrap().node_name = Some("node-1".into());
        let from = |host: Option<&str>| {
            let mut e = sysfs();
            e.source.as_mut().unwrap().host = host.map(str::to_string);
            e
        };
        assert!(user_namespace_sandbox_failure(&pod, &[from(Some("node-1"))]).is_some());
        assert_eq!(
            user_namespace_sandbox_failure(&pod, &[from(Some("node-2"))]),
            None
        );
        // Either side unset: not compared.
        assert!(user_namespace_sandbox_failure(&pod, &[from(None)]).is_some());
        pod.spec.as_mut().unwrap().node_name = None;
        assert!(user_namespace_sandbox_failure(&pod, &[from(Some("node-2"))]).is_some());
    }

    /// A container the runtime cannot create or start in the Pod's user
    /// namespace (a volume without ID-mapped mounts) was already a `Config`
    /// failure; its cause now says what to change. The same message from a
    /// Pod Scarab did not make for the sandbox gets no such hint, whether
    /// or not it has `hostUsers: false`.
    #[test]
    fn a_container_the_runtime_cannot_create_in_a_user_namespace_names_the_fallback() {
        let message = "failed to create containerd task: failed to create shim task: \
                       mount source \"/var/lib/kubelet/pods/x/volumes/kubernetes.io~nfs/data\": \
                       idmapped mounts are not supported by the filesystem";
        for reason in ["CreateContainerError", "RunContainerError"] {
            for (host_users, made, hinted) in [
                (Some(false), true, true),
                (Some(false), false, false),
                (None, false, false),
            ] {
                let mut pod = creating_pod(host_users, made);
                let waiting = pod
                    .status
                    .as_mut()
                    .unwrap()
                    .container_statuses
                    .as_mut()
                    .unwrap()[0]
                    .state
                    .as_mut()
                    .unwrap()
                    .waiting
                    .as_mut()
                    .unwrap();
                waiting.reason = Some(reason.into());
                waiting.message = Some(message.into());
                let ExecState::Failed { class, cause, .. } = pod_state(&pod) else {
                    panic!("{reason} is terminal");
                };
                assert_eq!(class, FailureClass::Config);
                let cause = cause.unwrap();
                assert!(cause.starts_with(&format!("{reason}: ")), "{cause}");
                assert_eq!(
                    cause.ends_with(PROCESS_SANDBOX_HINT),
                    hinted,
                    "{host_users:?} {made}: {cause}"
                );
            }
        }
    }
}
