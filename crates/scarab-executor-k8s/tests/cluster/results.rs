//! Named results and artifacts on a real cluster.

use crate::support::{
    busybox_spec, enter_tier, kube_client, poll_to_terminal, step_run_of, tier_var, unique_run,
    workspace_fixture, MAX_TRANSIENT_POLL_ERRS,
};
use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::{pod_name, K8sExecutor};

/// LIVE results egress (ADR-0042/0041): a step writes a named result to
/// /scarab/results; the trusted sidecar (the real scarab-results-sidecar
/// image) drains it on step exit and POSTs it — token-authenticated — to the
/// ingest URL (a stub listener on the host standing in for the control
/// plane). Needs SCARAB_TEST_SIDECAR_IMAGE (in-cluster image) and
/// SCARAB_TEST_HOST_IP (host address reachable from Pods; `just test e2e`
/// probes it from a Pod). `#[ignore]`d + SCARAB_TEST_KUBE gated.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn results_sidecar_captures_a_named_result_end_to_end() {
    let ns = enter_tier();
    let sidecar_image = tier_var("SCARAB_TEST_SIDECAR_IMAGE");
    let host_ip = tier_var("SCARAB_TEST_HOST_IP");
    let run_id = unique_run("run-results");

    // A stub ingest endpoint: records the one POST the sidecar makes.
    use axum::routing::post;
    let received: std::sync::Arc<tokio::sync::Mutex<Option<(String, String, serde_json::Value)>>> =
        Default::default();
    let rec = received.clone();
    let app = axum::Router::new().route(
        "/v1/runs/{run}/steps/{step}/results",
        post(
            move |headers: axum::http::HeaderMap,
                  axum::extract::Path((run, step)): axum::extract::Path<(String, String)>,
                  axum::Json(body): axum::Json<serde_json::Value>| {
                let rec = rec.clone();
                async move {
                    let token = headers
                        .get("x-scarab-results-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    *rec.lock().await = Some((format!("{run}/{step}"), token, body));
                    axum::http::StatusCode::ACCEPTED
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let secret = b"live-results-secret".to_vec();
    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client).with_results_egress(
        scarab_executor_k8s::ResultsEgress {
            base_url: format!("http://{host_ip}:{port}"),
            token_secret: secret.clone(),
            sidecar_image,
        },
    );

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("emit".into()),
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
    };
    let spec = StepSpec {
        image: "busybox:latest".into(),
        command: vec![
            "sh".into(),
            "-c".into(),
            "echo '{\"answer\":42}' > /scarab/results/compute.json && echo emitted".into(),
        ],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true, // busybox
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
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
    };
    let h = exec.launch(&step, &spec).await.expect("launch");
    let terminal = poll_to_terminal(&exec, &h, 120).await;
    assert_eq!(terminal, Some(ExecState::Succeeded), "step succeeds");

    // The kubelet SIGTERMs the sidecar after the step exits; the drain POST
    // arrives within its termination window.
    let mut got = None;
    for _ in 0..60 {
        if let Some(r) = received.lock().await.clone() {
            got = Some(r);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let (fence, token, body) = got.expect("the sidecar posted the results");
    assert_eq!(fence, format!("{run_id}/emit"));
    // The fence token is the real HMAC the executor minted.
    let expected = scarab_forge_github::sign_hex(&secret, format!("{run_id}:emit:a1").as_bytes());
    assert_eq!(token, expected, "fence-scoped token authenticated");
    assert_eq!(
        body["compute"]["answer"], 42,
        "named result captured: {body}"
    );

    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE results withholding on the NON-workspace `poll` branch (ADR-0042,
/// git-bug 2852828): with no workspace service wired, `poll` returns
/// `results_settled_state` directly, and `Succeeded` must not be reported
/// before the results sidecar's drain has committed — the engine completes a
/// step's DeploymentRequests from the STORED results at `Succeeded`. The stub
/// ingest endpoint holds its answer (as a slow `Db::set_step_results` commit
/// would), and the test asserts that the first `Succeeded` `poll` reports
/// comes only after the stub committed, and that the step's own exit was
/// observed while the verdict was still withheld.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_plain_step_is_not_succeeded_until_its_results_drain_committed() {
    use k8s_openapi::api::core::v1::Pod;
    use std::sync::atomic::{AtomicBool, Ordering};

    let ns = enter_tier();
    let sidecar_image = tier_var("SCARAB_TEST_SIDECAR_IMAGE");
    let host_ip = tier_var("SCARAB_TEST_HOST_IP");
    let run_id = unique_run("run-results-hold");

    // The stub commits only after a hold well inside the sidecar's per-try
    // `curl -m 10` and the Pod's default 30 s termination grace.
    const HOLD: std::time::Duration = std::time::Duration::from_secs(5);
    let committed = std::sync::Arc::new(AtomicBool::new(false));
    let flag = committed.clone();
    use axum::routing::post;
    let app = axum::Router::new().route(
        "/v1/runs/{run}/steps/{step}/results",
        post(move || {
            let flag = flag.clone();
            async move {
                tokio::time::sleep(HOLD).await;
                flag.store(true, Ordering::SeqCst);
                axum::http::StatusCode::ACCEPTED
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let client = kube_client().await;
    // No `with_workspace_cas`: `poll` takes the non-workspace branch.
    let exec = K8sExecutor::with_client(ns.clone(), client.clone()).with_results_egress(
        scarab_executor_k8s::ResultsEgress {
            base_url: format!("http://{host_ip}:{port}"),
            token_secret: b"live-results-hold-secret".to_vec(),
            sidecar_image,
        },
    );
    let pods: kube::Api<Pod> = kube::Api::namespaced(client, &ns);

    let step = step_run_of(&run_id, "emit");
    let spec = busybox_spec(
        "echo '{\"answer\":42}' > /scarab/results/compute.json && echo emitted",
        true, // busybox runs as root
    );
    let h = exec.launch(&step, &spec).await.expect("launch");

    let mut consecutive = 0;
    let mut withheld_after_exit = false;
    let mut terminal = None;
    for _ in 0..180 {
        match exec.poll(&h).await {
            Ok(ExecState::Succeeded) => {
                terminal = Some(ExecState::Succeeded);
                break;
            }
            Ok(s @ (ExecState::Failed { .. } | ExecState::Lost)) => {
                terminal = Some(s);
                break;
            }
            Ok(_) => {
                consecutive = 0;
                // The verdict is withheld; has the step itself already exited?
                let pod = pods.get_opt(&pod_name(&step)).await.expect("get pod");
                let step_exited = pod
                    .and_then(|p| p.status)
                    .and_then(|s| s.container_statuses)
                    .into_iter()
                    .flatten()
                    .any(|c| c.name == "step" && c.state.and_then(|st| st.terminated).is_some());
                if step_exited {
                    withheld_after_exit = true;
                }
            }
            Err(e) => {
                consecutive += 1;
                assert!(
                    consecutive <= MAX_TRANSIENT_POLL_ERRS,
                    "poll failed {consecutive}x consecutively — not a transient fault: {e}"
                );
                eprintln!("poll: riding out transient error #{consecutive}: {e}");
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert_eq!(terminal, Some(ExecState::Succeeded), "step succeeds");
    assert!(
        committed.load(Ordering::SeqCst),
        "`Succeeded` was reported before the results drain committed"
    );
    assert!(
        withheld_after_exit,
        "the step's exit was never observed while the verdict was withheld — the \
         hold did not exercise the drain window"
    );

    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE artifacts (ADR-0052): a step writes files to /scarab/artifacts; the
/// harvest uploads the glob-selected ones as object blobs and records the
/// metadata on the Pod, surfaced via `Executor::artifacts`.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn artifacts_are_harvested_post_step() {
    use scarab_storage::ObjectStore;
    let ns = enter_tier();
    let run_id = unique_run("run-artifacts");

    let client = kube_client().await;
    let tmp = tempfile::tempdir().expect("store dir");
    let storage = std::sync::Arc::new(
        scarab_storage_s3::S3Storage::local(tmp.path().to_str().unwrap()).expect("local store"),
    );
    // The harvest execs into the egress container, which exists only on the
    // workspace flow — and since ADR-0061 s3-drain a workspace Step is refused
    // at launch without a workspace service (every Pod drains to the Depot).
    // So the flow is wired exactly as production wires it; the ARTIFACT store
    // stays a separate local store, as ADR-0052 makes it (an independent
    // lifecycle, not the CAS).
    let ws = workspace_fixture();
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone())
        .with_artifact_store(storage.clone());

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("emit".into()),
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
    };
    let spec = StepSpec {
        image: "busybox:latest".into(),
        command: vec![
            "sh".into(),
            "-c".into(),
            "mkdir -p /scarab/artifacts/dist && \
             echo report > /scarab/artifacts/dist/report.txt && \
             echo scratch > /scarab/artifacts/notes.tmp"
                .into(),
        ],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true, // busybox
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec!["dist/*".into()], // the .tmp is NOT published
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
    };
    let h = exec.launch(&step, &spec).await.expect("launch");
    let terminal = poll_to_terminal(&exec, &h, 120).await;
    assert_eq!(terminal, Some(ExecState::Succeeded), "step succeeds");

    // The glob-selected artifact was harvested; the .tmp was not.
    let artifacts = exec.artifacts(&h).await.expect("artifacts");
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].name, "dist/report.txt");
    assert_eq!(artifacts[0].content_type, "text/plain");
    // The blob is real and downloadable from the store.
    let bytes = storage.get(&artifacts[0].object_key).await.expect("blob");
    assert_eq!(bytes, b"report\n");

    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE artifacts from a FAILING step (a28a173, ADR-0052 + ADR-0056). The
/// harvest used to be gated on `exit == 0`, so a red step's evidence — the JUnit
/// XML, the crash log, the screenshot — was uploaded nowhere and indexed nowhere,
/// which also made the scheduler's `ExecState::Failed` harvest branch dead code
/// on k8s. Kind-tier because the gate is k8s-observable-only: it lives in the
/// egress-sidecar settle, which `FakeExecutor` cannot model.
///
/// The step writes its artifact and then exits 1. The terminal verdict must be
/// the step's OWN failure (never masked as Timeout by the withhold, never
/// re-classified by the harvest), and the artifact must be harvested anyway.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn artifacts_are_harvested_from_a_failed_step() {
    use scarab_storage::ObjectStore;
    let ns = enter_tier();
    let run_id = unique_run("run-artifacts-failed");

    let client = kube_client().await;
    let tmp = tempfile::tempdir().expect("store dir");
    let storage = std::sync::Arc::new(
        scarab_storage_s3::S3Storage::local(tmp.path().to_str().unwrap()).expect("local store"),
    );
    // The harvest execs into the egress container, which exists only on the
    // workspace flow — and since ADR-0061 s3-drain a workspace Step is refused
    // at launch without a workspace service (every Pod drains to the Depot).
    // So the flow is wired exactly as production wires it; the ARTIFACT store
    // stays a separate local store, as ADR-0052 makes it (an independent
    // lifecycle, not the CAS).
    let ws = workspace_fixture();
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone())
        .with_artifact_store(storage.clone());

    let step = step_run_of(&run_id, "emit-and-fail");
    let spec = StepSpec {
        image: "busybox:latest".into(),
        command: vec![
            "sh".into(),
            "-c".into(),
            // The evidence is written, THEN the step goes red.
            "mkdir -p /scarab/artifacts/dist && \
             echo 'FAILED 3 tests' > /scarab/artifacts/dist/report.txt && \
             exit 1"
                .into(),
        ],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true, // busybox
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec!["dist/*".into()],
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
    };
    let h = exec.launch(&step, &spec).await.expect("launch");
    let terminal = poll_to_terminal(&exec, &h, 120).await;
    assert_eq!(
        terminal,
        Some(ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        }),
        "the harvest must not re-classify or mask the step's own failure"
    );

    // The point of the ticket: the failed step's evidence survived.
    let artifacts = exec.artifacts(&h).await.expect("artifacts");
    assert_eq!(artifacts.len(), 1, "{artifacts:?}");
    assert_eq!(artifacts[0].name, "dist/report.txt");
    let bytes = storage.get(&artifacts[0].object_key).await.expect("blob");
    assert_eq!(bytes, b"FAILED 3 tests\n");

    exec.cancel(&h).await.expect("cleanup");
}
