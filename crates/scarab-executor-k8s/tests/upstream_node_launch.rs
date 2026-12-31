//! Node stickiness at launch (GH 287): `K8sExecutor::launch` against a fake
//! API server. A step with one upstream reads that upstream's Pod once (from
//! the watch cache, attempt Pods only) and prefers its node; when the read
//! fails the Pod is created without the preference. Hermetic: no cluster.

use std::sync::{Arc, Mutex};

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::{pod_name, K8sExecutor};

const NS: &str = "scarab-test";

struct Fake {
    /// The queries of the Pod LISTs, in order.
    lists: Mutex<Vec<String>>,
    /// The Pods POSTed.
    pods: Mutex<Vec<Value>>,
    /// The LIST answers 500.
    list_fails: bool,
    /// The Pods the LIST returns.
    listed: Vec<Value>,
}

async fn fake_api(list_fails: bool, listed: Vec<Value>) -> (String, Arc<Fake>) {
    let fake = Arc::new(Fake {
        lists: Mutex::default(),
        pods: Mutex::default(),
        list_fails,
        listed,
    });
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
            get(
                |State(fake): State<Arc<Fake>>, RawQuery(q): RawQuery| async move {
                    fake.lists.lock().unwrap().push(q.unwrap_or_default());
                    if fake.list_fails {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({
                                "kind": "Status", "apiVersion": "v1", "metadata": {},
                                "status": "Failure", "reason": "InternalError", "code": 500,
                            })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "kind": "PodList", "apiVersion": "v1",
                            "metadata": { "resourceVersion": "7" },
                            "items": fake.listed,
                        })),
                    )
                },
            )
            .post(
                |State(fake): State<Arc<Fake>>, Json(mut pod): Json<Value>| async move {
                    fake.pods.lock().unwrap().push(pod.clone());
                    pod["metadata"]["uid"] = json!("pod-uid-1");
                    (StatusCode::CREATED, Json(pod))
                },
            ),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

fn executor(url: &str) -> K8sExecutor {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = kube::Config::new(url.parse().unwrap());
    let client = kube::Client::try_from(config).expect("kube client");
    K8sExecutor::with_client(NS, client)
}

fn step(id: &str, needs: &[&str]) -> StepRun {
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
        needs: needs.iter().map(|n| StepId((*n).into())).collect(),
        gate_kind: None,
    }
}

fn spec() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        check_lane: None,
        allow_failure: None,
    }
}

/// The finished Pod of `build`'s attempt `a1`, on `node-7`.
fn upstream_pod() -> Value {
    json!({
        "metadata": {
            "name": pod_name(&step("build", &[])),
            "creationTimestamp": "2026-12-08T10:00:00Z",
            "labels": { "scarab.io/attempt": "a1" },
        },
        "spec": { "nodeName": "node-7", "containers": [{ "name": "step", "image": "i" }] },
        "status": { "phase": "Succeeded" },
    })
}

fn preferred(pod: &Value) -> Value {
    pod["spec"]["affinity"]["nodeAffinity"]["preferredDuringSchedulingIgnoredDuringExecution"]
        .clone()
}

#[tokio::test]
async fn a_found_upstream_node_is_preferred_and_read_once_for_a_fan_out() {
    let (url, fake) = fake_api(false, vec![upstream_pod()]).await;
    let exec = executor(&url);

    for id in ["test-a", "test-b"] {
        exec.launch(&step(id, &["build"]), &spec())
            .await
            .expect("launch");
    }

    let pods = fake.pods.lock().unwrap();
    for pod in pods.iter() {
        assert_eq!(
            preferred(pod),
            json!([{
                "weight": 50,
                "preference": { "matchFields": [
                    { "key": "metadata.name", "operator": "In", "values": ["node-7"] }
                ]},
            }]),
            "{pod:#}"
        );
    }
    let lists = fake.lists.lock().unwrap();
    assert_eq!(lists.len(), 1, "one LIST for two steps off one upstream");
    assert!(lists[0].contains("resourceVersion=0"), "{}", lists[0]);
    assert!(lists[0].contains("scarab.io%2Fattempt"), "{}", lists[0]);
    assert!(lists[0].contains("%21scarab.io%2Fdebug"), "{}", lists[0]);
}

#[tokio::test]
async fn a_failed_read_creates_the_pod_without_the_preference() {
    let (url, fake) = fake_api(true, vec![]).await;
    let exec = executor(&url);

    exec.launch(&step("test", &["build"]), &spec())
        .await
        .expect("a failed LIST does not fail the launch");

    let pods = fake.pods.lock().unwrap();
    assert_eq!(pods.len(), 1);
    assert_eq!(preferred(&pods[0]), Value::Null, "{:#}", pods[0]);
    assert_eq!(fake.lists.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_step_with_no_upstream_reads_nothing() {
    let (url, fake) = fake_api(false, vec![upstream_pod()]).await;
    let exec = executor(&url);

    exec.launch(&step("build", &[]), &spec()).await.unwrap();

    assert!(fake.lists.lock().unwrap().is_empty());
    assert_eq!(preferred(&fake.pods.lock().unwrap()[0]), Value::Null);
}
