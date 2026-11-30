//! Reading a step's logs from its Pod: the followed log stream and the
//! value-ledger checks before a read.

use super::K8sExecutor;
use crate::names::{STEP_CONTAINER, VALUE_LEDGER_LABEL};
use async_trait::async_trait;
use futures::io::AsyncBufRead;
use futures::AsyncReadExt;
use k8s_openapi::api::core::v1::Pod;
use kube::api::LogParams;
use scarab_engine::ports::{LogChunks, LogFrom, LogSourceState};
use scarab_engine::{ExecError, Executor};

/// How many bytes the log tail reads per chunk before handing it to the pipeline.
/// A modest buffer keeps live-tail latency low without a syscall per line.
const LOG_CHUNK_BYTES: usize = 8 * 1024;

impl K8sExecutor {
    /// The Pod whose `container` log a tail is about to read, checked: it
    /// carries the [`VALUE_LEDGER_LABEL`] (else
    /// [`ExecError::NotLedgerComplete`]: a server that keeps no value ledger
    /// made it, so its secret values are not known and its log is not
    /// stored), and it has a node (else a `PodScheduling` reason, git-bug
    /// 1dee2f3: Kubernetes answers a log request for a Pod with no node with
    /// an empty stream, not an error, so a tail opened then would read
    /// nothing and stop). The log is then read from this Pod's uid, so the
    /// label check and the read are about the same object. A Pod that is
    /// gone is left to the log request to report.
    async fn ledger_pod(&self, pod: &str, container: &str) -> Result<Option<Pod>, ExecError> {
        let found = self
            .pods()?
            .get_opt(pod)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        match found {
            Some(p) if !has_value_ledger_label(&p) => Err(ExecError::NotLedgerComplete(format!(
                "pod \"{pod}\" was not started by a server that keeps a value ledger"
            ))),
            Some(p) if !has_node(&p) => Err(ExecError::Other(format!(
                "container \"{container}\" in pod \"{pod}\" is waiting to start: PodScheduling: \
                 the Pod has no node yet"
            ))),
            other => Ok(other),
        }
    }

    /// Open a followed read of `container` in the checked Pod `pod`. The
    /// read errors when no byte arrives for [`LOG_FOLLOW_READ_TIMEOUT`]; the
    /// tail then opens it again and compares what it reads with what it
    /// stored.
    pub(crate) async fn open_ledger_log(
        &self,
        pod: &str,
        container: &str,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let checked = self.ledger_pod(pod, container).await?;
        let pods = self.log_pods()?;
        let reader = pods
            .log_stream(pod, &follow_params(container, LogFrom::Start))
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        // The read is of the Pod checked above only: one that was deleted
        // and made again (another uid) since the check is read next time.
        if let Some(checked) = checked {
            let now = self
                .pods()?
                .get_opt(pod)
                .await
                .map_err(|e| ExecError::Other(e.to_string()))?;
            if now.as_ref().and_then(|p| p.metadata.uid.as_ref()) != checked.metadata.uid.as_ref() {
                return Err(ExecError::Other(format!(
                    "pod \"{pod}\" was replaced while its log was opened"
                )));
            }
        }
        Ok(Some(Box::new(PodLogChunks {
            reader: Box::pin(reader),
        })))
    }
}

/// Whether `pod` carries [`VALUE_LEDGER_LABEL`] `"1"`.
pub fn has_value_ledger_label(pod: &Pod) -> bool {
    pod.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(VALUE_LEDGER_LABEL))
        .is_some_and(|v| v == "1")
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

/// The state of `container`'s log source in `pod` (see
/// [`Executor::log_source_state`]). A `restartable` container (a native
/// sidecar, a shared service: `restartPolicy: Always`) has ended for good
/// only when the Pod is being deleted or has a terminal phase, or (a
/// sidecar) when the step container has terminated; otherwise a terminated
/// one is `Restarting`.
pub(crate) fn container_log_state(pod: &Pod, container: &str, restartable: bool) -> LogSourceState {
    let status = pod.status.as_ref();
    let find = |name: &str| {
        status.and_then(|s| {
            s.container_statuses
                .iter()
                .flatten()
                .chain(s.init_container_statuses.iter().flatten())
                .find(|c| c.name == name)
        })
    };
    let Some(cs) = find(container) else {
        return LogSourceState::Running { container_id: None };
    };
    let id = cs.container_id.clone();
    let terminated = cs.state.as_ref().and_then(|s| s.terminated.as_ref());
    let Some(t) = terminated else {
        if cs.state.as_ref().is_some_and(|s| s.waiting.is_some()) && cs.restart_count > 0 {
            return LogSourceState::Restarting;
        }
        return LogSourceState::Running { container_id: id };
    };
    let finished_at = scarab_engine::Timestamp(
        t.finished_at
            .as_ref()
            .map(|f| f.0.as_millisecond())
            .unwrap_or(0),
    );
    if restartable {
        let phase = status.and_then(|s| s.phase.as_deref()).unwrap_or("");
        let pod_ending =
            pod.metadata.deletion_timestamp.is_some() || matches!(phase, "Succeeded" | "Failed");
        let step_ended = find(STEP_CONTAINER)
            .is_some_and(|c| c.state.as_ref().is_some_and(|s| s.terminated.is_some()));
        if !(pod_ending || step_ended) {
            return LogSourceState::Restarting;
        }
    }
    LogSourceState::Ended {
        finished_at,
        container_id: t.container_id.clone().or(id),
    }
}

/// A [`LogChunks`] over a k8s Pod's followed log stream. Wraps kube's
/// `AsyncBufRead` and reads it in [`LOG_CHUNK_BYTES`]-sized bites; an empty read
/// is end-of-stream (the followed Pod finished and the API closed the log).
struct PodLogChunks {
    reader: std::pin::Pin<Box<dyn AsyncBufRead + Send>>,
}

#[async_trait]
impl LogChunks for PodLogChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ExecError> {
        let mut buf = vec![0u8; LOG_CHUNK_BYTES];
        let n = self
            .reader
            .read(&mut buf)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        if n == 0 {
            return Ok(None);
        }
        buf.truncate(n);
        Ok(Some(buf))
    }
}

/// Whether the Kubernetes scheduler has placed `pod` on a node.
fn has_node(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .is_some_and(|n| !n.is_empty())
}

/// The parameters of a followed read of `container`'s log, from its first
/// byte.
fn follow_params(container: &str, from: LogFrom) -> LogParams {
    let LogFrom::Start = from;
    LogParams {
        follow: true,
        container: Some(container.to_string()),
        ..LogParams::default()
    }
}

#[cfg(test)]
mod tests {
    use super::{container_log_state, follow_params, has_node};
    use crate::executor::K8sExecutor;
    use crate::names::{pod_name, STEP_CONTAINER};
    use crate::test_support::step_with_attempt;
    use k8s_openapi::api::core::v1::Pod;
    use scarab_engine::ports::{LogChunks, LogFrom, LogSourceState};
    use scarab_engine::{ExecError, Executor};

    /// git-bug 1dee2f3: a Pod waiting for a node has no `nodeName`; the log
    /// tail waits for one before it opens the stream.
    #[test]
    fn a_pod_has_a_node_only_once_it_is_scheduled() {
        let mut pod = Pod::default();
        assert!(!has_node(&pod), "no spec");
        pod.spec = Some(k8s_openapi::api::core::v1::PodSpec::default());
        assert!(!has_node(&pod), "not scheduled");
        pod.spec.as_mut().unwrap().node_name = Some(String::new());
        assert!(!has_node(&pod), "empty node name");
        pod.spec.as_mut().unwrap().node_name = Some("ip-10-150-161-100".into());
        assert!(has_node(&pod));
    }

    /// A fake API server for one scheduled, labelled Pod `pod` in
    /// `ci-steps`. Its `n`th GET answers with uid `uids[n]` (the last one
    /// repeats). Its log answers `hello\n` and then sends nothing while the
    /// connection stays open, as a follow over a half-open connection does.
    async fn fake_log_api(pod: String, uids: &'static [&'static str]) -> kube::Config {
        use axum::http::Uri;
        use futures::StreamExt as _;
        let _ = rustls::crypto::ring::default_provider().install_default();
        let gets = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().fallback(move |uri: Uri| {
            let gets = gets.clone();
            let pod = pod.clone();
            async move {
                if uri.path().ends_with("/log") {
                    let first = futures::stream::once(async {
                        Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"hello\n"))
                    });
                    return axum::response::Response::new(axum::body::Body::from_stream(
                        first.chain(futures::stream::pending()),
                    ));
                }
                let n = gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let uid = uids[n.min(uids.len() - 1)];
                let body = serde_json::json!({
                    "apiVersion": "v1", "kind": "Pod",
                    "metadata": {
                        "name": pod, "namespace": "ci-steps", "uid": uid,
                        "labels": { VALUE_LEDGER_LABEL: "1" },
                    },
                    "spec": {
                        "nodeName": "node-1",
                        "containers": [{ "name": STEP_CONTAINER, "image": "busybox" }],
                    },
                });
                axum::response::Response::new(axum::body::Body::from(body.to_string()))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        kube::Config::new(format!("http://{addr}").parse().unwrap())
    }

    /// REV-m8: a followed log read over a connection that went half-open
    /// (bytes, then nothing, the connection still open) errors once no byte
    /// has come for the log read timeout, and the tail opens it again; it
    /// does not wait while the step runs. The timeout is 300 ms here, 5
    /// minutes in [`K8sExecutor::connect`]. Kills: the follow read through
    /// the client with no read timeout.
    #[tokio::test]
    async fn a_follow_that_goes_silent_errors_after_the_read_timeout() {
        let step = step_with_attempt("run-1", "build", "a1");
        let config = fake_log_api(pod_name(&step), &["u1"]).await;
        let exec =
            K8sExecutor::from_config("ci-steps", config, std::time::Duration::from_millis(300))
                .unwrap();
        let mut chunks = exec
            .log_stream(&step, LogFrom::Start)
            .await
            .expect("the log opens")
            .expect("a reader");
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), chunks.next_chunk())
            .await
            .expect("the first bytes")
            .expect("read")
            .expect("bytes");
        assert_eq!(first, b"hello\n");
        let silent = tokio::time::timeout(std::time::Duration::from_secs(10), chunks.next_chunk())
            .await
            .expect("the silent read errors instead of waiting");
        assert!(silent.is_err(), "{silent:?}");
    }

    /// RT-M3: the log is read from the Pod whose label was checked. A Pod
    /// deleted and made again between the label check and the log request
    /// (another uid on the GET after the open) is not read this time.
    /// Kills: the uid comparison after the open removed.
    #[tokio::test]
    async fn a_pod_replaced_after_the_label_check_is_not_read() {
        let step = step_with_attempt("run-1", "build", "a1");
        let config = fake_log_api(pod_name(&step), &["u1", "u2"]).await;
        let exec = K8sExecutor::with_client("ci-steps", kube::Client::try_from(config).unwrap());
        match exec.log_stream(&step, LogFrom::Start).await {
            Err(ExecError::Other(m)) => assert!(m.contains("was replaced"), "{m}"),
            Err(other) => panic!("{other:?}"),
            Ok(_) => panic!("the replaced Pod's log was opened"),
        }
    }

    /// The log source state of a step container, a restartable sidecar and
    /// a Pod being deleted. Kills: a sidecar crash read as the end of its
    /// stream; `Ended` without the finish time.
    #[test]
    fn container_log_state_tells_a_restart_from_an_end() {
        use serde_json::{json, Value};
        let pod = |step: Value, sidecar: Value, deleting: bool| -> Pod {
            let mut p: Pod = serde_json::from_value(json!({
                "metadata": {"name": "p"},
                "status": {
                    "phase": "Running",
                    "containerStatuses": [step],
                    "initContainerStatuses": [sidecar],
                }
            }))
            .unwrap();
            if deleting {
                p.metadata.deletion_timestamp =
                    Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                        "2026-01-01T00:00:00Z".parse().unwrap(),
                    ));
            }
            p
        };
        let running = |name: &str, id: &str| {
            json!({"name": name, "ready": true, "restartCount": 0, "image": "i", "imageID": "",
                   "containerID": id, "state": {"running": {}}})
        };
        let ended = |name: &str, restarts: i32| {
            json!({"name": name, "ready": false, "restartCount": restarts, "image": "i",
                   "imageID": "", "containerID": "c2",
                   "state": {"terminated": {"exitCode": 0, "finishedAt": "2026-01-01T00:00:05Z",
                                            "containerID": "c2"}}})
        };
        let p = pod(ended("step", 0), running("service-0", "s1"), false);
        assert_eq!(
            container_log_state(&p, "step", false),
            LogSourceState::Ended {
                finished_at: scarab_engine::Timestamp(1_767_225_605_000),
                container_id: Some("c2".into())
            }
        );
        let p = pod(running("step", "c1"), ended("service-0", 1), false);
        assert_eq!(
            container_log_state(&p, "service-0", true),
            LogSourceState::Restarting
        );
        assert_eq!(
            container_log_state(&p, "step", false),
            LogSourceState::Running {
                container_id: Some("c1".into())
            }
        );
        // The step ended: a terminated sidecar has ended for good.
        let p = pod(ended("step", 0), ended("service-0", 0), false);
        assert!(matches!(
            container_log_state(&p, "service-0", true),
            LogSourceState::Ended { .. }
        ));
        // A Pod being deleted: the sidecar is not coming back.
        let p = pod(running("step", "c1"), ended("service-0", 0), true);
        assert!(matches!(
            container_log_state(&p, "service-0", true),
            LogSourceState::Ended { .. }
        ));
    }

    /// A read asks the API for the whole container log.
    #[test]
    fn a_read_asks_for_the_whole_log() {
        let start = follow_params("service-0", LogFrom::Start);
        assert!(start.follow);
        assert_eq!(start.tail_lines, None);
        assert_eq!(start.since_time, None);
        assert_eq!(start.since_seconds, None);
        assert_eq!(start.container.as_deref(), Some("service-0"));
    }
}
