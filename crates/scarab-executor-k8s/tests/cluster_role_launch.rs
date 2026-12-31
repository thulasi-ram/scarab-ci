//! A step with cloud identities in a cluster that gives Pods a cloud role of
//! their ServiceAccount (git-bug 5eeceea), through `K8sExecutor::launch`
//! against a fake API server. An admission webhook adds a ServiceAccount
//! token for an audience to the step container; a cloud's SDK could read it
//! before the identity's credential, so the step is refused: from the dry
//! run, with no Pod stored, or, when the webhook takes no part in dry runs,
//! from the stored Pod, which is deleted before any Secret is written.
//! Hermetic: no cluster.

use std::sync::{Arc, Mutex};

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_engine::{
    AdmittedCloudIdentity, AdmittedCredential, ExecError, Executor, RunId, StepId, StepRun,
    StepSpec, StepStatus,
};
use scarab_executor_k8s::{K8sExecutor, PlacementConfig};

#[derive(Default)]
struct Fake {
    /// What admission adds to a Pod's `spec`: volumes, and mounts in the
    /// container named.
    volumes: Vec<Value>,
    mounted_in: &'static str,
    /// The webhook sees a dry run too.
    on_dry_run: bool,
    stored: Mutex<Option<Value>>,
    /// Pods POSTed to be stored, as sent.
    posted: Mutex<Vec<Value>>,
    deleted: Mutex<usize>,
    secrets: Mutex<usize>,
}

impl Fake {
    fn admitted(&self, mut pod: Value) -> Value {
        for volume in &self.volumes {
            push(&mut pod["spec"]["volumes"], volume.clone());
            for c in pod["spec"]["containers"].as_array_mut().unwrap() {
                if c["name"] == self.mounted_in {
                    let mount = json!({ "name": volume["name"], "mountPath": "/var/run/x" });
                    push(&mut c["volumeMounts"], mount);
                }
            }
        }
        pod
    }
}

/// Add `item` to `list`, a list the Pod may leave out.
fn push(list: &mut Value, item: Value) {
    if list.is_null() {
        *list = json!([]);
    }
    list.as_array_mut().unwrap().push(item);
}

fn not_found() -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({
            "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
            "reason": "NotFound", "code": 404, "message": "not found",
        })),
    )
}

async fn get_pod(State(fake): State<Arc<Fake>>) -> (StatusCode, Json<Value>) {
    match fake.stored.lock().unwrap().clone() {
        Some(pod) => (StatusCode::OK, Json(pod)),
        None => not_found(),
    }
}

async fn delete_pod(State(fake): State<Arc<Fake>>) -> (StatusCode, Json<Value>) {
    *fake.deleted.lock().unwrap() += 1;
    match fake.stored.lock().unwrap().take() {
        Some(pod) => (StatusCode::OK, Json(pod)),
        None => not_found(),
    }
}

async fn create_pod(
    State(fake): State<Arc<Fake>>,
    RawQuery(query): RawQuery,
    Json(mut pod): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let dry_run = query.is_some_and(|q| q.contains("dryRun=All"));
    if !dry_run {
        fake.posted.lock().unwrap().push(pod.clone());
    }
    pod["metadata"]["uid"] = json!("pod-uid-1");
    if !dry_run || fake.on_dry_run {
        pod = fake.admitted(pod);
    }
    if !dry_run {
        *fake.stored.lock().unwrap() = Some(pod.clone());
    }
    (StatusCode::CREATED, Json(pod))
}

async fn create_secret(
    State(fake): State<Arc<Fake>>,
    Json(secret): Json<Value>,
) -> (StatusCode, Json<Value>) {
    *fake.secrets.lock().unwrap() += 1;
    (StatusCode::CREATED, Json(secret))
}

/// The fake, and an executor on it as the server makes one.
async fn cluster(fake: Fake, placement: PlacementConfig) -> (Arc<Fake>, K8sExecutor) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let fake = Arc::new(fake);
    let app = Router::new()
        .route(
            "/api/v1/namespaces/{ns}/pods/{name}",
            get(get_pod).delete(delete_pod),
        )
        .route("/api/v1/namespaces/{ns}/pods", post(create_pod))
        .route("/api/v1/namespaces/{ns}/secrets", post(create_secret))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
    let exec = K8sExecutor::with_client("scarab-test", client).with_placement(placement);
    (fake, exec)
}

fn step() -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId("r1".into()),
        step: StepId("deploy".into()),
        status: StepStatus::Running,
        attempts: vec![],
        needs: vec![],
        gate_kind: None,
    }
}

/// A step that asks for the identity `deploy-aws`, and was admitted to it.
fn spec() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: vec![],
        org: None,
        project: None,
        identities: vec!["deploy-aws".into()],
        identity_targets: Default::default(),
        admitted_identities: vec![AdmittedCloudIdentity {
            usable_before_approval: false,
            name: "deploy-aws".into(),
            id: "ciabc".into(),
            environment: None,
            credential: AdmittedCredential::Token("v".into()),
            issued_at: 0,
            expires_at: 600,
        }],
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: vec![],
        uses: vec![],
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}

/// A projected ServiceAccount token volume, for `audience` when given.
fn token_volume(name: &str, audience: Option<&str>) -> Value {
    let mut token = json!({ "path": "token", "expirationSeconds": 3600 });
    if let Some(audience) = audience {
        token["audience"] = json!(audience);
    }
    json!({ "name": name, "projected": { "sources": [ { "serviceAccountToken": token } ] } })
}

/// The cluster gives the step a cloud role: refused, with no Pod stored when
/// the dry run shows it, and with the stored Pod deleted when it does not.
/// No Secret is written either way. A step whose identity was withheld is
/// refused too: it would run with the cluster's role in its place.
#[tokio::test]
async fn a_step_the_cluster_gives_a_cloud_role_is_refused() {
    let mut withheld = spec();
    withheld.admitted_identities.clear();
    for (on_dry_run, spec) in [(true, spec()), (false, spec()), (false, withheld)] {
        let (fake, exec) = cluster(
            Fake {
                volumes: vec![token_volume("cloud-token", Some("sts.example"))],
                mounted_in: "step",
                on_dry_run,
                ..Fake::default()
            },
            PlacementConfig::default(),
        )
        .await;
        let err = exec.launch(&step(), &spec).await.expect_err("refused");
        let ExecError::Refused(why) = &err else {
            panic!("{err:?}");
        };
        assert!(
            why.contains("ServiceAccount `default` for `sts.example`"),
            "{why}"
        );
        let stored = usize::from(!on_dry_run);
        assert_eq!(fake.posted.lock().unwrap().len(), stored);
        assert_eq!(*fake.deleted.lock().unwrap(), stored);
        assert!(fake.stored.lock().unwrap().is_none());
        assert_eq!(*fake.secrets.lock().unwrap(), 0);
    }
}

/// Launched: the Kubernetes API token (no audience) in the step container, a
/// token for an audience that the step container does not mount, and one the
/// operator's baseline adds.
#[tokio::test]
async fn a_token_that_is_no_cloud_role_of_the_step_is_accepted() {
    let operators = token_volume("vault-token", Some("vault"));
    let with_volume = PlacementConfig {
        baseline: Some(json!({ "spec": {
            "volumes": [operators],
            "containers": [ {
                "name": "step",
                "volumeMounts": [ { "name": "vault-token", "mountPath": "/vault" } ],
            } ],
        } })),
        ..PlacementConfig::default()
    };
    for (volumes, mounted_in, placement) in [
        (
            vec![token_volume("kube-api-access-x", None)],
            "step",
            PlacementConfig::default(),
        ),
        (
            vec![token_volume("mesh-token", Some("mesh-ca"))],
            "mesh-proxy",
            PlacementConfig::default(),
        ),
        (vec![], "", with_volume),
    ] {
        let case = format!("{volumes:?}");
        let (fake, exec) = cluster(
            Fake {
                volumes,
                mounted_in,
                on_dry_run: true,
                ..Fake::default()
            },
            placement,
        )
        .await;
        exec.launch(&step(), &spec())
            .await
            .unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert_eq!(*fake.deleted.lock().unwrap(), 0, "{case}");
        assert_eq!(*fake.secrets.lock().unwrap(), 1, "{case}");
    }
}

/// An upgrade finds the Pod a version before 0.26.0 made with the
/// placement's ServiceAccount. One that never started is replaced; one that
/// started keeps running, as a deploy killed half way does more harm.
#[tokio::test]
async fn an_earlier_versions_pod_with_a_service_account_is_replaced_only_unstarted() {
    for started in [false, true] {
        let (fake, exec) = cluster(Fake::default(), PlacementConfig::default()).await;
        exec.launch(&step(), &spec()).await.expect("launched");
        {
            let mut stored = fake.stored.lock().unwrap();
            let pod = stored.as_mut().unwrap();
            pod["spec"]["serviceAccountName"] = json!("ci-base");
            if started {
                pod["status"] = json!({ "containerStatuses": [ {
                    "name": "step", "image": "busybox", "imageID": "", "ready": true,
                    "restartCount": 0,
                    "state": { "running": { "startedAt": "2026-12-22T00:00:00Z" } },
                } ] });
            }
        }
        let again = exec.launch(&step(), &spec()).await;
        if started {
            again.expect("adopted");
        } else {
            assert!(
                matches!(&again, Err(ExecError::Launch(why)) if why.contains("`ci-base`")),
                "{again:?}"
            );
        }
        assert_eq!(*fake.deleted.lock().unwrap(), usize::from(!started));
    }
}
