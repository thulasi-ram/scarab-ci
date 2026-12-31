//! A build step's Pod for BuildKit's process sandbox (git-bug dfa1b5f),
//! through `K8sExecutor::launch` and `poll` against a fake API server. With
//! the sandbox on (the default), the Pod it POSTs has `hostUsers: false`, the
//! build container's `procMount: Unmasked` and the subid volume. When the
//! API server would store it without those fields (a feature gate off drops
//! them), the dry run that comes first shows it and the step is refused
//! with no Pod stored; when it stores it so anyway, the launch deletes the
//! Pod (grace 0, its uid as a precondition) and refuses the step, naming the
//! chart value that turns the sandbox off: on the create, on the create race
//! (409) and on a re-drive that finds the Pod. A Pod the API server refuses
//! for those fields fails the step the same way. A Pod the node cannot start
//! in a user namespace fails from its kubelet Events on `poll`. The server's
//! startup check (`check_process_sandbox`) asks with a dry run and changes
//! nothing. Hermetic: no cluster.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::{
    ExecError, Executor, RunId, SandboxConfig, StepId, StepRun, StepSpec, StepStatus,
};
use scarab_executor_k8s::{K8sExecutor, ProcessSandboxCheck};

const NS: &str = "scarab-test";

/// What the fake API server does with a Pod create.
#[derive(Clone, Default)]
struct Cluster {
    /// A dry-run create answers the Pod without `hostUsers` and
    /// `procMount`, as an API server with `UserNamespacesSupport` and
    /// `ProcMountType` off does.
    dry_run_drops_fields: bool,
    /// A dry-run create fails (a webhook that does not accept dry runs).
    dry_run_fails: bool,
    /// A dry-run create is never answered.
    dry_run_hangs: bool,
    /// Every create, dry run or not, is refused with this status and
    /// message, and nothing is stored.
    refuses: Option<(StatusCode, &'static str)>,
    /// The create stores the Pod without those fields.
    stores_without_fields: bool,
    /// The create stores the Pod without any trace of the sandbox, the subid
    /// volume, its mounts and its annotation gone too, as an admission
    /// webhook could.
    stores_without_sandbox: bool,
    /// It answers 409, as when a concurrent launcher created the Pod first;
    /// the Pod is stored all the same.
    conflict: bool,
    /// Before a DELETE is read, another launcher has deleted the Pod and
    /// created this one under its name (its own uid).
    replaced_by: Option<Value>,
    /// What a LIST of Events answers: `Ok` the items, `Err` the status code.
    events: Option<Result<Vec<Value>, StatusCode>>,
}

#[derive(Default)]
struct Fake {
    cluster: Cluster,
    /// The Pod a GET returns; `None` answers 404.
    stored: Mutex<Option<Value>>,
    /// Pods POSTed to be stored, as sent.
    posted: Mutex<Vec<Value>>,
    /// Pods POSTed as dry runs, as sent.
    dry_runs: Mutex<Vec<Value>>,
    /// Signalled when a dry run arrives, before it is answered.
    dry_run_arrived: tokio::sync::Notify,
    /// DELETEs: the name and the `DeleteOptions` body.
    deleted: Mutex<Vec<(String, Value)>>,
    /// Secrets POSTed.
    secrets: Mutex<Vec<Value>>,
    /// The step's identity Secret, which a refresh reads and replaces.
    identity_secret: Mutex<Option<Value>>,
    /// The query strings of the Event LISTs.
    event_lists: Mutex<Vec<String>>,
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

/// [`without_fields`], and without what says the Pod was made for the
/// sandbox.
fn without_sandbox(pod: Value) -> Value {
    let mut pod = without_fields(pod);
    pod["metadata"]["annotations"] = json!({});
    let volume = |v: &Value| v["name"] != "scarab-buildkit-subid";
    pod["spec"]["volumes"]
        .as_array_mut()
        .unwrap()
        .retain(volume);
    for c in pod["spec"]["containers"].as_array_mut().unwrap() {
        if let Some(mounts) = c["volumeMounts"].as_array_mut() {
            mounts.retain(volume);
        }
    }
    pod
}

async fn get_pod(
    State(fake): State<Arc<Fake>>,
    Path((_ns, name)): Path<(String, String)>,
) -> (StatusCode, Json<Value>) {
    match fake.stored.lock().unwrap().clone() {
        Some(pod) => (StatusCode::OK, Json(pod)),
        None => status(
            StatusCode::NOT_FOUND,
            "NotFound",
            format!("pods \"{name}\" not found"),
        ),
    }
}

/// A DELETE honours the uid precondition as the API server does: 409 when
/// the Pod under the name has another uid.
async fn delete_pod(
    State(fake): State<Arc<Fake>>,
    Path((_ns, name)): Path<(String, String)>,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let options: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.deleted
        .lock()
        .unwrap()
        .push((name.clone(), options.clone()));
    if let Some(other) = fake.cluster.replaced_by.clone() {
        let mut stored = fake.stored.lock().unwrap();
        if stored.as_ref().map(|p| &p["metadata"]["uid"]) != Some(&other["metadata"]["uid"]) {
            *stored = Some(other);
        }
    }
    let mut stored = fake.stored.lock().unwrap();
    let Some(pod) = stored.clone() else {
        return status(
            StatusCode::NOT_FOUND,
            "NotFound",
            format!("pods \"{name}\" not found"),
        );
    };
    if let Some(uid) = options["preconditions"]["uid"].as_str() {
        if pod["metadata"]["uid"] != json!(uid) {
            return status(
                StatusCode::CONFLICT,
                "Conflict",
                format!("Precondition failed: UID in precondition: {uid}"),
            );
        }
    }
    *stored = None;
    (StatusCode::OK, Json(pod))
}

async fn create_pod(
    State(fake): State<Arc<Fake>>,
    RawQuery(query): RawQuery,
    Json(pod): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mut answer = pod.clone();
    answer["metadata"]["uid"] = json!("pod-uid-1");
    let dry_run = query.is_some_and(|q| q.contains("dryRun=All"));
    if let Some((code, message)) = fake.cluster.refuses {
        if dry_run {
            fake.dry_runs.lock().unwrap().push(pod);
        } else {
            fake.posted.lock().unwrap().push(pod);
        }
        return status(code, "Invalid", message.into());
    }
    if dry_run {
        fake.dry_runs.lock().unwrap().push(pod);
        fake.dry_run_arrived.notify_one();
        if fake.cluster.dry_run_hangs {
            std::future::pending::<()>().await;
        }
        if fake.cluster.dry_run_fails {
            return status(
                StatusCode::BAD_REQUEST,
                "BadRequest",
                "admission webhook \"x\" does not support dry run".into(),
            );
        }
        if fake.cluster.dry_run_drops_fields {
            answer = without_fields(answer);
        }
        return (StatusCode::CREATED, Json(answer));
    }
    fake.posted.lock().unwrap().push(pod);
    if fake.cluster.stores_without_fields {
        answer = without_fields(answer);
    }
    if fake.cluster.stores_without_sandbox {
        answer = without_sandbox(answer);
    }
    *fake.stored.lock().unwrap() = Some(answer.clone());
    if fake.cluster.conflict {
        return status(
            StatusCode::CONFLICT,
            "AlreadyExists",
            "pods already exists".into(),
        );
    }
    (StatusCode::CREATED, Json(answer))
}

async fn create_secret(
    State(fake): State<Arc<Fake>>,
    Json(secret): Json<Value>,
) -> (StatusCode, Json<Value>) {
    fake.secrets.lock().unwrap().push(secret.clone());
    (StatusCode::CREATED, Json(secret))
}

async fn get_secret(State(fake): State<Arc<Fake>>) -> (StatusCode, Json<Value>) {
    match fake.identity_secret.lock().unwrap().clone() {
        Some(secret) => (StatusCode::OK, Json(secret)),
        None => status(StatusCode::NOT_FOUND, "NotFound", "no secret".into()),
    }
}

async fn replace_secret(
    State(fake): State<Arc<Fake>>,
    Json(secret): Json<Value>,
) -> (StatusCode, Json<Value>) {
    *fake.identity_secret.lock().unwrap() = Some(secret.clone());
    (StatusCode::OK, Json(secret))
}

async fn list_events(
    State(fake): State<Arc<Fake>>,
    RawQuery(query): RawQuery,
) -> (StatusCode, Json<Value>) {
    fake.event_lists
        .lock()
        .unwrap()
        .push(query.unwrap_or_default());
    match fake.cluster.events.clone() {
        Some(Ok(items)) => (
            StatusCode::OK,
            Json(json!({
                "kind": "EventList", "apiVersion": "v1", "metadata": {}, "items": items,
            })),
        ),
        Some(Err(code)) => status(code, "Forbidden", "events is forbidden".into()),
        None => status(StatusCode::NOT_FOUND, "NotFound", "no route".into()),
    }
}

async fn fake_api(fake: Fake) -> (String, Arc<Fake>) {
    let fake = Arc::new(fake);
    let app = Router::new()
        .route(
            "/api/v1/namespaces/{ns}/pods/{name}",
            get(get_pod).delete(delete_pod),
        )
        .route("/api/v1/namespaces/{ns}/pods", post(create_pod))
        .route("/api/v1/namespaces/{ns}/secrets", post(create_secret))
        .route(
            "/api/v1/namespaces/{ns}/secrets/{name}",
            get(get_secret).put(replace_secret),
        )
        .route("/api/v1/namespaces/{ns}/events", get(list_events))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

/// An executor as the server makes it with no setting: the sandbox on.
fn executor(url: &str) -> K8sExecutor {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let config = kube::Config::new(url.parse().unwrap());
    let client = kube::Client::try_from(config).expect("kube client");
    K8sExecutor::with_client(NS, client)
}

/// An executor the operator turned the sandbox off for
/// (`SCARAB_BUILDKIT_PROCESS_SANDBOX=off`).
fn off_executor(url: &str) -> K8sExecutor {
    executor(url).with_buildkit_process_sandbox(false)
}

fn step() -> StepRun {
    StepRun {
        check_lane: None,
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
        secret_inputs: vec![],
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
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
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

/// Each DELETE asked for grace 0 with the refused Pod's uid as its
/// precondition.
fn assert_deletes_at_once(fake: &Fake) {
    for (name, options) in fake.deleted.lock().unwrap().iter() {
        assert_eq!(options["gracePeriodSeconds"], json!(0), "{name}: {options}");
        assert_eq!(
            options["preconditions"]["uid"],
            json!("pod-uid-1"),
            "{name}: {options}"
        );
    }
}

/// The Pod the launch sends has every field the process sandbox needs, a
/// dry run of it comes first, and a Pod stored with them is launched.
/// Removing the sandbox from the launch path fails this test.
#[tokio::test]
async fn the_launch_sends_the_process_sandbox_pod() {
    let (url, fake) = fake_api(Fake::default()).await;
    executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let posted = fake.posted.lock().unwrap();
    assert_eq!(posted.len(), 1);
    assert_eq!(fake.dry_runs.lock().unwrap().len(), 1);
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

/// With the sandbox off the launch sends the Pod of 0.11.1 and tells the
/// build library so; nothing is dry-run, checked or deleted.
#[tokio::test]
async fn the_sandbox_off_sends_the_earlier_pod() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            dry_run_drops_fields: true,
            stores_without_fields: true,
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    off_executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let posted = fake.posted.lock().unwrap();
    assert_eq!(posted[0]["spec"].get("hostUsers"), None);
    assert_eq!(sandbox_env(&posted[0]).as_deref(), Some("false"));
    assert!(fake.dry_runs.lock().unwrap().is_empty());
    assert!(fake.deleted.lock().unwrap().is_empty());
}

/// [`build_spec`] for a build step that reads the secret `NPM_TOKEN`, as a
/// launch that resolved it.
fn secret_spec() -> StepSpec {
    let mut spec = build_spec();
    spec.secrets = vec![scarab_pipeline::SecretRef::file("NPM_TOKEN")];
    spec.resolved_secrets =
        scarab_engine::ResolvedSecrets(vec![("NPM_TOKEN".into(), b"v".to_vec())]);
    spec
}

/// A build step per kind of credential, and what a refusal calls it.
fn credential_specs() -> Vec<(&'static str, StepSpec)> {
    let mut forge = build_spec();
    forge.forge_token = Some(scarab_engine::ForgeTokenConfig {
        access: scarab_pipeline::ForgeToken::Read,
        owner: "acme".into(),
        name: "web".into(),
        read_only: false,
        trusted_library: None,
        credential: Some(scarab_engine::ForgeCredential {
            username: "x-access-token".into(),
            token: "v".into(),
            minted: true,
        }),
    });
    let mut identity = build_spec();
    identity.identities = vec!["cache-aws".into()];
    identity.admitted_identities = vec![scarab_engine::AdmittedCloudIdentity {
        usable_before_approval: false,
        name: "cache-aws".into(),
        id: "ciabc".into(),
        environment: None,
        credential: scarab_engine::AdmittedCredential::Token("v".into()),
        issued_at: 0,
        expires_at: 600,
    }];
    vec![
        ("the secret `NPM_TOKEN`", secret_spec()),
        ("a forge token", forge),
        ("the cloud identity `cache-aws`", identity),
    ]
}

/// The same step as a launch that holds no credential for it (a fork pull
/// request's Run, say).
fn without_credentials(spec: &StepSpec) -> StepSpec {
    let mut spec = spec.clone();
    spec.resolved_secrets = Default::default();
    spec.admitted_identities.clear();
    if let Some(forge) = spec.forge_token.as_mut() {
        forge.credential = None;
    }
    spec
}

fn assert_refused_holding(held: &str, err: &ExecError) {
    assert!(
        matches!(err, ExecError::Refused(why)
            if why.contains(held) && why.contains("process sandbox is off")),
        "{held}: {err:?}"
    );
}

/// With the sandbox off, a build step that holds a secret, a forge token or
/// a cloud identity credential is refused (not a launch error the scheduler
/// retries) with no Pod stored. A launch that holds none still builds, and a
/// re-drive that then holds one deletes that Pod instead of writing the
/// credential for it.
#[tokio::test]
async fn the_sandbox_off_refuses_a_build_that_holds_a_credential() {
    for (held, spec) in credential_specs() {
        let (url, fake) = fake_api(Fake::default()).await;
        let exec = off_executor(&url);

        let err = exec.launch(&step(), &spec).await.expect_err("refused");
        assert_refused_holding(held, &err);
        assert!(fake.posted.lock().unwrap().is_empty(), "{held}");

        exec.launch(&step(), &without_credentials(&spec))
            .await
            .unwrap_or_else(|e| panic!("launched without {held}: {e:?}"));
        assert_eq!(fake.posted.lock().unwrap().len(), 1, "{held}");

        let err = exec.launch(&step(), &spec).await.expect_err("refused");
        assert_refused_holding(held, &err);
        assert_eq!(fake.deleted.lock().unwrap().len(), 1, "{held}");
        assert_deletes_at_once(&fake);
        assert!(fake.secrets.lock().unwrap().is_empty(), "{held}");
    }
}

/// With the sandbox on, the build step's Pod mounts its secrets and the
/// launch writes them.
#[tokio::test]
async fn the_sandbox_on_gives_a_build_its_secrets() {
    let (url, fake) = fake_api(Fake::default()).await;
    executor(&url)
        .launch(&step(), &secret_spec())
        .await
        .expect("launched");
    let posted = fake.posted.lock().unwrap();
    assert!(
        step_container(&posted[0])["volumeMounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["mountPath"] == "/scarab/secrets" && m["readOnly"] == json!(true)),
        "{:#}",
        posted[0]
    );
    assert_eq!(fake.secrets.lock().unwrap().len(), 1);
}

/// The dry run shows the API server would drop the fields: the step is
/// refused and no Pod is stored, so none runs between a create and a
/// delete.
#[tokio::test]
async fn a_pod_the_api_server_would_store_without_the_fields_is_never_created() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            dry_run_drops_fields: true,
            stores_without_fields: true,
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let err = executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect_err("refused");
    let ExecError::Refused(why) = &err else {
        panic!("{err:?}");
    };
    assert!(
        why.contains("scarab.build.processSandbox: \"off\""),
        "{why}"
    );
    assert!(why.contains("`hostUsers: false`"), "{why}");
    assert!(why.contains("No Pod was created"), "{why}");
    assert_eq!(fake.dry_runs.lock().unwrap().len(), 1);
    assert!(fake.posted.lock().unwrap().is_empty());
    assert!(fake.deleted.lock().unwrap().is_empty());
}

/// A placement that puts the Pod on the host network is refused before
/// anything is sent: Kubernetes would refuse `hostUsers: false` with it,
/// and the launch error would be retried until the Run dead-letters.
#[tokio::test]
async fn a_placement_kubernetes_would_refuse_with_the_sandbox_is_refused_before_any_request() {
    let (url, fake) = fake_api(Fake::default()).await;
    let placement = scarab_executor_k8s::PlacementConfig {
        baseline: Some(json!({ "spec": { "hostNetwork": true } })),
        ..Default::default()
    };
    let err = executor(&url)
        .with_placement(placement)
        .launch(&step(), &build_spec())
        .await
        .expect_err("refused");
    let ExecError::Refused(why) = &err else {
        panic!("{err:?}");
    };
    assert!(why.contains("`hostNetwork: true`"), "{why}");
    assert!(why.contains("No Pod was created"), "{why}");
    assert!(fake.dry_runs.lock().unwrap().is_empty());
    assert!(fake.posted.lock().unwrap().is_empty());
}

/// The API server answers the dry run with the fields (or a webhook does
/// not accept dry runs) and stores the Pod without them: the check after
/// the create deletes it at once and refuses the step (not a launch error
/// the scheduler retries), on the create and on the create race alike.
#[tokio::test]
async fn a_pod_stored_without_the_fields_is_deleted_and_refused() {
    for (conflict, dry_run_fails) in [(false, false), (true, false), (false, true)] {
        let (url, fake) = fake_api(Fake {
            cluster: Cluster {
                stores_without_fields: true,
                conflict,
                dry_run_fails,
                ..Cluster::default()
            },
            ..Fake::default()
        })
        .await;
        let err = executor(&url)
            .launch(&step(), &build_spec())
            .await
            .expect_err("refused");
        let case = format!("conflict {conflict}, dry run fails {dry_run_fails}");
        let ExecError::Refused(why) = &err else {
            panic!("{case}: {err:?}");
        };
        assert!(
            why.contains("scarab.build.processSandbox: \"off\""),
            "{why}"
        );
        assert!(why.contains("`hostUsers: false`"), "{why}");
        assert!(why.contains("The Pod was deleted"), "{why}");
        assert_eq!(fake.deleted.lock().unwrap().len(), 1, "{case}");
        assert_deletes_at_once(&fake);
        assert!(fake.stored.lock().unwrap().is_none(), "{case}");
    }
}

/// While the refused Pod was deleted, another launcher deleted it and
/// created its own under the name: the uid precondition answers 409, and
/// the launch adopts the Pod now there instead of refusing the step for a
/// Pod that is gone.
#[tokio::test]
async fn a_pod_replaced_while_it_is_deleted_is_adopted() {
    // The other launcher's Pod, stored with the fields.
    let (url, probe) = fake_api(Fake::default()).await;
    executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let mut theirs = probe.stored.lock().unwrap().clone().unwrap();
    theirs["metadata"]["uid"] = json!("pod-uid-2");

    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            stores_without_fields: true,
            replaced_by: Some(theirs),
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let handle = executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("adopted");
    assert_eq!(handle.0, scarab_executor_k8s::pod_name(&step()));
    assert_eq!(fake.deleted.lock().unwrap().len(), 1);
    assert_deletes_at_once(&fake);
    assert_eq!(
        fake.stored.lock().unwrap().as_ref().unwrap()["metadata"]["uid"],
        json!("pod-uid-2")
    );
}

/// The Pod that took the name is refused too (another launcher on the same
/// cluster stored it without the fields): the launch does not loop on it
/// and does not refuse the step for it either. It fails to be retried, and
/// the retry finds whatever then holds the name.
#[tokio::test]
async fn a_replacement_also_stored_without_the_fields_is_left_to_the_retry() {
    let (url, probe) = fake_api(Fake::default()).await;
    executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let mut theirs = without_fields(probe.stored.lock().unwrap().clone().unwrap());
    theirs["metadata"]["uid"] = json!("pod-uid-2");

    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            stores_without_fields: true,
            replaced_by: Some(theirs),
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let err = executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect_err("a launch error");
    assert!(matches!(&err, ExecError::Launch(_)), "{err:?}");
    assert_eq!(fake.deleted.lock().unwrap().len(), 1);
    assert_deletes_at_once(&fake);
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
    assert_deletes_at_once(&fake);
}

/// Fable S3 (git-bug dfa1b5f): an author's `k8s_overlay` that adds env to
/// the build container of a Pod made for BuildKit's process sandbox is
/// refused before any request: `XDG_CONFIG_HOME` can point buildkitd at a
/// `buildkitd.toml` that turns the sandbox off while the library confirms
/// it. With the sandbox off the same overlay is applied.
#[tokio::test]
async fn an_overlay_may_not_add_env_to_a_build_pod_made_for_the_sandbox() {
    let mut spec = build_spec();
    spec.k8s_overlay = Some(json!({
        "spec": { "containers": [ {
            "name": "step",
            "env": [ { "name": "XDG_CONFIG_HOME", "value": "/workspace/.config" } ],
        } ] }
    }));
    let (url, fake) = fake_api(Fake::default()).await;
    let err = executor(&url)
        .launch(&step(), &spec)
        .await
        .expect_err("refused");
    assert!(
        matches!(&err, ExecError::Refused(why)
            if why.contains("`XDG_CONFIG_HOME`") && why.contains("process sandbox")),
        "{err:?}"
    );
    assert!(fake.posted.lock().unwrap().is_empty());
    assert!(fake.dry_runs.lock().unwrap().is_empty());

    let (url, fake) = fake_api(Fake::default()).await;
    off_executor(&url)
        .launch(&step(), &spec)
        .await
        .expect("launched with the sandbox off");
    let posted = fake.posted.lock().unwrap();
    let env = &step_container(&posted[0])["env"];
    assert!(
        env.as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "XDG_CONFIG_HOME"),
        "{env}"
    );
}

/// Fable S2 (git-bug dfa1b5f): whether a build step's Pod was made for the
/// sandbox is read from the Pod, not from the setting of the server that
/// asks: a Pod made with it on says so to a replica with it off, and one
/// made with it off says not to a replica with it on (adopted across an
/// upgrade, or two replicas mid-rollout). A Pod that is gone cannot say.
#[tokio::test]
async fn whether_a_pod_was_made_for_the_sandbox_is_read_from_the_pod() {
    for (made_on, want) in [(true, true), (false, false)] {
        let (url, _fake) = fake_api(Fake::default()).await;
        let maker = if made_on {
            executor(&url)
        } else {
            off_executor(&url)
        };
        let handle = maker
            .launch(&step(), &build_spec())
            .await
            .expect("launched");
        for asker in [executor(&url), off_executor(&url)] {
            assert_eq!(
                asker.made_for_process_sandbox(&handle).await.unwrap(),
                want,
                "made with the sandbox {}",
                if made_on { "on" } else { "off" }
            );
        }
    }
    let (url, _fake) = fake_api(Fake::default()).await;
    assert!(executor(&url)
        .made_for_process_sandbox(&ExecHandle("gone".into()))
        .await
        .is_err());
}

/// The Pod a launch made with the sandbox off, as stored, and the executor
/// that finds it on a re-drive: a server restarted with the setting on, or
/// a replica of the new version taking over from one of 0.15.
async fn pod_made_with_the_sandbox_off(fake: &Fake, url: &str, started: bool) {
    off_executor(url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched with the sandbox off");
    let mut stored = fake.stored.lock().unwrap();
    let pod = stored.as_mut().unwrap();
    assert!(pod["spec"]["hostUsers"].is_null(), "{pod}");
    if started {
        pod["status"] = json!({
            "phase": "Running",
            "containerStatuses": [ {
                "name": "step", "image": "moby/buildkit:rootless", "imageID": "",
                "ready": true, "restartCount": 0,
                "state": { "running": { "startedAt": "2026-12-09T00:00:00Z" } },
            } ],
        });
    }
    drop(stored);
    fake.posted.lock().unwrap().clear();
}

/// A build step's Pod made without the sandbox that never started, found
/// with the sandbox on: deleted at once, and the launch fails to be
/// retried, so the retry creates a Pod made for the sandbox.
#[tokio::test]
async fn an_unstarted_pod_made_without_the_sandbox_is_replaced() {
    let (url, fake) = fake_api(Fake::default()).await;
    pod_made_with_the_sandbox_off(&fake, &url, false).await;

    let err = executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect_err("replaced");
    assert!(
        matches!(&err, ExecError::Launch(why) if why.contains("without BuildKit's process sandbox")),
        "{err:?}"
    );
    assert!(fake.posted.lock().unwrap().is_empty());
    assert_eq!(fake.deleted.lock().unwrap().len(), 1);
    assert_deletes_at_once(&fake);
    assert!(fake.stored.lock().unwrap().is_none());
}

/// One that has started is left running: it was made under the operator's
/// earlier setting, and killing a running build on an upgrade does more
/// harm. It is adopted as it is.
#[tokio::test]
async fn a_started_pod_made_without_the_sandbox_is_adopted() {
    let (url, fake) = fake_api(Fake::default()).await;
    pod_made_with_the_sandbox_off(&fake, &url, true).await;

    executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("adopted");
    assert!(fake.deleted.lock().unwrap().is_empty());
    assert!(fake.posted.lock().unwrap().is_empty());
}

/// With the sandbox on, a started Pod made without it is not left running
/// when this launch holds a credential for the step: it is deleted, no Secret
/// is written, and the reason speaks of that Pod, not of a setting that is
/// on.
#[tokio::test]
async fn a_started_pod_made_without_the_sandbox_gets_no_credential() {
    for (held, spec) in credential_specs() {
        let (url, fake) = fake_api(Fake::default()).await;
        pod_made_with_the_sandbox_off(&fake, &url, true).await;
        fake.secrets.lock().unwrap().clear();

        let err = executor(&url)
            .launch(&step(), &spec)
            .await
            .expect_err("refused");
        assert!(
            matches!(&err, ExecError::Refused(why)
                if why.contains(held)
                    && why.contains("the Pod found for it was made without")
                    && why.contains("run the step again")
                    && !why.contains("is off")),
            "{held}: {err:?}"
        );
        assert_eq!(fake.deleted.lock().unwrap().len(), 1, "{held}");
        assert_deletes_at_once(&fake);
        assert!(fake.secrets.lock().unwrap().is_empty(), "{held}");
    }
}

/// The Pod the API server stored is asked the same question: one a webhook
/// took every trace of the sandbox from is deleted before a credential is
/// written for it.
#[tokio::test]
async fn a_pod_stored_without_a_trace_of_the_sandbox_gets_no_credential() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            stores_without_sandbox: true,
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let err = executor(&url)
        .launch(&step(), &secret_spec())
        .await
        .expect_err("refused");
    assert!(
        matches!(&err, ExecError::Refused(why) if why.contains("`NPM_TOKEN`")),
        "{err:?}"
    );
    assert_eq!(fake.deleted.lock().unwrap().len(), 1);
    assert!(fake.secrets.lock().unwrap().is_empty());
}

/// A refresh gives a build step's Pod made without the sandbox no further
/// credential: its identity file is emptied. One made for the sandbox gets
/// the new one.
#[tokio::test]
async fn a_refresh_empties_the_identity_of_a_pod_made_without_the_sandbox() {
    let (_, spec) = credential_specs().remove(2);
    for (on, want) in [(true, "v"), (false, "")] {
        let (url, fake) = fake_api(Fake::default()).await;
        executor(&url)
            .with_buildkit_process_sandbox(on)
            .launch(&step(), &build_spec())
            .await
            .expect("launched");
        *fake.identity_secret.lock().unwrap() = Some(json!({
            "metadata": { "name": "x", "namespace": NS, "resourceVersion": "1" },
            "data": { "cache-aws.token": "b2xk" },
        }));
        executor(&url)
            .refresh_identity_tokens(&step(), &spec)
            .await
            .expect("refreshed");
        let secret = fake.identity_secret.lock().unwrap().clone().unwrap();
        let data: k8s_openapi::ByteString =
            serde_json::from_value(secret["data"]["cache-aws.token"].clone()).unwrap();
        assert_eq!(data.0, want.as_bytes(), "sandbox {on}");
    }
}

/// With the sandbox off, the same unstarted Pod is the Pod the launch would
/// make: adopted, not deleted.
#[tokio::test]
async fn with_the_sandbox_off_a_pod_made_without_it_is_adopted() {
    let (url, fake) = fake_api(Fake::default()).await;
    pod_made_with_the_sandbox_off(&fake, &url, false).await;

    off_executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect("adopted");
    assert!(fake.deleted.lock().unwrap().is_empty());
    assert!(fake.posted.lock().unwrap().is_empty());
}

/// kind's node (2026-12-01): runc cannot mount sysfs in the Pod's user
/// namespace, so the sandbox is never created.
const SYSFS: &str = "Failed to create pod sandbox: rpc error: code = Unknown desc = failed to \
    create containerd task: failed to create shim task: OCI runtime create failed: runc create \
    failed: unable to start container process: error during container init: error mounting \
    \"sysfs\" to rootfs at \"/sys\": operation not permitted";

/// The Event the kubelet of `node-1` wrote a moment ago, that it could not
/// create the sandbox of the Pod of uid `pod-uid-1`. A verdict reads only
/// an Event the kubelet saw in the last five minutes.
fn sysfs_event() -> Value {
    let now = k8s_openapi::jiff::Timestamp::now().as_second();
    let now = k8s_openapi::jiff::Timestamp::from_second(now).unwrap();
    json!({
        "metadata": { "name": "scarab-image.1", "namespace": NS },
        "involvedObject": { "kind": "Pod", "name": "x", "uid": "pod-uid-1" },
        "reason": "FailedCreatePodSandBox",
        "message": SYSFS,
        "type": "Warning",
        "source": { "component": "kubelet", "host": "node-1" },
        "count": 1,
        "lastTimestamp": now.to_string(),
    })
}

/// A launched Pod, then bound to a node and still in `ContainerCreating`:
/// the state the kubelet leaves a Pod whose sandbox it cannot create.
/// `made` keeps the annotation Scarab sets on a Pod made for the sandbox;
/// without it the Pod has only `hostUsers: false`, as an operator's
/// baseline can give any step.
async fn creating_pod(fake: &Fake, url: &str, made: bool) -> ExecHandle {
    let handle = executor(url)
        .launch(&step(), &build_spec())
        .await
        .expect("launched");
    let mut stored = fake.stored.lock().unwrap();
    let pod = stored.as_mut().unwrap();
    if !made {
        pod["metadata"]["annotations"]
            .as_object_mut()
            .unwrap()
            .remove("scarab.io/buildkit-subid");
    }
    assert_eq!(pod["spec"]["hostUsers"], json!(false));
    pod["spec"]["nodeName"] = json!("node-1");
    pod["status"] = json!({
        "phase": "Pending",
        "conditions": [ { "type": "PodScheduled", "status": "True" } ],
        "containerStatuses": [ {
            "name": "step", "image": "moby/buildkit:rootless", "imageID": "",
            "ready": false, "restartCount": 0,
            "state": { "waiting": { "reason": "ContainerCreating" } },
        } ],
    });
    handle
}

/// `poll` of a Pod made for the sandbox that the node cannot start reads
/// the Pod's sandbox Events, by name, uid and reason, and fails the step
/// with the kubelet's words and the chart value, not retried.
#[tokio::test]
async fn poll_fails_a_pod_the_node_cannot_start_in_a_user_namespace() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            events: Some(Ok(vec![sysfs_event()])),
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let handle = creating_pod(&fake, &url, true).await;
    let state = executor(&url).poll(&handle).await.expect("polled");
    let ExecState::Failed {
        class: FailureClass::Config,
        cause: Some(cause),
        ..
    } = &state
    else {
        panic!("a Config failure: {state:?}");
    };
    assert!(cause.contains("mounting \"sysfs\""), "{cause}");
    assert!(
        cause.contains("scarab.build.processSandbox: \"off\""),
        "{cause}"
    );
    let lists = fake.event_lists.lock().unwrap();
    assert_eq!(lists.len(), 1);
    let query = urlencoding_decode(&lists[0]);
    for want in [
        format!("involvedObject.name={}", handle.0),
        "involvedObject.uid=pod-uid-1".to_string(),
        "reason=FailedCreatePodSandBox".to_string(),
    ] {
        assert!(query.contains(&want), "{query}");
    }
}

/// Without the events grant (a 403), the Pod keeps its own state: the
/// Event read only ever adds a verdict.
#[tokio::test]
async fn poll_without_the_events_grant_keeps_the_pods_own_state() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            events: Some(Err(StatusCode::FORBIDDEN)),
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let handle = creating_pod(&fake, &url, true).await;
    let state = executor(&url).poll(&handle).await.expect("polled");
    assert_eq!(state, ExecState::Pending);
    assert_eq!(fake.event_lists.lock().unwrap().len(), 1);
}

/// A Pod with `hostUsers: false` that Scarab did not make for the sandbox
/// (no reserved annotation) costs no Event read and gets no verdict from
/// one.
#[tokio::test]
async fn poll_of_a_pod_not_made_for_the_sandbox_reads_no_events() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            events: Some(Ok(vec![sysfs_event()])),
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let handle = creating_pod(&fake, &url, false).await;
    let state = executor(&url).poll(&handle).await.expect("polled");
    assert_eq!(state, ExecState::Pending);
    assert!(fake.event_lists.lock().unwrap().is_empty());
}

/// The message Kubernetes 1.30 to 1.32 answers with when `ProcMountType`
/// is on and `UserNamespacesSupport` off: it drops `hostUsers: false`, and
/// `procMount: Unmasked` needs it.
const PROC_MOUNT_REFUSAL: &str = "Pod \"x\" is invalid: \
    spec.containers[0].securityContext.procMount: Invalid value: \"Unmasked\": \
    `hostUsers` must be false to use `Unmasked`";

/// git-bug dfa1b5f: the API server refuses the build step's Pod for its
/// user namespace fields. The step fails with what the cluster needs and the
/// setting that builds without the sandbox, as a refusal (a `Config`
/// failure, never retried), and no Pod is stored. Before this, the refusal
/// was a launch error the scheduler retried until the Run dead-lettered.
#[tokio::test]
async fn a_pod_the_api_server_refuses_for_the_sandbox_fails_the_step() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            refuses: Some((StatusCode::UNPROCESSABLE_ENTITY, PROC_MOUNT_REFUSAL)),
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let err = executor(&url)
        .launch(&step(), &build_spec())
        .await
        .expect_err("refused");
    let ExecError::Refused(why) = &err else {
        panic!("a refusal: {err:?}");
    };
    assert!(why.contains("`hostUsers` must be false"), "{why}");
    assert!(
        why.contains("This cluster cannot run BuildKit's process sandbox"),
        "{why}"
    );
    assert!(
        why.contains("scarab.build.processSandbox: \"off\""),
        "{why}"
    );
    assert!(why.contains("No Pod was created"), "{why}");
    assert_eq!(fake.posted.lock().unwrap().len(), 1);
    assert!(fake.stored.lock().unwrap().is_none());
}

/// The server's startup check sends one dry-run create of a build step's
/// Pod, as a launch makes it with the sandbox; the API server keeping the
/// fields is `Kept`, and nothing is stored. Each Secret volume is named after
/// the Pod, or the chart's admission policy refuses the Pod and the check
/// never answers.
#[tokio::test]
async fn the_startup_check_dry_runs_a_build_pod() {
    let (url, fake) = fake_api(Fake::default()).await;
    let check = executor(&url)
        .with_workspace_cas(Arc::new(scarab_workspace_client::WorkspaceClient::new(
            "http://workspace:9000",
            "t",
        )))
        .with_workspace_service(scarab_executor_k8s::WorkspaceFetch {
            url: "http://workspace:9000".into(),
            token_secret: b"key".to_vec(),
            fetcher_image: "wsfetch:test".into(),
            helper_resources: Default::default(),
            cache_home: None,
        })
        .check_process_sandbox(std::time::Duration::from_secs(10))
        .await;
    assert_eq!(check, ProcessSandboxCheck::Kept);
    assert_eq!(check.warning(), None);
    let dry_runs = fake.dry_runs.lock().unwrap();
    assert_eq!(dry_runs.len(), 1);
    let pod = &dry_runs[0];
    assert_eq!(pod["spec"]["hostUsers"], json!(false), "{pod:#}");
    assert_eq!(
        step_container(pod)["securityContext"]["procMount"],
        json!("Unmasked")
    );
    assert_eq!(sandbox_env(pod).as_deref(), Some("true"));
    let name = pod["metadata"]["name"].as_str().expect("a named Pod");
    assert!(pod["metadata"].get("generateName").is_none(), "{pod:#}");
    let secrets: Vec<&str> = pod["spec"]["volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["secret"]["secretName"].as_str())
        .collect();
    assert!(!secrets.is_empty(), "a build step mounts one: {pod:#}");
    for secret in secrets {
        assert!(secret.starts_with(&format!("{name}-")), "{secret}");
    }
    assert!(fake.posted.lock().unwrap().is_empty());
    assert!(fake.stored.lock().unwrap().is_none());
}

/// The check says the cluster cannot run the sandbox when the API server
/// would drop its fields or refuses them, with the setting that builds
/// without it; it cannot tell on any other refusal or failure.
#[tokio::test]
async fn the_startup_check_names_a_cluster_that_cannot_run_the_sandbox() {
    for (cluster, unsupported) in [
        (
            Cluster {
                dry_run_drops_fields: true,
                ..Cluster::default()
            },
            true,
        ),
        (
            Cluster {
                refuses: Some((StatusCode::UNPROCESSABLE_ENTITY, PROC_MOUNT_REFUSAL)),
                ..Cluster::default()
            },
            true,
        ),
        (
            Cluster {
                refuses: Some((
                    StatusCode::FORBIDDEN,
                    "pods is forbidden: User cannot create",
                )),
                ..Cluster::default()
            },
            false,
        ),
        (
            Cluster {
                dry_run_fails: true,
                ..Cluster::default()
            },
            false,
        ),
    ] {
        let (url, fake) = fake_api(Fake {
            cluster,
            ..Fake::default()
        })
        .await;
        let check = executor(&url)
            .check_process_sandbox(std::time::Duration::from_secs(10))
            .await;
        if unsupported {
            let Some(warning) = check.warning() else {
                panic!("unsupported: {check:?}");
            };
            assert!(
                warning.contains("scarab.build.processSandbox: \"off\""),
                "{warning}"
            );
            assert!(
                warning.contains("cannot run BuildKit's process sandbox"),
                "{warning}"
            );
            // Every org's admins see it: the API server's own text is for
            // the log only.
            let ProcessSandboxCheck::Unsupported(why) = &check else {
                panic!("unsupported: {check:?}");
            };
            assert!(!warning.contains(why.as_str()), "{warning}");
            assert!(!warning.contains("spec.containers"), "{warning}");
        } else {
            assert!(
                matches!(check, ProcessSandboxCheck::Unknown(_)),
                "{check:?}"
            );
            assert_eq!(check.warning(), None);
        }
        assert!(fake.posted.lock().unwrap().is_empty());
    }
}

/// An API server that does not answer: the check gives up after its
/// timeout and cannot tell. Time is paused only once the dry run has reached
/// the fake, so the timeout cannot fire before the request is sent; then it
/// is advanced past the timeout, with no sleep.
#[tokio::test]
async fn the_startup_check_gives_up_after_its_timeout() {
    let (url, fake) = fake_api(Fake {
        cluster: Cluster {
            dry_run_hangs: true,
            ..Cluster::default()
        },
        ..Fake::default()
    })
    .await;
    let exec = executor(&url);
    let check = tokio::spawn(async move {
        exec.check_process_sandbox(std::time::Duration::from_secs(10))
            .await
    });
    fake.dry_run_arrived.notified().await;
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(11)).await;
    let check = check.await.expect("the check's task");
    let ProcessSandboxCheck::Unknown(why) = &check else {
        panic!("unknown: {check:?}");
    };
    assert!(why.contains("did not answer"), "{why}");
    assert_eq!(fake.dry_runs.lock().unwrap().len(), 1);
}

/// The check only warns: with the sandbox off it asks nothing, and a check
/// that found the cluster cannot run the sandbox, or could not tell, leaves
/// the next build step's Pod as it was, made for the sandbox.
#[tokio::test]
async fn the_startup_check_changes_nothing() {
    let (url, fake) = fake_api(Fake::default()).await;
    assert_eq!(
        off_executor(&url)
            .check_process_sandbox(std::time::Duration::from_secs(10))
            .await,
        ProcessSandboxCheck::Off
    );
    assert!(fake.dry_runs.lock().unwrap().is_empty());

    for cluster in [
        Cluster {
            dry_run_drops_fields: true,
            ..Cluster::default()
        },
        Cluster {
            refuses: Some((
                StatusCode::FORBIDDEN,
                "pods is forbidden: User cannot create",
            )),
            ..Cluster::default()
        },
    ] {
        let (url, fake) = fake_api(Fake {
            cluster,
            ..Fake::default()
        })
        .await;
        let exec = executor(&url);
        let check = exec
            .check_process_sandbox(std::time::Duration::from_secs(10))
            .await;
        assert_ne!(check, ProcessSandboxCheck::Kept);
        // Whatever the launch answers, the Pod it asks about is the
        // sandbox's.
        let _ = exec.launch(&step(), &build_spec()).await;
        let dry_runs = fake.dry_runs.lock().unwrap();
        let posted = fake.posted.lock().unwrap();
        let launched = posted.last().or(dry_runs.last()).expect("a create");
        assert_eq!(launched["spec"]["hostUsers"], json!(false), "{launched:#}");
        assert_eq!(sandbox_env(launched).as_deref(), Some("true"));
    }
}

/// A query string with its percent escapes decoded.
fn urlencoding_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b'+', _) => {
                out.push(b' ');
                i += 1;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}
