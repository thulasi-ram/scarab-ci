//! Saving ended Steps beside each other (git-bug f234f79): `K8sExecutor`
//! against a fake API server whose `exec` never answers, as a save on storage
//! that has stopped, or is refused. Hermetic: no cluster.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::Executor;
use scarab_executor_k8s::K8sExecutor;
use scarab_testkit::InMemoryObjectStore;

const NS: &str = "scarab-test";

/// A server where every Pod's step has exited with 1 and its workspace
/// sidecar still runs. A poll of `pod-*` collects its artifacts with an
/// `exec`, which never answers. Those of `saved-*` are collected, so a poll
/// only tells the sidecar to stop, and that is refused, as a kubelet does for
/// a container that has stopped. The counter is how many `exec`s were asked
/// for.
async fn executor() -> (Arc<K8sExecutor>, Arc<AtomicUsize>) {
    let execs = Arc::new(AtomicUsize::new(0));
    let now = k8s_openapi::jiff::Timestamp::now().to_string();
    let app =
        Router::new()
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}",
                get(move |Path((_, name)): Path<(String, String)>| async move {
                    let saved = name.starts_with("saved");
                    let annotations = if saved {
                        json!({ "scarab.io/artifacts": "[]" })
                    } else {
                        json!({})
                    };
                    let phase = if name == "saved-failed" {
                        "Failed"
                    } else {
                        "Running"
                    };
                    Json(json!({
                        "kind": "Pod", "apiVersion": "v1",
                        "metadata": {
                            "name": name, "namespace": NS, "annotations": annotations,
                        },
                        "spec": { "containers": [], "terminationGracePeriodSeconds": 600 },
                        "status": {
                            "phase": phase,
                            "containerStatuses": [{
                                "name": "step", "image": "", "imageID": "", "ready": false,
                                "restartCount": 0,
                                "state": { "terminated": { "exitCode": 1, "finishedAt": now } },
                            }],
                            "initContainerStatuses": [{
                                "name": "scarab-workspace-egress", "image": "", "imageID": "",
                                "ready": true, "restartCount": 0, "state": { "running": {} },
                            }],
                        },
                    }))
                }),
            )
            .route(
                "/api/v1/namespaces/{ns}/pods/{name}/exec",
                get(
                    |State(execs): State<Arc<AtomicUsize>>,
                     Path((_, name)): Path<(String, String)>| async move {
                        execs.fetch_add(1, Ordering::SeqCst);
                        if !name.starts_with("saved") {
                            std::future::pending::<()>().await;
                        }
                        StatusCode::INTERNAL_SERVER_ERROR
                    },
                ),
            )
            .with_state(execs.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = kube::Config::new(format!("http://{addr}").parse().unwrap());
    let client = kube::Client::try_from(config).expect("kube client");
    let exec = K8sExecutor::with_client(NS, client)
        .with_workspace_cas(Arc::new(scarab_storage_s3::S3Storage::new("unused")))
        .with_artifact_store(Arc::new(InMemoryObjectStore::new()));
    (Arc::new(exec), execs)
}

fn unit(i: usize) -> ExecHandle {
    ExecHandle(format!("pod-{i}"))
}

async fn until_execs(execs: &AtomicUsize, n: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while execs.load(Ordering::SeqCst) < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{} saves began, not {n}", execs.load(Ordering::SeqCst)));
}

/// Eight saves hang. The poll of a ninth ended Step answers at once that it
/// is settling and starts no save; once one of the eight is cut off, the
/// ninth gets its turn.
#[tokio::test]
async fn a_step_without_a_turn_to_be_saved_does_not_wait_for_one() {
    let (exec, execs) = executor().await;
    let mut saves: Vec<_> = (0..8)
        .map(|i| {
            let exec = exec.clone();
            tokio::spawn(async move { exec.poll(&unit(i)).await })
        })
        .collect();
    until_execs(&execs, 8).await;

    let ninth = tokio::time::timeout(Duration::from_secs(10), exec.poll(&unit(8)))
        .await
        .expect("the ninth poll waited for a turn");
    assert_eq!(ninth.unwrap(), ExecState::Settling { soon: true });
    assert_eq!(execs.load(Ordering::SeqCst), 8);

    let cut_off = saves.pop().unwrap();
    cut_off.abort();
    let _ = cut_off.await;
    let again = tokio::spawn(async move { exec.poll(&unit(8)).await });
    until_execs(&execs, 9).await;
    again.abort();
    saves.iter().for_each(|s| s.abort());
}

/// Asking whether a unit started, as a cancel does, saves nothing.
#[tokio::test]
async fn asking_whether_an_ended_step_started_does_not_save_it() {
    let (exec, execs) = executor().await;
    let started = tokio::time::timeout(Duration::from_secs(10), exec.has_started(&unit(0)))
        .await
        .expect("it waited for a save");
    assert!(started.unwrap());
    assert_eq!(execs.load(Ordering::SeqCst), 0);
}

/// Everything is saved and the sidecar was told to stop, but its Pod still
/// shows it running for a moment. Telling it again is refused, since the
/// container is gone. That is no failed poll: one makes the next Step wait
/// until the launch claim lapses, 30 s later. Nor is it a save that needs a
/// turn, or a reason to report a phase that ended while the sidecar runs:
/// no later poll would tell it to stop.
#[tokio::test]
async fn a_sidecar_that_cannot_be_told_to_stop_does_not_fail_the_poll() {
    let (exec, execs) = executor().await;
    let saves: Vec<_> = (0..8)
        .map(|i| {
            let exec = exec.clone();
            tokio::spawn(async move { exec.poll(&unit(i)).await })
        })
        .collect();
    until_execs(&execs, 8).await;

    for (told, name) in [(9, "saved-running"), (10, "saved-failed")] {
        let state = exec.poll(&ExecHandle(name.into())).await;
        assert_eq!(execs.load(Ordering::SeqCst), told, "{name}");
        assert_eq!(state.unwrap(), ExecState::Settling { soon: true }, "{name}");
    }
    saves.iter().for_each(|s| s.abort());
}
