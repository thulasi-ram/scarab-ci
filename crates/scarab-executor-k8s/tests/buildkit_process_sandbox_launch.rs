//! A build step's Pod for BuildKit's process sandbox (git-bug dfa1b5f),
//! through `K8sExecutor::launch` against a fake API server. With the
//! sandbox on (opt-in), the Pod it POSTs has `hostUsers: false`, the build container's `procMount: Unmasked` and
//! the subid volume. When the API server stores it without those fields (a
//! feature gate off drops them), the launch deletes the Pod and refuses the
//! step, naming the chart value that turns the sandbox off: on the create,
//! on the create race (409) and on a re-drive that finds the Pod. Hermetic:
//! no cluster.

use std::sync::{Arc, Mutex};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_engine::{
    ExecError, Executor, RunId, SandboxConfig, StepId, StepRun, StepSpec, StepStatus,
};
use scarab_executor_k8s::K8sExecutor;

const NS: &str = "scarab-test";

/// What the fake API server does with a Pod create.
#[derive(Clone, Copy, Default)]
struct Cluster {
    /// It stores the Pod without `hostUsers` and `procMount`, as an API
    /// server with `UserNamespacesSupport` and `ProcMountType` off does.
    drops_fields: bool,
    /// It answers 409, as when a concurrent launcher created the Pod first;
    /// the Pod is stored all the same.
    conflict: bool,
}

#[derive(Default)]
struct Fake {
    cluster: Cluster,
    /// The Pod a GET returns; `None` answers 404.
    stored: Mutex<Option<Value>>,
    /// Pods POSTed, as sent.
    posted: Mutex<Vec<Value>>,
    /// Pods DELETEd, by name.
    deleted: Mutex<Vec<String>>,
}

fn status(code: StatusCode, reason: &str, message: String) -> (StatusCode, Json<Value>) {
    (
        code,
        Json(json!({
            "kind": "Status", "apiVersion": "v1", "metadata": {},
            "status": "Failure", "reason": reason, "code": code.as_u16(),
            "message": message,
        })),
    )
}

/// The Pod as an API server without user namespaces for Pods stores it.
fn without_fields(mut pod: Value) -> Value {
    if let Some(spec) = pod["spec"].as_object_mut() {
        spec.remove("hostUsers");
    }
    for c in pod["spec"]["containers"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        if let Some(sc) = c["securityContext"].as_object_mut() {
            sc.remove("procMount");
        }
    }
    pod
}

async fn fake_api(fake: Fake) -> (String, Arc<Fake>) {
    let fake = Arc::new(fake);
    let app = Router::new()
        .route(
            "/api/v1/namespaces/{ns}/pods/{name}",
            get(
                |State(fake): State<Arc<Fake>>, Path((_ns, name)): Path<(String, String)>| async move {
                    match fake.stored.lock().unwrap().clone() {
                        Some(pod) => (StatusCode::OK, Json(pod)),
                        None => status(
                            StatusCode::NOT_FOUND,
                            "NotFound",
                            format!("pods \"{name}\" not found"),
                        ),
                    }
                },
            )
            .delete(
                |State(fake): State<Arc<Fake>>, Path((_ns, name)): Path<(String, String)>| async move {
                    fake.deleted.lock().unwrap().push(name.clone());
                    match fake.stored.lock().unwrap().take() {
                        Some(pod) => (StatusCode::OK, Json(pod)),
                        None => status(
                            StatusCode::NOT_FOUND,
                            "NotFound",
                            format!("pods \"{name}\" not found"),
                        ),
                    }
                },
            ),
        )
        .route(
            "/api/v1/namespaces/{ns}/pods",
            post(
                |State(fake): State<Arc<Fake>>, Json(pod): Json<Value>| async move {
                    fake.posted.lock().unwrap().push(pod.clone());
                    let mut stored = pod;
                    stored["metadata"]["uid"] = json!("pod-uid-1");
                    if fake.cluster.drops_fields {
                        stored = without_fields(stored);
                    }
                    *fake.stored.lock().unwrap() = Some(stored.clone());
                    if fake.cluster.conflict {
                        return status(
                            StatusCode::CONFLICT,
                            "AlreadyExists",
                            "pods already exists".into(),
                        );
                    }
                    (StatusCode::CREATED, Json(stored))
                },
            ),
        )
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

/// An executor as the server makes it with no setting: the sandbox off.
fn default_executor(url: &str) -> K8sExecutor {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = kube::Config::new(url.parse().unwrap());
    let client = kube::Client::try_from(config).expect("kube client");
    K8sExecutor::with_client(NS, client)
}

/// An executor the operator opted in to the sandbox
/// (`SCARAB_BUILDKIT_PROCESS_SANDBOX=true`).
fn executor(url: &str) -> K8sExecutor {
    default_executor(url).with_buildkit_process_sandbox(true)
}

fn step() -> StepRun {
    StepRun {
        key: None,
        run: RunId("r1".into()),
        step: StepId("image/build[arch=native]".into()),
        status: StepStatus::Running,
        attempts: vec![],
        needs: vec![],
        gate_kind: None,
    }
}

/// The build library's build Step, as Run creation stores it.
fn build_spec() -> StepSpec {
    StepSpec {
        image: "moby/buildkit:rootless@sha256:abc".into(),
        command: vec!["/bin/sh".into(), "-c".into(), "exit 0".into()],
        env: vec![],
        secrets: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(600),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: Some(SandboxConfig {
            sandbox: scarab_pipeline::Sandbox::RootlessBuildkit,
            org: "acme".into(),
            library: "ab".repeat(32),
        }),
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        oidc_token: None,
        service_take: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
    }
}

/// The step container of a Pod's JSON.
fn step_container(pod: &Value) -> &Value {
    pod["spec"]["containers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "step")
        .expect("a step container")
}

/// The step container's value of the env the build library reads.
fn sandbox_env(pod: &Value) -> Option<String> {
    step_container(pod)["env"]
        .as_array()?
        .iter()
        .find(|e| e["name"] == scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV)
        .and_then(|e| e["value"].as_str().map(str::to_string))
}

/// The Pod the launch sends has every field the process sandbox needs, and
/// a Pod stored with them is launched. Removing the sandbox from the launch
/// path fails this test.
#[tokio::test]
async fn the_launch_sends_the_process_sandbox_pod() {
    let (url, fake) = fake_api(Fake::default()).await;
    executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let posted = fake.posted.lock().unwrap();
    assert_eq!(posted.len(), 1);
    let pod = &posted[0];
    assert_eq!(pod["spec"]["hostUsers"], json!(false), "{pod:#}");
    assert_eq!(
        step_container(pod)["securityContext"]["procMount"],
        json!("Unmasked")
    );
    assert!(pod["spec"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["name"] == "scarab-buildkit-subid" && v["downwardAPI"].is_object()));
    assert_eq!(sandbox_env(pod).as_deref(), Some("true"));
    assert!(fake.deleted.lock().unwrap().is_empty());
}

/// By default the launch sends the Pod of 0.11.1 and tells the build library
/// so; nothing is checked or deleted.
#[tokio::test]
async fn the_fallback_sends_the_earlier_pod() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            drops_fields: true,
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    default_executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let posted = fake.posted.lock().unwrap();
    assert_eq!(posted[0]["spec"].get("hostUsers"), None);
    assert_eq!(sandbox_env(&posted[0]).as_deref(), Some("false"));
    assert!(fake.deleted.lock().unwrap().is_empty());
}

/// The API server stores the Pod without the fields: the launch deletes it
/// and refuses the step (not a launch error the scheduler retries), on the
/// create and on the create race alike.
#[tokio::test]
async fn a_pod_stored_without_the_fields_is_deleted_and_refused() {
    for conflict in [false, true] {
        let (url, fake) = fake_api(Fake {
            cluster: Cluster {
                drops_fields: true,
                conflict,
            },
            ..Fake::default()
        })
        .await;
        let err = executor(&url)
            .launch(&step(), &build_spec())
            .await
            .expect_err("refused");
        let ExecError::Refused(why) = &err else {
            panic!("conflict {conflict}: {err:?}");
        };
        assert!(why.contains("scarab.build.processSandbox: false"), "{why}");
        assert!(why.contains("`hostUsers: false`"), "{why}");
        assert_eq!(fake.deleted.lock().unwrap().len(), 1, "conflict {conflict}");
        assert!(fake.stored.lock().unwrap().is_none());
    }
}

/// A re-drive finds such a Pod already there (a launcher stopped between
/// the create and its check): deleted and refused, and no Pod is created.
#[tokio::test]
async fn an_existing_pod_without_the_fields_is_deleted_and_refused() {
    let (url, fake) = fake_api(Fake::default()).await;
    // The Pod a first launch made, as a cluster without the fields stores it.
    executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let stored = without_fields(fake.stored.lock().unwrap().clone().unwrap());
    *fake.stored.lock().unwrap() = Some(stored);
    fake.posted.lock().unwrap().clear();

    let err = executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect_err("refused");
    assert!(
        matches!(&err, ExecError::Refused(why) if why.contains("scarab.build.processSandbox")),
        "{err:?}"
    );
    assert!(fake.posted.lock().unwrap().is_empty());
    assert_eq!(fake.deleted.lock().unwrap().len(), 1);
}
