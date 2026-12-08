//! The attempt watch (GH 287): one Kubernetes watch over the namespace's step
//! Pods that reports each Attempt whose step container exited, whose Pod
//! phase ended, or whose Pod was deleted, so the scheduler polls that
//! Attempt now instead of when its outbox claim lapses (up to 30 s later).
//!
//! It only reports. The scheduler decides what a report changes (see
//! `scarab_engine::AttemptWakes`), and a report that never arrives costs one
//! claim window, as before this watch existed. So the loop below favours
//! staying connected over being exact: every list wakes the Pods whose step
//! already ended (what a gap in the watch may have hidden), a watch the
//! server ends is resumed from its last resourceVersion, and a watch that
//! goes quiet past the server's own timeout is assumed dead and reopened.

use crate::drain::pod_fence_quiet;
use crate::status::settle::step_terminated_exit;
use futures::{Stream, StreamExt};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, ListParams, ObjectList, WatchEvent, WatchParams};
use std::time::Duration;

/// An Attempt's fence, verbatim off its step container's env:
/// `(run, step, attempt)`.
pub type AttemptFence = (String, String, String);

/// Every step Pod carries it (`build_pod`); service and plugin Pods do not.
const STEP_POD_SELECTOR: &str = "scarab.io/attempt";

/// The server ends each watch after this long; the loop then resumes it.
const WATCH_TIMEOUT_SECS: u32 = 290;

/// How long the loop waits for the next item of a watch before it treats
/// the connection as dead (a half-open TCP connection never ends the
/// stream): the server's own timeout plus 30 s.
const WATCH_READ_BOUND: Duration = Duration::from_secs(WATCH_TIMEOUT_SECS as u64 + 30);

/// The longest wait between two attempts to list or watch after failures.
const BACKOFF_MAX: Duration = Duration::from_secs(30);

/// The fence of `pod`'s Attempt when the scheduler should poll it now: its
/// step container exited, its phase ended (a failure before the step
/// started), or the Pod was `deleted`. After the step exits, each later
/// event of the Pod (the drain's annotations, a sidecar stopping) is reported
/// too; each costs at most one poll. A Pod whose fence env does not match
/// its name is skipped without a log line, as it would be on each event.
pub(crate) fn attempt_to_wake(pod: &Pod, deleted: bool) -> Option<AttemptFence> {
    let fence = pod_fence_quiet(pod)?;
    let phase_ended = matches!(
        pod.status.as_ref().and_then(|s| s.phase.as_deref()),
        Some("Succeeded" | "Failed")
    );
    (deleted || phase_ended || step_terminated_exit(pod).is_some()).then_some(fence)
}

/// What the loop does after one watch event.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Continue,
    /// The server refused the watch (410 Gone: the resourceVersion is too
    /// old, or another error): list again.
    Relist(String),
}

/// Read one watch event: remember its resourceVersion in `rv` and report its
/// Attempt when [`attempt_to_wake`] says so. A bookmark only moves `rv`.
pub(crate) fn on_event(
    rv: &mut String,
    event: WatchEvent<Pod>,
    wake: &mut dyn FnMut(AttemptFence),
) -> Next {
    let (pod, deleted) = match event {
        WatchEvent::Added(pod) | WatchEvent::Modified(pod) => (pod, false),
        WatchEvent::Deleted(pod) => (pod, true),
        WatchEvent::Bookmark(bookmark) => {
            *rv = bookmark.metadata.resource_version;
            return Next::Continue;
        }
        WatchEvent::Error(status) => {
            return Next::Relist(format!(
                "{} {}: {}",
                status.code, status.reason, status.message
            ))
        }
    };
    if let Some(v) = &pod.metadata.resource_version {
        rv.clone_from(v);
    }
    if let Some(fence) = attempt_to_wake(&pod, deleted) {
        wake(fence);
    }
    Next::Continue
}

/// Report every listed Pod whose Attempt [`attempt_to_wake`] accepts (what
/// the watch missed while it was down, or before the server started), and
/// return the list's resourceVersion to watch from.
pub(crate) fn on_list(list: ObjectList<Pod>, wake: &mut dyn FnMut(AttemptFence)) -> String {
    for pod in &list.items {
        if let Some(fence) = attempt_to_wake(pod, false) {
            wake(fence);
        }
    }
    list.metadata.resource_version.unwrap_or_default()
}

/// How one watch stream ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The server closed it (its timeout): resume from the last
    /// resourceVersion.
    Closed,
    /// No item within the read bound: the connection is assumed dead.
    Silent,
    /// A transport or decode error: resume after a backoff (a stale
    /// resourceVersion then gets a 410 and a relist).
    Failed(String),
    /// See [`Next::Relist`].
    Relist(String),
}

/// Read `stream` to its end, through [`on_event`].
pub(crate) async fn read_watch<E: std::fmt::Display>(
    stream: impl Stream<Item = Result<WatchEvent<Pod>, E>>,
    rv: &mut String,
    wake: &mut (dyn FnMut(AttemptFence) + Send),
    read_bound: Duration,
) -> Ended {
    let mut stream = std::pin::pin!(stream);
    loop {
        match tokio::time::timeout(read_bound, stream.next()).await {
            Err(_) => return Ended::Silent,
            Ok(None) => return Ended::Closed,
            Ok(Some(Err(e))) => return Ended::Failed(e.to_string()),
            Ok(Some(Ok(event))) => {
                if let Next::Relist(why) = on_event(rv, event, wake) {
                    return Ended::Relist(why);
                }
            }
        }
    }
}

/// Watch the step Pods of `pods`' namespace for ever, reporting each
/// Attempt to `wake`. Never returns; abort the task to stop it.
pub(crate) async fn watch_attempts(pods: Api<Pod>, mut wake: impl FnMut(AttemptFence) + Send) {
    let lp = ListParams::default().labels(STEP_POD_SELECTOR);
    let wp = WatchParams::default()
        .labels(STEP_POD_SELECTOR)
        .timeout(WATCH_TIMEOUT_SECS);
    let mut failures: u32 = 0;
    loop {
        let mut rv = match pods.list(&lp).await {
            Ok(list) => on_list(list, &mut wake),
            Err(e) => {
                failures = failed(failures, &format!("listing step Pods: {e}"));
                tokio::time::sleep(backoff(failures)).await;
                continue;
            }
        };
        loop {
            let ended = match pods.watch(&wp, &rv).await {
                Ok(stream) => read_watch(stream, &mut rv, &mut wake, WATCH_READ_BOUND).await,
                Err(e) => Ended::Failed(e.to_string()),
            };
            match ended {
                Ended::Closed => {
                    failures = 0;
                    tracing::debug!(resource_version = %rv, "attempt watch: resuming");
                }
                Ended::Silent => tracing::warn!(
                    resource_version = %rv,
                    bound_secs = WATCH_READ_BOUND.as_secs(),
                    "attempt watch: no event and no end within the bound; reopening it \
                     (until it is back, a step's end is noticed when its claim lapses)"
                ),
                Ended::Failed(why) => {
                    failures = failed(failures, &format!("watching step Pods: {why}"));
                    tokio::time::sleep(backoff(failures)).await;
                }
                Ended::Relist(why) => {
                    tracing::info!(reason = %why, "attempt watch: listing step Pods again");
                    break;
                }
            }
        }
    }
}

/// Count one more failure, warning on the first of a streak.
fn failed(failures: u32, what: &str) -> u32 {
    if failures == 0 {
        tracing::warn!(
            error = %what,
            "attempt watch failed; retrying with backoff (until it is back, a step's end is \
             noticed when its claim lapses)"
        );
    }
    failures.saturating_add(1)
}

/// 1 s, 2 s, 4 s … up to [`BACKOFF_MAX`].
fn backoff(failures: u32) -> Duration {
    Duration::from_secs(1u64 << failures.min(5)).min(BACKOFF_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::pod_name;
    use crate::pod::build_pod;
    use crate::pod::workspace::DEFAULT_STEP_TIMEOUT_SECS;
    use crate::test_support::{busybox, step_with_attempt};
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStatus, PodStatus,
    };
    use kube::core::watch::{Bookmark, BookmarkMeta};
    use kube::core::{ListMeta, Status, TypeMeta};

    fn fence() -> AttemptFence {
        ("Run With Spaces".into(), "build".into(), "a1".into())
    }

    /// A step Pod of [`fence`], with resourceVersion `rv`, its step
    /// container in `state`, and `phase`.
    fn step_pod(rv: &str, state: Option<ContainerState>, phase: &str) -> Pod {
        let step = step_with_attempt("Run With Spaces", "build", "a1");
        let mut pod = build_pod(
            &pod_name(&step),
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        pod.metadata.resource_version = Some(rv.into());
        pod.status = Some(PodStatus {
            phase: Some(phase.into()),
            container_statuses: state.map(|state| {
                vec![ContainerStatus {
                    name: crate::names::STEP_CONTAINER.into(),
                    state: Some(state),
                    ..Default::default()
                }]
            }),
            ..Default::default()
        });
        pod
    }

    fn running() -> Option<ContainerState> {
        Some(ContainerState {
            running: Some(ContainerStateRunning::default()),
            ..Default::default()
        })
    }

    fn exited() -> Option<ContainerState> {
        Some(ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code: 0,
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[test]
    fn a_running_step_is_not_woken_and_an_exited_one_is_with_its_verbatim_fence() {
        assert_eq!(
            attempt_to_wake(&step_pod("1", running(), "Running"), false),
            None
        );
        assert_eq!(
            attempt_to_wake(&step_pod("2", exited(), "Running"), false),
            Some(fence()),
            "the step exited while its sidecars still hold the Pod Running"
        );
    }

    #[test]
    fn a_pod_that_failed_before_its_step_started_or_was_deleted_is_woken() {
        assert_eq!(
            attempt_to_wake(&step_pod("1", None, "Failed"), false),
            Some(fence())
        );
        assert_eq!(
            attempt_to_wake(&step_pod("1", running(), "Running"), true),
            Some(fence())
        );
    }

    /// A Pod whose fence env names another Attempt is skipped, through the
    /// quiet check: `pod_fence` would warn on each of its events.
    #[test]
    fn a_pod_whose_fence_does_not_match_its_name_is_skipped() {
        let mut pod = step_pod("1", exited(), "Succeeded");
        pod.metadata.name = Some("scarab-someone-else-00000000".into());
        assert_eq!(attempt_to_wake(&pod, true), None);
        // A Pod with no step container (a shared service's) has no fence.
        let mut service = step_pod("1", exited(), "Succeeded");
        service.spec.as_mut().unwrap().containers.clear();
        assert_eq!(attempt_to_wake(&service, true), None);
    }

    #[test]
    fn events_move_the_resource_version_and_wake_only_ended_steps() {
        let mut woken = Vec::new();
        let mut rv = "0".to_string();
        let mut wake = |f: AttemptFence| woken.push(f);

        assert_eq!(
            on_event(
                &mut rv,
                WatchEvent::Added(step_pod("5", running(), "Running")),
                &mut wake
            ),
            Next::Continue
        );
        assert_eq!(rv, "5");
        assert_eq!(
            on_event(
                &mut rv,
                WatchEvent::Modified(step_pod("6", exited(), "Running")),
                &mut wake
            ),
            Next::Continue
        );
        assert_eq!(rv, "6");
        let bookmark = Bookmark {
            types: TypeMeta::default(),
            metadata: BookmarkMeta {
                resource_version: "9".into(),
                annotations: Default::default(),
            },
        };
        assert_eq!(
            on_event(&mut rv, WatchEvent::Bookmark(bookmark), &mut wake),
            Next::Continue
        );
        assert_eq!(
            rv, "9",
            "a bookmark moves the resume point and wakes nothing"
        );
        assert_eq!(woken, vec![fence()]);
    }

    #[test]
    fn a_gone_resource_version_asks_for_a_relist() {
        let mut rv = "9".to_string();
        let gone = Status {
            code: 410,
            reason: "Expired".into(),
            message: "too old resource version".into(),
            ..Default::default()
        };
        assert!(matches!(
            on_event(&mut rv, WatchEvent::Error(Box::new(gone)), &mut |_| {}),
            Next::Relist(why) if why.contains("410")
        ));
    }

    /// A (re)list wakes each listed Pod whose step already ended: what the
    /// watch missed while it was down.
    #[test]
    fn a_list_wakes_steps_that_ended_while_the_watch_was_down() {
        let list = ObjectList {
            types: TypeMeta::default(),
            metadata: ListMeta {
                resource_version: Some("42".into()),
                ..Default::default()
            },
            items: vec![
                step_pod("40", running(), "Running"),
                step_pod("41", exited(), "Succeeded"),
            ],
        };
        let mut woken = Vec::new();
        assert_eq!(on_list(list, &mut |f| woken.push(f)), "42");
        assert_eq!(woken, vec![fence()]);
    }

    /// The server closing a watch is a resume from the last resourceVersion
    /// seen, not a relist; a transport error is reported as such.
    #[tokio::test]
    async fn a_closed_stream_resumes_from_its_last_resource_version() {
        let items: Vec<Result<WatchEvent<Pod>, String>> = vec![
            Ok(WatchEvent::Added(step_pod("7", running(), "Running"))),
            Ok(WatchEvent::Modified(step_pod("8", exited(), "Running"))),
        ];
        let mut rv = "1".to_string();
        let mut woken = Vec::new();
        let ended = read_watch(
            futures::stream::iter(items),
            &mut rv,
            &mut |f| woken.push(f),
            WATCH_READ_BOUND,
        )
        .await;
        assert_eq!(ended, Ended::Closed);
        assert_eq!(rv, "8");
        assert_eq!(woken, vec![fence()]);

        let broken: Vec<Result<WatchEvent<Pod>, String>> = vec![Err("reset".into())];
        let ended = read_watch(
            futures::stream::iter(broken),
            &mut rv,
            &mut |_| {},
            WATCH_READ_BOUND,
        )
        .await;
        assert_eq!(ended, Ended::Failed("reset".into()));
        assert_eq!(rv, "8", "an error keeps the resume point");
    }

    /// A watch that neither sends nor ends (a half-open connection) is
    /// given up after the read bound. Paused time: no real wait.
    #[tokio::test(start_paused = true)]
    async fn a_silent_stream_is_given_up_after_the_read_bound() {
        let mut rv = "3".to_string();
        let ended = read_watch(
            futures::stream::pending::<Result<WatchEvent<Pod>, String>>(),
            &mut rv,
            &mut |_| {},
            WATCH_READ_BOUND,
        )
        .await;
        assert_eq!(ended, Ended::Silent);
        assert_eq!(rv, "3");
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(40), BACKOFF_MAX);
    }
}
