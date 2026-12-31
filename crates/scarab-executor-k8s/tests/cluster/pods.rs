//! A step Pod's life on a real cluster: launch and re-attach, deadline, log
//! tail, cancel, security settings, admission, and teardown.

use crate::support::{
    busybox_spec, drain_to_end, enter_tier, kube_client, poll_to_terminal, poll_until_running,
    step, step_run_of, tier_var, unique_run,
};
use scarab_engine::ports::{ExecHandle, ExecState, LogFrom};
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::{pod_name, K8sExecutor};

#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn busybox_runs_to_completion_and_relaunch_reattaches() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client);
    let step = step("run-echo");
    let spec = StepSpec {
        image: "busybox:latest".into(),
        command: vec!["sh".into(), "-c".into(), "echo hello scarab".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        // busybox runs as root; without the self-service grant the hardened
        // ADR-0039 baseline rejects the container (CreateContainerConfigError).
        run_as_root: true,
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

    // launch, then launch again — the second call must re-attach, not relaunch.
    let h1 = exec.launch(&step, &spec).await.expect("launch");
    let h2 = exec
        .launch(&step, &spec)
        .await
        .expect("relaunch re-attaches");
    assert_eq!(h1, h2);
    assert_eq!(h1, ExecHandle(pod_name(&step)));

    // Poll to a terminal state.
    let terminal = poll_to_terminal(&exec, &h1, 60).await;
    assert_eq!(terminal, Some(ExecState::Succeeded), "busybox echo exits 0");

    exec.cancel(&h1).await.expect("cancel cleans up the pod");
}

/// Live step-timeout acceptance (ADR-0047): a sleeping step whose `timeout:`
/// is 5s is admitted with `activeDeadlineSeconds` = 5s + the provisioning
/// deadline; once the deadline is lowered the kubelet kills it and it surfaces
/// as a classified `Timeout` failure. `#[ignore]`d + gated on SCARAB_TEST_KUBE.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn sleeping_step_is_killed_at_its_deadline() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client.clone());
    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(unique_run("run-timeout")),
        step: StepId("sleeper".into()),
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
        command: vec!["sh".into(), "-c".into(), "sleep 300".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        // busybox runs as root; without the self-service grant the hardened
        // baseline rejects the container (CreateContainerConfigError) and the
        // step never starts — this test needs the sleep to actually run.
        run_as_root: true,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(5),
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

    // The admitted deadline is the timeout plus the engine's provisioning
    // deadline (git-bug cfb5edb): the engine enforces the timeout from
    // execution start, and the kubelet's deadline is the backstop.
    use kube::api::{Api, Patch, PatchParams};
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client.clone(), &ns);
    let admitted = pods.get(&h.0).await.expect("admitted pod");
    assert_eq!(
        admitted
            .spec
            .as_ref()
            .and_then(|s| s.active_deadline_seconds),
        Some(i64::from(5 + scarab_engine::PROVISIONING_DEADLINE_SECS)),
        "activeDeadlineSeconds = timeout + provisioning deadline"
    );

    // Waiting 30 minutes for that backstop is not a test, so once the step
    // runs, lower the deadline (the API allows lowering it) and let the
    // kubelet kill the Pod. A step that started classifies Timeout.
    let mut running = false;
    for _ in 0..60 {
        if matches!(exec.poll(&h).await, Ok(ExecState::Running)) {
            running = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(running, "the sleep step never reached Running");
    pods.patch(
        &h.0,
        &PatchParams::default(),
        &Patch::Merge(serde_json::json!({ "spec": { "activeDeadlineSeconds": 1 } })),
    )
    .await
    .expect("lower activeDeadlineSeconds");

    let terminal = poll_to_terminal(&exec, &h, 90).await;
    match terminal {
        Some(ExecState::Failed { class, .. }) => assert_eq!(
            class,
            scarab_engine::ports::FailureClass::Timeout,
            "DeadlineExceeded must classify as Timeout"
        ),
        other => panic!("expected a Timeout failure, got {other:?}"),
    }

    exec.cancel(&h).await.expect("cancel cleans up the pod");
}

/// Live log tail (ADR-0013): `log_stream` follows a Pod's stdout and yields the
/// step's output. `#[ignore]`d + gated on SCARAB_TEST_KUBE — needs the dev kind
/// cluster. The chunking/drain loop itself is unit-tested cluster-free in
/// `scarab-server`'s `log_tail` tests; this proves the real k8s log endpoint
/// wiring end-to-end.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn log_stream_tails_pod_stdout() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client);
    let step = step("run-logs");
    let spec = StepSpec {
        image: "busybox:latest".into(),
        command: vec!["sh".into(), "-c".into(), "echo hello scarab logs".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        // busybox runs as root; the hardened baseline would reject it.
        run_as_root: true,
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

    // Follow the log until the stream closes (the Pod finished), retrying the
    // open while the container is still starting (Pending → no log yet).
    let mut logs = Vec::new();
    for _ in 0..60 {
        if let Ok(Some(chunks)) = exec.log_stream(&step, LogFrom::Start).await {
            logs = drain_to_end(chunks).await;
            if !logs.is_empty() {
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }

    assert!(
        String::from_utf8_lossy(&logs).contains("hello scarab logs"),
        "tailed logs should contain the step's stdout, got: {:?}",
        String::from_utf8_lossy(&logs)
    );

    exec.cancel(&h).await.expect("cancel cleans up the pod");
}

/// LIVE cancel teardown (ADR-0054): a RUNNING step's Pod is actually deleted
/// from the cluster by `cancel` (SIGTERM + grace), not just marked cancelled.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn cancel_tears_down_a_running_pod() {
    let ns = enter_tier();
    let run_id = unique_run("run-cancel");

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client.clone());
    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("sleeper".into()),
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
        command: vec!["sh".into(), "-c".into(), "sleep 300".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true, // busybox
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(600),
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
    // Wait until it is actually Running (the interesting teardown case).
    assert_eq!(
        poll_until_running(&exec, &h, 90).await,
        ExecState::Running,
        "step reached Running"
    );

    exec.cancel(&h).await.expect("cancel");

    // The Pod OBJECT disappears from the cluster (grace period honored —
    // allow up to 60s for SIGTERM + kubelet cleanup).
    use kube::api::Api;
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client, &ns);
    let mut gone = false;
    for _ in 0..60 {
        if pods.get_opt(&h.0).await.expect("get pod").is_none() {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(gone, "the Pod was torn down, not left running");
}

/// LIVE run_as_root reflection (ADR-0039): the `run_as_root` grant on the
/// StepSpec is actually present on the Pod the API server ADMITTED — read
/// back from the cluster, not from the locally built spec (the local shape is
/// unit-tested in the library). Both directions: the grant pins uid 0 and
/// drops `runAsNonRoot`; the default keeps the hardened non-root baseline.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn run_as_root_is_reflected_on_the_admitted_pod() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client.clone());
    use kube::api::Api;
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client, &ns);

    // The `step` container's securityContext, read back from the API server.
    let admitted_sc = |pod: &k8s_openapi::api::core::v1::Pod| {
        pod.spec
            .as_ref()
            .expect("pod spec")
            .containers
            .iter()
            .find(|c| c.name == "step")
            .expect("the step container")
            .security_context
            .clone()
            .expect("a securityContext is always set (ADR-0039)")
    };

    // --- Granted: run_as_root pins uid 0, runAsNonRoot off. ---
    let root_step = step_run_of(&unique_run("run-rootgrant"), "as-root");
    let hr = exec
        .launch(&root_step, &busybox_spec("sleep 300", true))
        .await
        .expect("launch root-granted step");
    let sc = admitted_sc(&pods.get(&hr.0).await.expect("admitted pod"));
    assert_eq!(sc.run_as_non_root, Some(false), "grant lifts the baseline");
    assert_eq!(sc.run_as_user, Some(0), "grant pins uid 0 explicitly");
    // The grant is root-only — never an escalation (ADR-0039).
    assert_eq!(sc.privileged, Some(false));
    assert_eq!(sc.allow_privilege_escalation, Some(false));

    // --- Default: the hardened restricted baseline stands. ---
    let base_step = step_run_of(&unique_run("run-rootbase"), "baseline");
    let hb = exec
        .launch(&base_step, &busybox_spec("sleep 300", false))
        .await
        .expect("launch baseline step");
    let sc = admitted_sc(&pods.get(&hb.0).await.expect("admitted pod"));
    assert_eq!(sc.run_as_non_root, Some(true), "baseline is non-root");
    assert_eq!(sc.run_as_user, None, "no uid pinned without the grant");

    for h in [hr, hb] {
        exec.cancel(&h).await.expect("cleanup");
    }
}

/// LIVE step secrets (ADR-0014, git-bug bcf2c11): a secret is a file at
/// `/scarab/secrets/<name>`, an `env: true` secret is also an env var, a
/// file-only one is not, and the Pod the API server admitted holds neither
/// value. The step itself checks what it sees and exits non-zero otherwise.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn step_secrets_are_files_and_never_in_the_admitted_pod() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client.clone());
    use kube::api::Api;
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client, &ns);

    let step = step_run_of(&unique_run("run-secrets"), "secrets");
    // The script compares SHA-256 digests, not the values: a value written
    // into the command would itself be in the admitted Pod and trip the check
    // below. The digests are of `sekret-db-live` and `sekret-api-live`.
    let mut spec = busybox_spec(
        "set -eu; \
         db=bd7e5200c0c337b7659f64fd4e202a1fbf6c1e37452ccca6ca637b3f5fb389ab; \
         api=0f1c6e301f923106ddafed6b0a46c002909f49d6fb17f7ae827ee5d3e88522ef; \
         test \"$(sha256sum < /scarab/secrets/DB_PASSWORD | cut -d' ' -f1)\" = \"$db\"; \
         test \"$(sha256sum < \"$SCARAB_SECRETS/API_TOKEN\" | cut -d' ' -f1)\" = \"$api\"; \
         test \"$(printf %s \"$API_TOKEN\" | sha256sum | cut -d' ' -f1)\" = \"$api\"; \
         test -z \"${DB_PASSWORD:-}\"",
        true,
    );
    spec.secrets = vec![
        "DB_PASSWORD".into(),
        scarab_pipeline::SecretRef::file_and_env("API_TOKEN"),
    ];
    spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![
        ("DB_PASSWORD".into(), "sekret-db-live".into()),
        ("API_TOKEN".into(), "sekret-api-live".into()),
    ]);
    let h = exec.launch(&step, &spec).await.expect("launch");
    let admitted = serde_json::to_string(&pods.get(&h.0).await.expect("admitted pod")).unwrap();
    for value in ["sekret-db-live", "sekret-api-live"] {
        assert!(
            !admitted.contains(value),
            "{value} is in the admitted Pod: {admitted}"
        );
    }
    let terminal = poll_to_terminal(&exec, &h, 90).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "the step read both files and only API_TOKEN from env"
    );
    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE unpullable image (ADR-0047): a step whose image does not exist keeps
/// its Pod `Pending` forever at the kubelet level (`ErrImagePull` →
/// `ImagePullBackOff`), so the executor must surface a TERMINAL verdict fast —
/// `Failed { class: Infra { never_started: true } }` (bounded auto-retry
/// budget; the process never started) — rather than hang the attempt.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn image_pull_failure_fails_the_attempt_fast() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client);
    let step = step_run_of(&unique_run("run-nopull"), "nopull");
    let spec = StepSpec {
        // A well-formed reference that exists in no registry.
        image: "ghcr.io/thulasi-ram/scarab-no-such-image:never".into(),
        ..busybox_spec("true", false)
    };

    let started = std::time::Instant::now();
    let h = exec.launch(&step, &spec).await.expect("launch doomed step");
    let terminal = poll_to_terminal(&exec, &h, 120).await;
    match terminal {
        Some(ExecState::Failed {
            exit_code, class, ..
        }) => {
            assert_eq!(exit_code, None, "the step process never ran");
            assert_eq!(
                class,
                scarab_engine::ports::FailureClass::Infra {
                    never_started: true
                },
                "an unpullable image is pre-start infra (bounded retry), not a hang"
            );
        }
        other => panic!("expected a terminal Failed for the unpullable image, got {other:?}"),
    }
    // Fast = surfaced from the waiting reason, well inside the poll window —
    // never the step-timeout path (the spec allows 600s).
    assert!(
        started.elapsed() < std::time::Duration::from_secs(115),
        "image-pull failure must fail fast, took {:?}",
        started.elapsed()
    );

    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE orphan-Pod teardown regression (ADR-0056 amendment, git-bug fd6e6d4):
/// rerunning a step while its descendant is in-flight must tear the
/// descendant's Pod down for real — the engine-side supersede path
/// (`rerun_step` enqueues a scoped `SUPERSEDE_TEARDOWN`;
/// `reconcile_supersessions` cancels the named handle) is unit-tested over
/// `FakeExecutor` in `scarab-db-postgres/tests/db/scheduler/rerun_supersede_inmemory.rs`,
/// but the bug was a REAL Pod left running, so this drives the same engine
/// path against the live cluster: the descendant's sleeper Pod must be GONE
/// from the namespace afterwards, not orphaned burning resources.
///
/// Cancel-path teardown has its own live case above
/// (`cancel_tears_down_a_running_pod`).
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn rerun_supersede_tears_down_the_in_flight_descendant_pod() {
    use scarab_engine::{rerun_step, RunStatus, Scheduler};
    use scarab_testkit::{FakeClock, InMemoryDb};

    let ns = enter_tier();
    let run = RunId(unique_run("run-orphan"));
    let b = StepId("b".into());
    let c = StepId("c".into());
    let a1 = AttemptId("a1".into());

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client.clone());

    // Launch c's Pod for real: a sleeper that outlives the test if orphaned.
    let sleeper = busybox_spec("sleep 300", true); // busybox runs as root
    let c_run = StepRun {
        check_lane: None,
        key: None,
        run: run.clone(),
        step: c.clone(),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: a1.clone(),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![b.clone()],
        gate_kind: None,
    };
    let h = exec.launch(&c_run, &sleeper).await.expect("launch c");
    assert_eq!(
        poll_until_running(&exec, &h, 90).await,
        ExecState::Running,
        "descendant c is in-flight"
    );

    // Mirror the durable state the engine holds at this point: b Succeeded,
    // c Running on attempt a1 whose recorded handle is the REAL Pod.
    let db = InMemoryDb::new();
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(&run, &b, Some(&sleeper), &[], Timestamp(0))
        .await
        .unwrap();
    db.create_step_run(
        &run,
        &c,
        Some(&sleeper),
        std::slice::from_ref(&b),
        Timestamp(0),
    )
    .await
    .unwrap();
    db.record_step_transition(&run, &b, StepStatus::Pending, StepStatus::Succeeded)
        .await
        .unwrap();
    db.record_attempt(
        &run,
        &c,
        &Attempt {
            id: a1.clone(),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        },
    )
    .await
    .unwrap();
    db.set_attempt_handle(&run, &c, &a1, &h.0).await.unwrap();
    db.record_step_transition(&run, &c, StepStatus::Pending, StepStatus::Running)
        .await
        .unwrap();
    db.seed_run(&run, RunStatus::Running);

    // The human reruns b — c's in-flight attempt is superseded...
    let clock = FakeClock::new(1_000);
    rerun_step(&db, &clock, &run, &b, Some("live-test".into()))
        .await
        .expect("rerun_step");

    // ...and the driver's next supersession pass cancels the REAL Pod.
    let sched = Scheduler::new(&db, &clock, &exec, "live-drv");
    sched
        .reconcile_supersessions()
        .await
        .expect("reconcile_supersessions");

    // The superseded attempt's Pod is GONE from the namespace (grace period
    // honored — allow up to 60s for SIGTERM + kubelet cleanup).
    use kube::api::Api;
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client, &ns);
    let mut gone = false;
    for _ in 0..60 {
        if pods.get_opt(&h.0).await.expect("get pod").is_none() {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(
        gone,
        "the superseded descendant's Pod was torn down, not orphaned"
    );
}

/// LIVE (85b29e0): a step Pod carries the value-ledger label and mounts its
/// credentials from the `-v-` Secrets; a second executor (nothing in memory
/// from the launch) opens its log and reads its source state without
/// reading any Secret; the Attempt-end delete removes the Secrets by name.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_labelled_step_pod_is_read_by_another_executor() {
    let ns = enter_tier();
    let client = kube_client().await;
    let launcher = K8sExecutor::with_client(ns.clone(), client.clone());
    let peer = K8sExecutor::with_client(ns.clone(), kube_client().await);

    let step = step_run_of(&unique_run("run-ledger"), "ledger");
    let mut spec = busybox_spec("echo hello; sleep 5", true);
    spec.secrets = vec!["DB_PASSWORD".into()];
    spec.resolved_secrets =
        scarab_engine::ResolvedSecrets(vec![("DB_PASSWORD".into(), "sekret-db-ledger".into())]);
    let h = launcher.launch(&step, &spec).await.expect("launch");
    let pods: kube::Api<k8s_openapi::api::core::v1::Pod> =
        kube::Api::namespaced(client.clone(), &ns);
    let pod = pods.get(&h.0).await.expect("the Pod");
    assert!(scarab_executor_k8s::has_value_ledger_label(&pod));

    let mut chunks = None;
    for _ in 0..60 {
        if let Ok(Some(c)) = peer.log_stream(&step, LogFrom::Start).await {
            chunks = Some(c);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let mut chunks = chunks.expect("the log opens");
    let first = chunks.next_chunk().await.expect("read").expect("bytes");
    assert!(String::from_utf8_lossy(&first).contains("hello"));
    let state = peer
        .log_source_state(&scarab_engine::LogSourceRef::Step(step.clone()))
        .await
        .expect("state");
    assert!(
        !matches!(state, scarab_engine::LogSourceState::Gone),
        "{state:?}"
    );

    launcher
        .delete_unit_secrets(&h)
        .await
        .expect("attempt-end hook");
    let secrets: kube::Api<k8s_openapi::api::core::v1::Secret> = kube::Api::namespaced(client, &ns);
    assert!(secrets
        .get_opt(&format!("{}-v-secrets", h.0))
        .await
        .expect("get")
        .is_none());
    launcher.cancel(&h).await.expect("cleanup");
}

/// LIVE (RT-R2-1): an overlay that keeps to the author's fields and makes a
/// Pod the API server refuses (a node selector value that is not a label
/// value) fails the step with the API's reason (`Refused`, which the
/// scheduler records as the step's `Config` failure), not a launch error
/// the scheduler retries until the Run dead-letters. No Pod is left behind:
/// the dry run that put the fault on the overlay stores nothing.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn an_overlay_kubernetes_refuses_fails_the_step() {
    let ns = enter_tier();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client.clone());
    use kube::api::Api;
    let pods: Api<k8s_openapi::api::core::v1::Pod> = Api::namespaced(client, &ns);

    let step = step_run_of(&unique_run("run-badoverlay"), "badoverlay");
    let mut spec = busybox_spec("true", true);
    spec.k8s_overlay = Some(serde_json::json!({
        "spec": { "nodeSelector": { "pool": "not a label value!" } }
    }));
    let err = exec
        .launch(&step, &spec)
        .await
        .expect_err("the API server refuses the Pod");
    match &err {
        scarab_engine::ExecError::Refused(m) => {
            assert!(
                m.contains("k8s_overlay") && m.contains("nodeSelector"),
                "{m}"
            )
        }
        other => panic!("expected Refused, got {other:?}"),
    }
    assert!(
        pods.get_opt(&pod_name(&step)).await.expect("get").is_none(),
        "no Pod was created"
    );
}

/// git-bug 07f0de3: the chart's step Pod admission policy, on the kind
/// release. A Pod the server's ServiceAccount creates in the release's step
/// namespace may name only its own per-Pod Secrets and the step
/// ServiceAccount, and no host namespace or path. The test impersonates that
/// ServiceAccount (`SCARAB_TEST_SERVER_USER`, in `SCARAB_TEST_STEP_NAMESPACE`):
///
/// - a Pod the executor builds with per-Pod Secrets (`-v-secrets`,
///   `-v-oidc`) is admitted, and so is one that mounts all ten names a
///   Pod's own Secrets may have: the five `-v-` names and `-workspace` this
///   version writes, and the four a server before 0.7 wrote (a dry run:
///   admission runs, nothing is stored);
/// - a Pod that mounts the server's Secret (the chart names it, like the
///   ServiceAccount, after the release) or another Pod's `-v-` Secret,
///   reads it through envFrom or secretKeyRef, runs as a ServiceAccount
///   other than the step one (the server's, when the step namespace is the
///   release namespace; else one the test makes in the step namespace), or
///   asks for hostPath or hostNetwork is refused, naming the policy;
/// - the same refused Pod created by the test's own (admin) user is
///   admitted: the policy holds only the server's creates;
/// - the executor's launch of a step the policy refuses (a placement
///   baseline that mounts the server's Secret) fails the step with
///   `Refused` and the policy's reason, not a launch error the scheduler
///   would retry until the Run dead-letters.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn the_step_pod_admission_policy_holds_server_created_pods_to_their_own_secrets() {
    use k8s_openapi::api::core::v1::Pod;
    use kube::api::{Api, DeleteParams, PostParams};
    enter_tier();
    let ns = tier_var("SCARAB_TEST_STEP_NAMESPACE");
    let server = tier_var("SCARAB_TEST_SERVER_USER");
    // system:serviceaccount:<release namespace>:<name>
    let mut user = server.rsplitn(3, ':');
    let server_sa = user.next().expect("a ServiceAccount user").to_string();
    let release_ns = user
        .next()
        .expect("a ServiceAccount user names its namespace")
        .to_string();
    let server_secret = server_sa.clone();

    let mut config = kube::Config::infer().await.expect("kube config");
    config.auth_info.impersonate = Some(server.clone());
    let as_server = kube::Client::try_from(config).expect("impersonating client");
    let server_pods: Api<Pod> = Api::namespaced(as_server.clone(), &ns);
    let admin_pods: Api<Pod> = Api::namespaced(kube_client().await, &ns);
    let dry_run = PostParams {
        dry_run: true,
        ..Default::default()
    };
    let name = unique_run("scarab-vap");
    // A busybox Pod with `spec`'s fields set over the defaults.
    let pod = |spec: serde_json::Value| -> Pod {
        let mut value = serde_json::json!({
            "metadata": {"name": name},
            "spec": {
                "automountServiceAccountToken": false,
                "restartPolicy": "Never",
                "containers": [{"name": "step", "image": "busybox:latest", "command": ["true"]}],
            },
        });
        for (k, v) in spec.as_object().expect("a spec fragment") {
            value["spec"][k] = v.clone();
        }
        serde_json::from_value(value).expect("a Pod")
    };

    // Admitted: all ten names of its own per-Pod Secrets, by every kind of
    // reference.
    let own: Vec<String> = [
        "v-secrets",
        "v-token",
        "v-registry",
        "v-oidc",
        "workspace",
        "secrets",
        "token",
        "registry",
        "oidc",
        "v-identity",
    ]
    .iter()
    .map(|s| format!("{name}-{s}"))
    .collect();
    let admitted = pod(serde_json::json!({
        "volumes": [
            {"name": "s", "secret": {"secretName": own[0]}},
            {"name": "p", "projected": {"sources": [{"secret": {"name": own[1]}}, {"secret": {"name": own[2]}}]}},
            {"name": "w", "secret": {"secretName": own[4]}},
            {"name": "legacy-s", "secret": {"secretName": own[5]}},
            {"name": "legacy-p", "projected": {"sources": [{"secret": {"name": own[6]}}, {"secret": {"name": own[7]}}]}},
            {"name": "i", "secret": {"secretName": own[9]}},
        ],
        "containers": [{
            "name": "step", "image": "busybox:latest", "command": ["true"],
            "env": [
                {"name": "T", "valueFrom": {"secretKeyRef": {"name": own[3], "key": "token"}}},
                {"name": "U", "valueFrom": {"secretKeyRef": {"name": own[8], "key": "token"}}},
            ],
            "envFrom": [{"secretRef": {"name": own[0]}}, {"secretRef": {"name": own[5]}}],
        }],
    }));
    server_pods
        .create(&dry_run, &admitted)
        .await
        .expect("a Pod with its own per-Pod Secrets is admitted");
    // Another Pod's `-v-` Secret is not one of them.
    let other_v_secret = format!("{}-other-v-secrets", unique_run("scarab-vap"));

    // A Pod names a ServiceAccount of its own namespace, and Kubernetes'
    // ServiceAccount admission refuses one that does not exist there before
    // the policy runs. When the step namespace is the release namespace the
    // server's own ServiceAccount is the one to refuse. In a separate step
    // namespace (the chart's default, `<release namespace>-steps`) the
    // server's is not there to name, so the case names one the test makes in
    // the step namespace, which the policy does not allow either.
    let sa_api: Api<k8s_openapi::api::core::v1::ServiceAccount> =
        Api::namespaced(kube_client().await, &ns);
    let (refused_sa, made_sa) = if release_ns == ns {
        (server_sa.clone(), None)
    } else {
        let made = unique_run("scarab-vap-sa");
        sa_api
            .create(
                &PostParams::default(),
                &serde_json::from_value(serde_json::json!({"metadata": {"name": made}}))
                    .expect("a ServiceAccount"),
            )
            .await
            .expect("create a ServiceAccount in the step namespace");
        (made.clone(), Some(made))
    };

    let refused = [
        (
            "a Secret volume",
            serde_json::json!({"volumes": [{"name": "s", "secret": {"secretName": server_secret}}]}),
        ),
        (
            "another Pod's -v- Secret",
            serde_json::json!({"volumes": [{"name": "s", "secret": {"secretName": other_v_secret}}]}),
        ),
        (
            "a projected Secret",
            serde_json::json!({"volumes": [{"name": "p", "projected": {"sources": [{"secret": {"name": server_secret}}]}}]}),
        ),
        (
            "envFrom",
            serde_json::json!({"containers": [{"name": "step", "image": "busybox:latest",
                "envFrom": [{"secretRef": {"name": server_secret}}]}]}),
        ),
        (
            "an init container's secretKeyRef",
            serde_json::json!({"initContainers": [{"name": "init", "image": "busybox:latest",
                "env": [{"name": "X", "valueFrom": {"secretKeyRef": {"name": server_secret, "key": "SCARAB_MASTER_KEY"}}}]}]}),
        ),
        (
            "a ServiceAccount other than the step one",
            serde_json::json!({"serviceAccountName": refused_sa}),
        ),
        (
            "a hostPath volume",
            serde_json::json!({"volumes": [{"name": "root", "hostPath": {"path": "/"}}]}),
        ),
        ("hostNetwork", serde_json::json!({"hostNetwork": true})),
    ];
    // Each case's failure is kept, not raised, so the ServiceAccount made
    // above is deleted before the test fails.
    let mut failures = Vec::new();
    for (what, spec) in refused {
        let p = pod(spec);
        match server_pods.create(&dry_run, &p).await {
            Err(kube::Error::Api(ae)) => {
                let by_policy = ae
                    .message
                    .contains("ValidatingAdmissionPolicy 'scarab-step-pods.")
                    && ae.message.contains("Scarab step Pod policy:");
                if ae.code != 403 || !by_policy {
                    failures.push(format!(
                        "{what}: refused with {} but not by the step Pod policy: {}",
                        ae.code, ae.message
                    ));
                }
            }
            other => failures.push(format!(
                "{what}: the server's create was not refused: {other:?}"
            )),
        }
        if let Err(e) = admin_pods.create(&dry_run, &p).await {
            failures.push(format!("{what}: the admin's create was refused: {e}"));
        }
    }
    if let Some(made) = made_sa {
        let _ = sa_api.delete(&made, &DeleteParams::default()).await;
    }
    assert!(failures.is_empty(), "{failures:#?}");

    // The executor, as the server: a step Pod it builds, mounting its
    // `-v-` Secrets, is admitted...
    let exec = K8sExecutor::with_client(ns.clone(), as_server.clone());
    let admitted_step = step("vap-ok");
    let mut credentialed = busybox_spec("true", false);
    credentialed.secrets = vec!["DB_PASSWORD".into()];
    credentialed.resolved_secrets =
        scarab_engine::ResolvedSecrets(vec![("DB_PASSWORD".into(), "sekret-vap".into())]);
    credentialed.admitted_identities = vec![scarab_engine::AdmittedCloudIdentity {
        usable_before_approval: false,
        name: "deploy".into(),
        id: "ci0123456789abcdefghijklmnop".into(),
        environment: None,
        credential: scarab_engine::AdmittedCredential::Token("eyJ.vap.sig".into()),
        issued_at: 1_700_000_000,
        expires_at: 4_102_444_800,
    }];
    exec.launch(&admitted_step, &credentialed)
        .await
        .expect("a step Pod the executor builds is admitted");
    let launched = admin_pods
        .get(&pod_name(&admitted_step))
        .await
        .expect("the admitted Pod");
    let mounted: Vec<String> = launched
        .spec
        .iter()
        .flat_map(|s| s.volumes.iter().flatten())
        .flat_map(|v| {
            let projected = v
                .projected
                .iter()
                .flat_map(|p| p.sources.iter().flatten())
                .filter_map(|src| src.secret.as_ref().map(|s| s.name.clone()));
            v.secret
                .iter()
                .filter_map(|s| s.secret_name.clone())
                .chain(projected)
                .collect::<Vec<_>>()
        })
        .collect();
    for suffix in ["-v-secrets", "-v-identity"] {
        assert!(
            mounted.iter().any(|n| n.ends_with(suffix)),
            "the launched Pod mounts no {suffix} Secret: {mounted:?}"
        );
    }
    let _ = admin_pods
        .delete(&pod_name(&admitted_step), &DeleteParams::default())
        .await;

    // ...and one the policy refuses fails the step.
    let placement: scarab_executor_k8s::PlacementConfig =
        serde_json::from_value(serde_json::json!({"baseline": {"spec": {"volumes": [
            {"name": "stolen", "secret": {"secretName": server_secret}}
        ]}}}))
        .expect("placement");
    let exec = K8sExecutor::with_client(ns.clone(), as_server).with_placement(placement);
    let refused_step = step("vap-refused");
    match exec
        .launch(&refused_step, &busybox_spec("true", false))
        .await
    {
        Err(scarab_engine::ExecError::Refused(m)) => {
            assert!(m.contains("Scarab step Pod policy:"), "{m}")
        }
        other => panic!("the refused step Pod: {other:?}"),
    }
    assert!(
        admin_pods
            .get_opt(&pod_name(&refused_step))
            .await
            .expect("get")
            .is_none(),
        "no Pod was created"
    );
}

/// LIVE (2d78464): a log read that ends cleanly is confirmed as the
/// container's end on a real kubelet. 40 short step Pods, 10 at a time,
/// each read to its end: the source state reaches `Ended` within the
/// tail's end wait (10 s) of the read's end, and its `finished_at` is no
/// more than the tail's skew allowance (2 s) after it, so the tail stores
/// the log as complete and writes no `incomplete` marker. Kills: a kubelet
/// state mapped to something other than `Ended`; a `finished_at` the tail
/// would read as "the read ended before the container did".
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_clean_end_is_confirmed_on_a_real_kubelet() {
    use std::sync::Arc;
    use std::time::Duration;
    /// The tail's `end_wait` and `end_skew_ms` (crates/scarab-server
    /// log_tail.rs `TailTiming::default`).
    const END_WAIT: Duration = Duration::from_secs(10);
    const END_SKEW_MS: i64 = 2_000;
    const PODS: usize = 40;
    const AT_ONCE: usize = 10;

    let ns = enter_tier();
    let exec = Arc::new(K8sExecutor::with_client(ns, kube_client().await));
    let run = unique_run("run-ends");
    let now_ms = || {
        i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    };
    for wave in 0..PODS / AT_ONCE {
        let mut reads = tokio::task::JoinSet::new();
        for i in 0..AT_ONCE {
            let n = wave * AT_ONCE + i;
            let exec = exec.clone();
            let step = step_run_of(&run, &format!("end-{n}"));
            reads.spawn(async move {
                // busybox runs as root: under the non-root baseline the
                // kubelet refuses to start it (CreateContainerConfigError)
                // and the log never opens.
                let spec = busybox_spec(&format!("echo start-{n}; sleep 2; echo done-{n}"), true);
                let h = exec.launch(&step, &spec).await.expect("launch");
                let mut opened = None;
                for _ in 0..120 {
                    if let Ok(Some(c)) = exec.log_stream(&step, LogFrom::Start).await {
                        opened = Some(c);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                let log = drain_to_end(opened.expect("the log opens")).await;
                let read_end = now_ms();
                assert!(
                    String::from_utf8_lossy(&log).contains(&format!("done-{n}")),
                    "pod {n}: the read ended before the last line: {:?}",
                    String::from_utf8_lossy(&log)
                );
                let src = scarab_engine::LogSourceRef::Step(step.clone());
                let deadline = tokio::time::Instant::now() + END_WAIT;
                let finished_at = loop {
                    match exec.log_source_state(&src).await.expect("state") {
                        scarab_engine::LogSourceState::Ended { finished_at, .. } => {
                            break finished_at.0
                        }
                        other => assert!(
                            tokio::time::Instant::now() < deadline,
                            "pod {n}: not Ended within {END_WAIT:?} of the read's end: {other:?}"
                        ),
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                };
                assert!(
                    finished_at <= read_end + END_SKEW_MS,
                    "pod {n}: finished at {finished_at}, {} ms after the read ended at {read_end}",
                    finished_at - read_end
                );
                exec.cancel(&h).await.expect("cleanup");
            });
        }
        while let Some(done) = reads.join_next().await {
            done.expect("a Pod's read");
        }
    }
}

/// GH 287: the attempt watch reports a step Pod whose step exited, with its
/// fence verbatim, so the scheduler polls it before its claim lapses. Other
/// tests' Pods share the namespace, so the case waits for its own fence
/// among the reports; the timeout is a failure bound, not a wait.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn the_attempt_watch_reports_a_step_that_exited() {
    let ns = enter_tier();
    let exec = K8sExecutor::with_client(ns, kube_client().await);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let watch = exec
        .spawn_attempt_watch(move |fence| {
            let _ = tx.send(fence);
        })
        .expect("an executor with a client starts the watch");

    let step = step("watch-exit");
    let h = exec
        .launch(&step, &busybox_spec("true", true))
        .await
        .expect("launch");
    let want = (
        step.run.0.clone(),
        step.step.0.clone(),
        step.attempts[0].id.0.clone(),
    );
    let reported = tokio::time::timeout(std::time::Duration::from_secs(180), async {
        while let Some(fence) = rx.recv().await {
            if fence == want {
                return true;
            }
        }
        false
    })
    .await;
    watch.abort();
    exec.cancel(&h).await.expect("cancel cleans up the pod");
    assert_eq!(
        reported,
        Ok(true),
        "the watch never reported the exited step {want:?}"
    );
}
