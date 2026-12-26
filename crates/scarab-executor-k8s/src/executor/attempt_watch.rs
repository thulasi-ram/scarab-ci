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

/// How long one list may take. The client has no read timeout, so a list
/// the server never answers would stop the loop for good.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long opening a watch may take (the response headers). The client has
/// no read timeout, so an open the server never answers would stop the loop.
const WATCH_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// A watch that ends sooner than this after it opened counts as a failure.
const QUICK_END: Duration = Duration::from_secs(1);

/// This many failed watches in a row on one resourceVersion make the loop
/// list again.
const RELIST_AFTER_STUCK: u32 = 3;

/// Warn on every this-many-th failure of a streak, not only the first.
const WARN_EVERY: u32 = 10;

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

/// A stream of watch events, boxed so a test can script one.
pub(crate) type PodEvents =
    std::pin::Pin<Box<dyn Stream<Item = Result<WatchEvent<Pod>, kube::Error>> + Send>>;

/// Where the loop reads step Pods from: the cluster, or a script in a test.
#[async_trait::async_trait]
pub(crate) trait PodSource: Send + Sync {
    async fn list(&self) -> Result<ObjectList<Pod>, kube::Error>;
    async fn watch(&self, resource_version: &str) -> Result<PodEvents, kube::Error>;
}

#[async_trait::async_trait]
impl PodSource for Api<Pod> {
    async fn list(&self) -> Result<ObjectList<Pod>, kube::Error> {
        Api::list(self, &ListParams::default().labels(STEP_POD_SELECTOR)).await
    }

    async fn watch(&self, resource_version: &str) -> Result<PodEvents, kube::Error> {
        let wp = WatchParams::default()
            .labels(STEP_POD_SELECTOR)
            .timeout(WATCH_TIMEOUT_SECS);
        Ok(Box::pin(Api::watch(self, &wp, resource_version).await?))
    }
}

/// Whether the server refused a watch because its resourceVersion is too
/// old (410 Gone): only a list gives a new one.
fn is_gone(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(status) if status.code == 410)
}

/// Watch the step Pods of `pods`' namespace for ever, reporting each
/// Attempt to `wake`. Never returns; abort the task to stop it.
pub(crate) async fn watch_attempts(pods: Api<Pod>, mut wake: impl FnMut(AttemptFence) + Send) {
    watch_source(&pods, &mut wake).await
}

/// [`watch_attempts`] over any [`PodSource`].
pub(crate) async fn watch_source(
    source: &dyn PodSource,
    wake: &mut (dyn FnMut(AttemptFence) + Send),
) {
    let mut failures: u32 = 0;
    loop {
        let mut rv = match tokio::time::timeout(LIST_TIMEOUT, source.list()).await {
            Ok(Ok(list)) => on_list(list, wake),
            Ok(Err(e)) => {
                failures = failed(failures, &format!("listing step Pods: {e}"));
                tokio::time::sleep(backoff(failures)).await;
                continue;
            }
            Err(_) => {
                failures = failed(
                    failures,
                    &format!("listing step Pods took over {}s", LIST_TIMEOUT.as_secs()),
                );
                tokio::time::sleep(backoff(failures)).await;
                continue;
            }
        };
        // Consecutive failures that did not move `rv`: the same request is
        // being refused, and only a list gives a different one.
        let mut stuck: u32 = 0;
        loop {
            let started = tokio::time::Instant::now();
            let rv_before = rv.clone();
            let opened = tokio::time::timeout(WATCH_OPEN_TIMEOUT, source.watch(&rv)).await;
            let ended = match opened {
                Ok(Ok(stream)) => read_watch(stream, &mut rv, wake, WATCH_READ_BOUND).await,
                Ok(Err(e)) if is_gone(&e) => Ended::Relist(e.to_string()),
                Ok(Err(e)) => Ended::Failed(e.to_string()),
                Err(_) => Ended::Failed(format!(
                    "opening the watch took over {}s",
                    WATCH_OPEN_TIMEOUT.as_secs()
                )),
            };
            match ended {
                Ended::Closed if started.elapsed() >= QUICK_END => {
                    failures = 0;
                    stuck = 0;
                    tracing::debug!(resource_version = %rv, "attempt watch: resuming");
                }
                Ended::Closed => {
                    // A watch the server ends at once is a refusal in
                    // disguise: pace it like a failure.
                    failures = failed(failures, "the watch ended as soon as it opened");
                    tokio::time::sleep(backoff(failures)).await;
                }
                Ended::Silent => {
                    stuck = 0;
                    tracing::warn!(
                        resource_version = %rv,
                        bound_secs = WATCH_READ_BOUND.as_secs(),
                        "attempt watch: no event and no end within the bound; reopening it \
                         (until it is back, a step's end is noticed when its claim lapses)"
                    )
                }
                Ended::Failed(why) => {
                    failures = failed(failures, &format!("watching step Pods: {why}"));
                    stuck = if rv == rv_before { stuck + 1 } else { 1 };
                    tokio::time::sleep(backoff(failures)).await;
                    if stuck >= RELIST_AFTER_STUCK {
                        tracing::info!(
                            "attempt watch: listing step Pods again after repeated failures"
                        );
                        break;
                    }
                }
                Ended::Relist(why) => {
                    tracing::info!(reason = %why, "attempt watch: listing step Pods again");
                    failures = failed(failures, &format!("the watch was refused: {why}"));
                    tokio::time::sleep(backoff(failures)).await;
                    break;
                }
            }
        }
    }
}

/// Count one more failure, warning on the first of a streak and on every
/// [`WARN_EVERY`]th after it.
fn failed(failures: u32, what: &str) -> u32 {
    if failures.is_multiple_of(WARN_EVERY) {
        tracing::warn!(
            error = %what,
            failures,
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

    type ListAnswer = Result<ObjectList<Pod>, kube::Error>;
    /// The events a watch sends, or why it does not open.
    type WatchAnswer = Result<Vec<Result<WatchEvent<Pod>, kube::Error>>, kube::Error>;

    /// A scripted cluster: each list and watch answers from its queue, and
    /// an empty queue hangs, so a test ends by timing the loop out.
    struct Script {
        lists: std::sync::Mutex<std::collections::VecDeque<ListAnswer>>,
        watches: std::sync::Mutex<std::collections::VecDeque<WatchAnswer>>,
        /// `(kind, resourceVersion, paused-clock offset)` of each call.
        calls: std::sync::Mutex<Vec<(&'static str, String, Duration)>>,
        origin: tokio::time::Instant,
        hang_list: bool,
        /// An empty watch queue: the open never completes (true), or the
        /// watch opens and never sends (false).
        hang_open: bool,
    }

    impl Script {
        fn new() -> Self {
            Self {
                lists: Default::default(),
                watches: Default::default(),
                calls: Default::default(),
                origin: tokio::time::Instant::now(),
                hang_list: false,
                hang_open: false,
            }
        }
        fn log(&self, kind: &'static str, rv: &str) {
            self.calls
                .lock()
                .unwrap()
                .push((kind, rv.into(), self.origin.elapsed()));
        }
        fn kinds(&self) -> Vec<(&'static str, String)> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(k, rv, _)| (*k, rv.clone()))
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl PodSource for Script {
        async fn list(&self) -> Result<ObjectList<Pod>, kube::Error> {
            self.log("list", "");
            if self.hang_list {
                std::future::pending::<()>().await;
            }
            let next = self.lists.lock().unwrap().pop_front();
            match next {
                Some(r) => r,
                None => std::future::pending().await,
            }
        }
        async fn watch(&self, rv: &str) -> Result<PodEvents, kube::Error> {
            self.log("watch", rv);
            let next = self.watches.lock().unwrap().pop_front();
            match next {
                Some(Ok(items)) => Ok(Box::pin(futures::stream::iter(items))),
                Some(Err(e)) => Err(e),
                None if self.hang_open => std::future::pending().await,
                None => Ok(Box::pin(futures::stream::pending())),
            }
        }
    }

    fn listed(rv: &str) -> Result<ObjectList<Pod>, kube::Error> {
        Ok(ObjectList {
            types: TypeMeta::default(),
            metadata: ListMeta {
                resource_version: Some(rv.into()),
                ..Default::default()
            },
            items: vec![],
        })
    }

    fn api_error(code: u16) -> kube::Error {
        kube::Error::Api(Box::new(Status {
            code,
            reason: "Expired".into(),
            message: "too old resource version".into(),
            ..Default::default()
        }))
    }

    /// A watch that never opens is given up after its timeout and retried.
    #[tokio::test(start_paused = true)]
    async fn a_watch_that_never_opens_times_out_and_is_retried() {
        let script = Script {
            hang_open: true,
            ..Script::new()
        };
        script
            .lists
            .lock()
            .unwrap()
            .extend([listed("1"), listed("2")]);
        // No watch scripted: every open hangs.
        run_for(&script, 200).await;
        let watches = script.kinds().iter().filter(|(k, _)| *k == "watch").count();
        assert!(
            watches >= 2,
            "the hung open was abandoned and repeated: {watches}"
        );
    }

    async fn run_for(script: &Script, secs: u64) {
        let _ = tokio::time::timeout(Duration::from_secs(secs), watch_source(script, &mut |_| {}))
            .await;
    }

    /// A 410 from opening the watch is a stale resourceVersion: the loop
    /// lists again instead of retrying the same one for ever.
    #[tokio::test(start_paused = true)]
    async fn a_gone_resource_version_from_the_server_is_listed_again() {
        let script = Script::new();
        script
            .lists
            .lock()
            .unwrap()
            .extend([listed("1"), listed("50")]);
        script
            .watches
            .lock()
            .unwrap()
            .push_back(Err(api_error(410)));
        run_for(&script, 60).await;
        assert_eq!(
            script.kinds(),
            vec![
                ("list", String::new()),
                ("watch", "1".into()),
                ("list", String::new()),
                ("watch", "50".into()),
            ]
        );
    }

    /// Watches that keep failing on one resourceVersion (not a 410) make
    /// the loop list again after the third, with a pause before each retry.
    #[tokio::test(start_paused = true)]
    async fn repeated_failures_on_one_resource_version_list_again() {
        let script = Script::new();
        script
            .lists
            .lock()
            .unwrap()
            .extend([listed("1"), listed("9")]);
        script
            .watches
            .lock()
            .unwrap()
            .extend((0..3).map(|_| Err(api_error(500))));
        run_for(&script, 60).await;
        let kinds = script.kinds();
        assert_eq!(kinds.iter().filter(|(k, _)| *k == "watch").count(), 4);
        assert_eq!(kinds[4], ("list", String::new()), "after the third failure");
        let calls = script.calls.lock().unwrap();
        assert!(
            calls[2].2 - calls[1].2 >= Duration::from_secs(2),
            "a failed watch is retried after a backoff, not at once"
        );
    }

    /// A watch the server closes the moment it opens is paced like a
    /// failure: three of them take at least 2 s + 4 s + 8 s of paused time.
    #[tokio::test(start_paused = true)]
    async fn a_watch_that_closes_at_once_is_not_reopened_in_a_tight_loop() {
        let script = Script::new();
        script.lists.lock().unwrap().push_back(listed("1"));
        script
            .watches
            .lock()
            .unwrap()
            .extend((0..3).map(|_| Ok(vec![])));
        run_for(&script, 60).await;
        let calls = script.calls.lock().unwrap();
        let watch_times: Vec<Duration> = calls
            .iter()
            .filter(|(k, ..)| *k == "watch")
            .map(|(.., t)| *t)
            .collect();
        assert_eq!(
            watch_times.len(),
            4,
            "three scripted, then the fourth hangs"
        );
        assert!(
            watch_times[3] - watch_times[0] >= Duration::from_secs(14),
            "paused-clock offsets: {watch_times:?}"
        );
    }

    /// A list the server never answers is given up after its timeout and
    /// tried again.
    #[tokio::test(start_paused = true)]
    async fn a_list_that_never_answers_times_out_and_is_retried() {
        let mut script = Script::new();
        script.hang_list = true;
        run_for(&script, 100).await;
        let lists = script.kinds().iter().filter(|(k, _)| *k == "list").count();
        assert!(
            lists >= 2,
            "the hung list was abandoned and repeated: {lists}"
        );
    }
}
