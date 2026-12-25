//! Where a Step with a privileged grant runs (git-bug 625c337):
//! `K8sExecutor::launch` against a fake API server, on the Pod it is sent.
//! Hermetic: no cluster.

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, ExecError, Executor, RunId, StepId, StepRun, StepSpec,
    StepStatus, Timestamp,
};
use scarab_executor_k8s::K8sExecutor;

const NS: &str = "scarab-test";

type Posted = Arc<Mutex<Vec<Value>>>;

/// An API server that holds no Pod and keeps the ones it is sent.
async fn fake_api() -> (String, Posted) {
    let posted = Posted::default();
    let app = Router::new()
        .route(
            "/api/v1/namespaces/{ns}/pods/{name}",
            get(|| async {
                (
                    StatusCode::NOT_FOUND,
                    Json(json!({
                        "kind": "Status", "apiVersion": "v1", "metadata": {},
                        "status": "Failure", "reason": "NotFound", "code": 404,
                    })),
                )
            }),
        )
        .route(
            "/api/v1/namespaces/{ns}/pods",
            post(
                |State(posted): State<Posted>, Json(mut pod): Json<Value>| async move {
                    posted.lock().unwrap().push(pod.clone());
                    pod["metadata"]["uid"] = json!("pod-uid-1");
                    (StatusCode::CREATED, Json(pod))
                },
            ),
        )
        .with_state(posted.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), posted)
}

fn executor(url: &str, profiles: Value) -> K8sExecutor {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = kube::Config::new(url.parse().unwrap());
    let client = kube::Client::try_from(config).expect("kube client");
    K8sExecutor::with_client(NS, client)
        .with_placement(serde_json::from_value(json!({ "profiles": profiles })).unwrap())
}

fn step(id: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId("r1".into()),
        step: StepId(id.into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

fn spec(privileged: bool, profiles: &[&str]) -> StepSpec {
    serde_json::from_value(json!({
        "image": "busybox",
        "command": ["true"],
        "env": [],
        "privileged": privileged,
        "placement_profiles": profiles,
    }))
    .unwrap()
}

#[tokio::test]
async fn a_privileged_steps_pod_is_sent_to_the_privileged_only_nodes() {
    let (url, posted) = fake_api().await;
    let exec = executor(
        &url,
        json!([{ "name": "shed", "privileged_only": true,
                 "k8s": { "spec": { "nodeSelector": { "pool": "shed" } } } }]),
    );

    exec.launch(&step("flash"), &spec(true, &[]))
        .await
        .expect("launch");

    let pods = posted.lock().unwrap();
    assert_eq!(pods.len(), 1);
    let pod = &pods[0]["spec"];
    let container = pod["containers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "step")
        .expect("step container");
    assert_eq!(container["securityContext"]["privileged"], true, "{pod:#}");
    assert_eq!(pod["nodeSelector"], json!({ "pool": "shed" }), "{pod:#}");
}

// Attack: an ordinary Step's Run was created while `big` was an ordinary profile; the operator then marked `big` privileged-only, and the Step is launched, its Secrets with it, onto nodes a privileged container can read. Safe outcome: the launch is refused and no Pod is sent.
#[tokio::test]
async fn a_stored_ordinary_step_is_not_launched_on_a_profile_marked_since() {
    let (url, posted) = fake_api().await;
    let exec = executor(
        &url,
        json!([{ "name": "big", "privileged_only": true,
                 "k8s": { "spec": { "nodeSelector": { "pool": "big" } } } }]),
    );

    let refused = exec
        .launch(&step("lint"), &spec(false, &["big"]))
        .await
        .expect_err("not entitled");

    let ExecError::Refused(why) = refused else {
        panic!("a retry does not change it: {refused:?}");
    };
    assert!(
        why.contains("placement profile `big` is only for") && why.contains("step `lint`"),
        "{why}"
    );
    assert!(posted.lock().unwrap().is_empty());
}
