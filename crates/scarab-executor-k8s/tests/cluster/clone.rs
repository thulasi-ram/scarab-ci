//! The `clone` step on a real cluster.

use crate::support::{
    clone_env, clone_forge_token, enter_tier, kube_client, poll_to_terminal, tier_var, unique_run,
    workspace_fixture,
};
use scarab_engine::ports::ExecState;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::K8sExecutor;

/// LIVE clone step (ADR-0045): the clone image clones a real
/// public repo at a pinned SHA into /workspace, the workspace (incl. .git) is
/// snapshotted into the CAS, and .git/config is credential-free. Anonymous
/// (public) clone — the token path is covered by unit + enrichment tests.
/// Needs the image: SCARAB_TEST_CLONE_IMAGE (`just test e2e` sets it to the
/// image the pinned clone library runs, by digest). `#[ignore]`d + SCARAB_TEST_KUBE gated.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn clone_step_produces_a_source_workspace() {
    let run_id = unique_run("run-clone");
    let ns = enter_tier();
    let clone_image = tier_var("SCARAB_TEST_CLONE_IMAGE");
    let sha = tier_var("SCARAB_TEST_CLONE_SHA");
    // The downstream `needs: [checkout]` step at the bottom of this test is fed by
    // the fetcher, so this test needs the service too.
    let ws = workspace_fixture();
    let cas = ws.cas.clone();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("checkout".into()),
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
        image: clone_image.clone(),
        command: vec![],
        env: clone_env(sha.as_str(), "1"),
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false, // the clone image is non-root by construction
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(300),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: clone_forge_token(),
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

    let h = exec.launch(&step, &spec).await.expect("launch clone");
    let terminal = poll_to_terminal(&exec, &h, 120).await;
    assert_eq!(terminal, Some(ExecState::Succeeded), "clone step succeeds");

    // The workspace snapshot is the run's source tree — WITH .git (ADR-0045).
    let root = exec
        .output(&h)
        .await
        .expect("output")
        .expect("workspace snapshot");
    let out = tempfile::tempdir().expect("materialize dir");
    cas.materialize(
        &scarab_storage::TreeHash(root.clone()),
        out.path().to_str().unwrap(),
    )
    .await
    .expect("materialize the cloned workspace");
    assert!(out.path().join("Cargo.toml").exists(), "source is present");
    assert!(
        out.path().join(".git").is_dir(),
        ".git retained in the snapshot"
    );
    // .git/config is credential-free (S2 guard held).
    let config = std::fs::read_to_string(out.path().join(".git/config")).expect("git config");
    assert!(
        !config.contains('@') || config.contains("github.com/thulasi-ram"),
        "no credential-bearing URL: {config}"
    );
    assert!(
        config.contains("https://github.com/thulasi-ram/scarab-ci.git"),
        "{config}"
    );

    // A downstream `needs: [checkout]` step consumes the snapshot: the source
    // AND its .git materialize into /workspace (clone → CAS → materialize),
    // and HEAD is the pinned SHA — asserted from inside the cluster.
    let build = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("build".into()),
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
        needs: vec![StepId("checkout".into())],
        gate_kind: None,
    };
    let build_spec = StepSpec {
        image: clone_image.clone(), // has git; entrypoint overridden by command
        command: vec![
            "sh".into(),
            "-c".into(),
            // -c safe.directory: the workspace is materialized by the FETCHER's
            // uid (ADR-0061 s3-feed; the control plane's before that), the step
            // runs as the image's — same situation every CI runner handles for
            // authored git use.
            format!(
                "ls /workspace | head -5; \
                 head=$(git -C /workspace -c safe.directory=/workspace rev-parse HEAD); \
                 echo \"head=$head\"; \
                 test -f /workspace/Cargo.toml && \
                 test \"$head\" = \"{sha}\" && \
                 echo DOWNSTREAM-SEES-PINNED-SOURCE"
            ),
        ],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(300),
        workspace_inputs: vec![root.clone()],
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
    let bh = exec
        .launch(&build, &build_spec)
        .await
        .expect("launch downstream");
    let terminal = poll_to_terminal(&exec, &bh, 120).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "downstream step sees the pinned source"
    );

    exec.cancel(&bh).await.expect("cleanup downstream");
    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE `depth: full` variant (ADR-0045): the full-history clone exposes more
/// than one commit — asserted by a downstream step running `git rev-list
/// --count HEAD` on the materialized workspace.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn clone_depth_full_exposes_history() {
    let run_id = unique_run("run-clone-full");
    let ns = enter_tier();
    let clone_image = tier_var("SCARAB_TEST_CLONE_IMAGE");
    let sha = tier_var("SCARAB_TEST_CLONE_SHA");
    // The history check downstream inherits the checkout, so it is fed by the
    // fetcher (ADR-0061 s3-feed).
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("checkout".into()),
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
        image: clone_image.clone(),
        command: vec![],
        env: clone_env(sha.as_str(), "full"),
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(300),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: clone_forge_token(),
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
    let h = exec.launch(&step, &spec).await.expect("launch full clone");
    let terminal = poll_to_terminal(&exec, &h, 180).await;
    assert_eq!(terminal, Some(ExecState::Succeeded), "full clone succeeds");
    let root = exec
        .output(&h)
        .await
        .expect("output")
        .expect("workspace snapshot");

    let count = StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
        step: StepId("history".into()),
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
        needs: vec![StepId("checkout".into())],
        gate_kind: None,
    };
    let count_spec = StepSpec {
        image: clone_image.clone(),
        command: vec![
            "sh".into(),
            "-c".into(),
            // >1 commit = real history, not a shallow graft.
            "n=$(git -C /workspace -c safe.directory=/workspace rev-list --count HEAD) && \
             echo \"commits=$n\" && [ \"$n\" -gt 1 ]"
                .into(),
        ],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(300),
        workspace_inputs: vec![root],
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
    let ch = exec
        .launch(&count, &count_spec)
        .await
        .expect("launch history check");
    let terminal = poll_to_terminal(&exec, &ch, 120).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "depth: full exposes >1 commit of history"
    );

    exec.cancel(&ch).await.expect("cleanup history");
    exec.cancel(&h).await.expect("cleanup clone");
}

/// LIVE vanished-SHA case (ADR-0045 fencing): a pinned commit that no longer
/// exists upstream is TERMINAL — SourceUnavailable (exit 86), surfaced fast,
/// never a retry loop.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn clone_vanished_sha_fails_fast_with_source_unavailable() {
    let ns = enter_tier();
    let clone_image = tier_var("SCARAB_TEST_CLONE_IMAGE");

    // A clone step is a workspace Step (it publishes the checkout), so since
    // ADR-0061 s3-drain it launches only with a workspace service configured.
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(unique_run("run-clone-gone")),
        step: StepId("checkout".into()),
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
        image: clone_image.clone(),
        command: vec![],
        env: clone_env("0000000000000000000000000000000000000001", "1"),
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(300),
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: clone_forge_token(),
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

    let started = std::time::Instant::now();
    let h = exec
        .launch(&step, &spec)
        .await
        .expect("launch doomed clone");
    let terminal = poll_to_terminal(&exec, &h, 120).await;
    match terminal {
        Some(ExecState::Failed { exit_code, .. }) => {
            assert_eq!(exit_code, Some(86), "SourceUnavailable is exit 86");
        }
        other => panic!("expected a terminal Failed(86), got {other:?}"),
    }
    // Fast = one attempt, no retry loop: well under the 2-minute poll window.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(115),
        "vanished SHA must fail fast, took {:?}",
        started.elapsed()
    );

    exec.cancel(&h).await.expect("cleanup");
}
