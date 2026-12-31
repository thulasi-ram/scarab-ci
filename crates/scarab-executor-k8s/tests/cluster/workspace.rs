//! The workspace data path on a real cluster: snapshots flowing between steps
//! through the CAS, declared outputs, missing inputs, and debug Pods.

use crate::support::{
    busybox_spec, enter_tier, kube_client, poll_to_terminal, step, step_run_of, unique_run,
    workspace_fixture,
};
use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::{pod_name, K8sExecutor};

/// Live workspace flow (ADR-0029/0045 keystone, now ADR-0061 s3-feed): step A
/// writes a file into /workspace, its workspace is snapshotted into the CAS
/// (Executor::output returns the root), and step B (`needs: [A]`) has it
/// materialized and reads it back. Also proves restart determinism: re-running A
/// yields the SAME CAS root. `#[ignore]`d + gated on SCARAB_TEST_KUBE.
///
/// **Step B is now the acceptance test for the fetcher**, not for a control-plane
/// tar tunnel: the only way B can see A's file is if the init container dialled
/// the workspace service and materialised the snapshot itself.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn workspace_flows_from_a_to_b_through_the_cas() {
    let ns = enter_tier();
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    // One unique run id for both steps: they share the run's workspace.
    let run = unique_run("run-ws");
    let step_run = |id: &str, attempt: &str| StepRun {
        check_lane: None,
        key: None,
        run: RunId(run.clone()),
        step: StepId(id.into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId(attempt.into()),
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
    let spec = |cmd: &str, inputs: Vec<String>| StepSpec {
        image: "busybox:latest".into(),
        command: vec!["sh".into(), "-c".into(), cmd.into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true, // busybox runs as root; fsGroup covers the emptyDir
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
        workspace_inputs: inputs,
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
    async fn settle(exec: &K8sExecutor, h: &ExecHandle) -> ExecState {
        poll_to_terminal(exec, h, 90)
            .await
            .expect("pod did not settle")
    }

    // --- Step A: produce a file in /workspace. ---
    let a = step_run("a", "a1");
    let ha = exec
        .launch(
            &a,
            &spec("echo scarab-was-here > /workspace/out.txt", vec![]),
        )
        .await
        .expect("launch A");
    assert_eq!(settle(&exec, &ha).await, ExecState::Succeeded, "A succeeds");
    let root_a = exec
        .output(&ha)
        .await
        .expect("output")
        .expect("A produced a workspace snapshot");

    // --- Step B (needs: [A]): the file is materialized and readable. ---
    let b = step_run("b", "a1");
    let hb = exec
        .launch(
            &b,
            &spec(
                "grep -q scarab-was-here /workspace/out.txt",
                vec![root_a.clone()],
            ),
        )
        .await
        .expect("launch B");
    assert_eq!(
        settle(&exec, &hb).await,
        ExecState::Succeeded,
        "B read the file A wrote — the workspace flowed through the CAS"
    );

    // --- Restart determinism, on the digest that carries it (git-bug 945b1f4). ---
    //
    // This once asserted `root_a == root_a2` — same content, same CAS root — and
    // that assertion was **right about the requirement and wrong about the
    // digest**, which is why it started failing here. ADR-0061's s7 put `mtime_ms`
    // into the tree entry, deliberately, so cross-Step incremental compilation
    // stops being degraded; the entry is in the hash preimage, so a root moves with
    // the wall clock. Measured on this very cluster, the two roots differed in
    // exactly one field:
    //
    //   6ab25ad8… [{"name":"out.txt","target":{"Blob":"d112afe6…"},"mode":420,"mtime_ms":1785098063000}]
    //   93722441… [{"name":"out.txt","target":{"Blob":"d112afe6…"},"mode":420,"mtime_ms":1785098073000}]
    //
    // It was narrowed to "the blob addresses match" for one commit, as a holding
    // position with a pointer to the ticket. s8 answers it: the requirement lives on
    // the **content identity** — the same fold with mtimes dropped, which is what
    // ADR-0027's invalidation compares — and both halves are asserted here, because
    // the pair is the point. If the roots ever stop differing, s7's mtime fidelity
    // has silently regressed; if the identities ever start differing, ADR-0027 is
    // dead again and nothing downstream will ever be skipped.
    let a2 = step_run("a", "a2");
    let ha2 = exec
        .launch(
            &a2,
            &spec("echo scarab-was-here > /workspace/out.txt", vec![]),
        )
        .await
        .expect("relaunch A");
    assert_eq!(settle(&exec, &ha2).await, ExecState::Succeeded);
    let root_a2 = exec.output(&ha2).await.expect("output").expect("snapshot");
    assert_ne!(
        root_a, root_a2,
        "two attempts write at different wall clocks, so their ROOTS must differ — \
         if they stop differing, the CAS stopped recording mtimes and s7's fidelity \
         work has regressed"
    );

    let identity_a = exec
        .output_identity(&ha)
        .await
        .expect("identity")
        .expect("A recorded a content identity");
    let identity_a2 = exec
        .output_identity(&ha2)
        .await
        .expect("identity")
        .expect("A2 recorded a content identity");
    assert_eq!(
        identity_a, identity_a2,
        "same content => same CONTENT IDENTITY across attempts. This is the \
         restart determinism ADR-0027 is built on; when it moves with the clock, a \
         producer's re-run always invalidates every dependent and skip-if-unchanged \
         is dead (git-bug 945b1f4)"
    );

    // Both roots still resolve independently: an identity is a label on evidence,
    // never a redirection, so attempt a1's workspace is still exactly a1's.
    let blobs_of = |entries: Vec<scarab_storage::TreeEntry>| {
        let mut v: Vec<String> = entries
            .into_iter()
            .map(|e| match e.target {
                scarab_storage::TreeTarget::Blob(b) => format!("{}={}", e.name, b.0),
                scarab_storage::TreeTarget::Tree(t) => format!("{}/{}", e.name, t.0),
            })
            .collect();
        v.sort();
        v
    };
    let first = ws
        .cas
        .tree_entries(&scarab_storage::TreeHash(root_a.clone()))
        .await
        .expect("read A's tree");
    let second = ws
        .cas
        .tree_entries(&scarab_storage::TreeHash(root_a2.clone()))
        .await
        .expect("read A2's tree");
    assert_eq!(
        blobs_of(first),
        blobs_of(second),
        "same content => same BLOB addresses, in both attempts' own trees"
    );

    for h in [ha, hb, ha2] {
        exec.cancel(&h).await.expect("cleanup");
    }
}

/// LIVE ADR-0061 part 4 (s4): at the **instant** `Succeeded` is first observed,
/// the Attempt's Workspace Snapshot must already be durable and readable.
///
/// The unit tests pin the *rule* (`settled_state` / `workspace_snapshot_lost`)
/// against Pod fixtures. This pins the *ordering* against the real thing, which is
/// what the rule is about — and since ADR-0061 s3-drain the real thing goes
/// through the HELPER: the control plane execs `scarab-wsfetch drain` in the
/// egress container, the helper uploads from inside the Pod and the Depot
/// streams every durable member into the fence's PACKS as it arrives, seals
/// them and writes the fence's COMMIT PACK last (ADR-0067 parts 4 and 8 — the
/// ADR-0064 flush RPC is deleted); `drive_workspace` — record-first — reads
/// the drain record back, patches `scarab.io/workspace-root`, and only then
/// releases the egress barrier. So the first `Succeeded` a caller can see is
/// already backed by content the BUCKET holds. A green verdict whose snapshot
/// is not yet (or never) durable is a claim the durable record cannot back
/// (CONTEXT.md §2).
///
/// Deliberately asserted on the FIRST terminal observation, not after a settle
/// loop: polling until the root appears would test nothing at all. And
/// deliberately read back off the **bucket alone** (ADR-0067 part 11), never
/// through the Depot: the Depot also caches, so a readback through it proves
/// presence, not durability. Since ADR-0067 durable content is never written
/// loose — a cold `tree_entries`/`get_blob` would 404 on a perfectly durable
/// snapshot — so the walk resolves every address through the commit packs'
/// member rows and re-hashes the ranged bytes against the address.
/// Mutations this kills: report a verdict before the commit pack is written,
/// drop the fixture's `with_workspace_depot` wiring, label the published
/// closure `cache-only`, or release a verdict off the exec's exit code with no
/// record behind it — either way the closure is not in the bucket at the
/// instant of green and the walk fails.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_green_attempt_is_backed_by_a_durable_snapshot_at_the_instant_it_goes_green() {
    let ns = enter_tier();
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(unique_run("run-ws-durable")),
        step: StepId("produce".into()),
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
        image: "busybox:1.36".into(),
        command: vec![
            "sh".into(),
            "-c".into(),
            "mkdir -p /workspace/dist && echo durable > /workspace/dist/evidence.txt".into(),
        ],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true,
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
    assert_eq!(
        poll_to_terminal(&exec, &h, 120).await,
        Some(ExecState::Succeeded)
    );

    // 1. The verdict carries a root. Without ADR-0061 part 4's rule a Pod whose
    //    barrier died could report Succeeded with `output() == None`, and the
    //    engine records the output only `if Some` and finalises the step anyway.
    let root = exec
        .output(&h)
        .await
        .expect("output")
        .expect("Succeeded must carry a workspace snapshot root");

    // 2. The fence's RECEIPT is in the bucket: its commit pack exists (ADR-0067
    //    part 8 — "did this Attempt's drain finish?" IS "does its commit pack
    //    exist") and names exactly the root the verdict carries.
    use scarab_storage::ObjectStore as _;
    let fence_key =
        scarab_workspace_client::drain_fence_key(&step.run.0, &step.step.0, &step.attempts[0].id.0);
    let listed = ws.cold.list_objects("packs/").await.expect("list packs");
    // Each record POST writes at a key of its own, and a retried POST can
    // leave a second object, so every one of this fence's is checked.
    let receipts: Vec<&str> = listed
        .iter()
        .map(|o| o.key.as_str())
        .filter(|key| key.starts_with(&format!("packs/{fence_key}/commit-")))
        .collect();
    assert!(
        !receipts.is_empty(),
        "a green Attempt's commit pack must be in the BUCKET at the instant \
         Succeeded is first observed (ADR-0061 part 4 / ADR-0067 parts 4+8)"
    );
    let tagged_root = format!("sha256:{root}");
    for key in receipts {
        let commit: serde_json::Value =
            serde_json::from_slice(&ws.cold.get(key).await.expect("read the commit pack"))
                .expect("the commit pack parses");
        assert_eq!(
            commit["published_root"].as_str(),
            Some(tagged_root.as_str()),
            "the receipt must name the root the verdict carries: {commit}"
        );
    }

    // 3. Every member of the published closure is IN the bucket. Resolve
    //    addresses through every committed pack's FOOTER (read off the bucket
    //    by `pack_index`, not taken on the receipt's word) — every commit pack,
    //    not only this fence's, because a durable member another fence already
    //    packed is legitimately deduped (`/have`), never re-uploaded.
    let mut where_is: std::collections::HashMap<String, (String, u64, u64)> =
        std::collections::HashMap::new();
    // `commit.pack` is the name older servers wrote.
    for obj in listed.iter().filter(|o| {
        let name = o.key.rsplit('/').next().unwrap_or_default();
        name == "commit.pack" || name.starts_with("commit-")
    }) {
        let doc: serde_json::Value =
            serde_json::from_slice(&ws.cold.get(&obj.key).await.expect("read commit pack"))
                .expect("a commit pack parses");
        for pack in doc["packs"].as_array().into_iter().flatten() {
            let key = pack["key"].as_str().expect("pack key").to_string();
            for m in ws
                .cold
                .pack_index(&key)
                .await
                .expect("a committed pack's footer reads")
            {
                where_is
                    .entry(m.address)
                    .or_insert_with(|| (key.clone(), m.offset, m.len));
            }
        }
    }
    let read_member = |hex: String| {
        let at = where_is.get(&format!("sha256:{hex}")).cloned();
        let cold = ws.cold.clone();
        async move {
            let (key, offset, len) = at.unwrap_or_else(|| {
                panic!(
                    "{hex} is in a green Attempt's published closure but in no committed \
                     pack at the instant Succeeded is first observed (ADR-0067)"
                )
            });
            let bytes = cold
                .get_range(&key, offset, len)
                .await
                .expect("ranged member read");
            assert_eq!(
                scarab_storage::sha256_hex(&bytes),
                hex,
                "the bytes at {key}@{offset}+{len} must BE the content they are filed as"
            );
            bytes
        }
    };
    let mut frontier = vec![root.clone()];
    let mut saw_dist = false;
    let mut blobs_in_cold = 0u32;
    while let Some(tree) = frontier.pop() {
        let entries: Vec<scarab_storage::TreeEntry> =
            serde_json::from_slice(&read_member(tree).await).expect("a packed tree parses");
        for entry in entries {
            saw_dist |= entry.name == "dist";
            match entry.target {
                scarab_storage::TreeTarget::Tree(t) => frontier.push(t.0),
                scarab_storage::TreeTarget::Blob(b) => {
                    read_member(b.0).await;
                    blobs_in_cold += 1;
                }
            }
        }
    }
    assert!(saw_dist, "the snapshot must contain what the step wrote");
    assert!(
        blobs_in_cold > 0,
        "the closure walk must have proven at least one blob durable — an empty \
         walk would pass over a snapshot that lost its content"
    );

    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE: a Step whose input snapshot does not exist must get a **verdict**, not a
/// hang (ADR-0061 s3-feed).
///
/// This is only reachable now. The `busybox` doorstop the fetcher replaced could
/// not fail — it spun on a marker file — so a missing input was discovered by the
/// control plane and mapped to `DriveErr::InputMissing`. The discovery moved into
/// the Pod, and this test is what proves the real fetcher's verdict reaches the
/// executor classified per the e140121 fetch exit table (491b27d): a root gone
/// from every tier is fetch exit 2 → `MissingInputs` — NOT `Infra` (re-launching
/// the identical spec cannot re-create evicted content, so burning the infra
/// auto-retry budget and dead-lettering would blame an operator who can fix
/// nothing), with a cause that names the exit and the Rerun/Retry remedy.
///
/// Kind-tier and not unit-testable: the *unit* test pins `pod_state`'s reading of
/// a Pod fixture, but that a real fetcher exits non-zero, and that the kubelet
/// then reports the Pod the way the fixture claims, is exactly the
/// "reports success but structurally cannot work" seam a cluster is needed for.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_missing_input_snapshot_fails_the_attempt_instead_of_hanging() {
    let ns = enter_tier();
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(unique_run("run-ws-missing")),
        step: StepId("consume".into()),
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
        needs: vec![StepId("produce".into())],
        gate_kind: None,
    };
    // A well-formed but absent snapshot root: 64 hex chars, so it passes the
    // service's path guard and gets a genuine 404 rather than a 400.
    let spec = StepSpec {
        image: "busybox:1.36".into(),
        command: vec!["sh".into(), "-c".into(), "echo should-never-run".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
        workspace_inputs: vec!["f".repeat(64)],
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
    match poll_to_terminal(&exec, &h, 120).await {
        Some(ExecState::Failed {
            exit_code: None,
            class: FailureClass::MissingInputs,
            cause: Some(cause),
        }) => assert!(
            cause.contains("fetch exit 2") && cause.contains("Rerun/Retry"),
            "the cause must name the fetcher's exit and the remedy: {cause}"
        ),
        other => panic!(
            "a fetch that cannot find its input must fail the attempt fast as \
             MissingInputs (fetch exit 2) — the old doorstop would have waited for a \
             feed that never came; got {other:?}"
        ),
    }
    exec.cancel(&h).await.expect("cleanup");
}

/// LIVE: a Step that inherits a workspace when no workspace service is configured
/// is **refused at launch** (ADR-0061 s3-feed, fail-closed).
///
/// The tempting alternative is to let the Pod run with an empty `/workspace`. That
/// does not fail — it produces a *wrong answer*, and the Attempt then claims in
/// the durable record to have tested a tree that was never there, which is the one
/// thing this product may not do (CONTEXT.md §2). There is deliberately no
/// fallback to the deleted control-plane feed (ADR-0061 D2.3).
///
/// Since ADR-0061 s3-drain (2a60d74) the gate covers EVERY workspace Step, not
/// only those with inputs: the egress helper drains each workspace Pod to the
/// Depot under the workspace token, so without a service even a first step
/// would mount a token Secret nothing creates (FailedMount forever) and could
/// never publish. The positive control is therefore an executor that differs
/// ONLY by having the service: it launches the same step, which pins the
/// refusal to the missing service rather than to anything else in the spec.
///
/// No cluster work happens here beyond connecting and the control's one Pod,
/// but it lives in this tier because it asserts on the real `Executor::launch`.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_step_with_inputs_is_refused_when_no_workspace_service_is_configured() {
    let ns = enter_tier();
    let client = kube_client().await;
    let tmp = tempfile::tempdir().expect("cas dir");
    let cas: std::sync::Arc<dyn scarab_storage::Cas> = std::sync::Arc::new(
        scarab_storage_s3::S3Storage::local(tmp.path().to_str().unwrap()).expect("local cas"),
    );
    // Workspace CAS wired, NO workspace service.
    let exec = K8sExecutor::with_client(ns, client).with_workspace_cas(cas);

    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId(unique_run("run-ws-unconfigured")),
        step: StepId("consume".into()),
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
        needs: vec![StepId("produce".into())],
        gate_kind: None,
    };
    let mut spec = StepSpec {
        image: "busybox:1.36".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(60),
        workspace_inputs: vec!["a".repeat(64)],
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
    let pods: kube::Api<k8s_openapi::api::core::v1::Pod> = kube::Api::namespaced(
        kube_client().await,
        &std::env::var("SCARAB_TEST_KUBE_NS").unwrap_or_else(|_| "default".to_string()),
    );
    // With inputs (/workspace would be silently empty), then with none (the
    // snapshot could never drain): both refused, both BEFORE any effect.
    for (shape, inputs) in [
        ("with inputs", vec!["a".repeat(64)]),
        ("without inputs", vec![]),
    ] {
        spec.workspace_inputs = inputs;
        let err = exec
            .launch(&step, &spec)
            .await
            .expect_err("must refuse, not create a Pod whose workspace cannot be served");
        assert!(
            format!("{err:?}").contains("no workspace service is configured"),
            "{shape}: {err:?}"
        );
        assert!(
            pods.get_opt(&pod_name(&step))
                .await
                .expect("get pod")
                .is_none(),
            "{shape}: a refused launch must leave nothing behind"
        );
    }

    // The control: the SAME step and spec, on an executor that differs only by
    // having the service, launches.
    let ws = workspace_fixture();
    let configured = K8sExecutor::with_client(
        std::env::var("SCARAB_TEST_KUBE_NS").unwrap_or_else(|_| "default".to_string()),
        kube_client().await,
    )
    .with_workspace_cas(ws.cas.clone())
    .with_workspace_depot(ws.depot.clone())
    .with_workspace_service(ws.fetch.clone());
    let h = configured
        .launch(&step, &spec)
        .await
        .expect("with a service configured the same step launches");
    configured.cancel(&h).await.expect("cleanup");
}

/// LIVE per-path publishing (`outputs:`, ADR-0007): the drain prunes the
/// published snapshot to the declared paths, and a dependent materializes only
/// those. Since ADR-0061 s3-drain the prune runs IN-POD, inside
/// `scarab-wsfetch drain`, from argv the control plane sources off the Pod
/// annotation (argv is transport, the annotation is truth) — so this case now
/// drives helper exec → DrainRecord → record-first classification end to end,
/// including the OutputContract leg below arriving via the record.
/// Kind-tier because `FakeExecutor` has no workspace at all, so this wiring is
/// k8s-observable-only (the feature-acceptance rule's kind trigger). The prune
/// *algebra* is proven in-process in `scarab-storage-s3/tests/workspace.rs`.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn declared_outputs_publish_only_those_paths_through_the_cas() {
    let ns = enter_tier();
    let ws = workspace_fixture();
    let run_id = unique_run("run-ws-out");

    let client = kube_client().await;
    // The pruned root must be readable BY THE FETCHER, so the executor's `Cas` is
    // the workspace service — a host tempdir would leave step B unable to see
    // anything and the assertion below would pass for the wrong reason.
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let step_run = |id: &str| StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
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
    };
    let spec = |cmd: &str, inputs: Vec<String>, outputs: Vec<String>| StepSpec {
        image: "busybox:latest".into(),
        command: vec!["sh".into(), "-c".into(), cmd.into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
        workspace_inputs: inputs,
        workspace_outputs: outputs,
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

    // Producer writes a publishable dir AND junk; it declares only `dist`.
    let a = step_run("a");
    let ha = exec
        .launch(
            &a,
            &spec(
                "mkdir -p /workspace/dist /workspace/target && \
                 echo shipped > /workspace/dist/app && \
                 echo cache > /workspace/target/huge && \
                 echo scratch > /workspace/scratch.tmp",
                vec![],
                vec!["dist".into()],
            ),
        )
        .await
        .expect("launch A");
    assert_eq!(
        poll_to_terminal(&exec, &ha, 90).await,
        Some(ExecState::Succeeded),
        "the producer succeeds"
    );
    let root_a = exec
        .output(&ha)
        .await
        .expect("output")
        .expect("A published a snapshot");

    // The consumer sees `dist` and NOTHING else.
    let b = step_run("b");
    let hb = exec
        .launch(
            &b,
            &spec(
                "grep -q shipped /workspace/dist/app && \
                 [ ! -e /workspace/target ] && [ ! -e /workspace/scratch.tmp ]",
                vec![root_a.clone()],
                vec![],
            ),
        )
        .await
        .expect("launch B");
    assert_eq!(
        poll_to_terminal(&exec, &hb, 90).await,
        Some(ExecState::Succeeded),
        "B must see the declared `dist` and none of the undeclared files"
    );

    // Fail-closed: declaring a path the step never produced fails the step with
    // a permanent, author-fixable verdict — not a narrower publish, not a retry.
    let c = step_run("c");
    let hc = exec
        .launch(
            &c,
            &spec(
                "mkdir -p /workspace/dist && echo shipped > /workspace/dist/app",
                vec![],
                vec!["dist".into(), "coverage".into()],
            ),
        )
        .await
        .expect("launch C");
    // Since f463ad3 ("failures that say why") the verdict carries its cause —
    // which must name the path the author declared and never produced, or the
    // red step is undiagnosable from the run page.
    match poll_to_terminal(&exec, &hc, 90).await {
        Some(ExecState::Failed {
            exit_code: None,
            class: scarab_engine::ports::FailureClass::Config,
            cause: Some(cause),
        }) => assert!(
            cause.contains("not produced") && cause.contains("coverage"),
            "the cause must name the missing declared path: {cause}"
        ),
        other => panic!(
            "a declared-but-missing output is a developer verdict (Config), not \
             infra churn; got {other:?}"
        ),
    }

    for h in [ha, hb, hc] {
        exec.cancel(&h).await.expect("cleanup");
    }
}

/// Ticket 2e1a458, the one leg only a real kubelet can prove: the fetch init
/// container — running as uid 65532 under the restricted baseline — can
/// actually WRITE `/dev/termination-log`, and the kubelet captures it as the
/// container's `terminated.message`, which is the entire transport of the
/// fan-in collision evidence. Two producers collide on `shared.txt`; the
/// consumer must materialise the LAST declared root's bytes (ADR-0007), and
/// `Executor::workspace_provisioning` must hand back the parsed summary.
///
/// If this fails with a missing/empty message on a kubelet that denies the
/// write, the named contingency is `terminationMessagePolicy:
/// FallbackToLogsOnError` on the fetch container — wire it there, don't
/// weaken this assertion. Env-gated like every case here, and the fixture
/// PANICS when opted in with missing prereqs (the live-tier silent-skip
/// rule).
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn fanin_collision_summary_survives_the_termination_log_as_uid_65532() {
    let ns = enter_tier();
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let run_id = unique_run("run-fanin");
    let step_run = |id: &str| StepRun {
        check_lane: None,
        key: None,
        run: RunId(run_id.clone()),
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
    };
    let spec = |cmd: &str, inputs: Vec<String>| StepSpec {
        image: "busybox:latest".into(),
        command: vec!["sh".into(), "-c".into(), cmd.into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: true, // busybox runs as root; fsGroup covers the emptyDir
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(120),
        workspace_inputs: inputs,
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
    async fn settle(exec: &K8sExecutor, h: &ExecHandle) -> ExecState {
        poll_to_terminal(exec, h, 90)
            .await
            .expect("pod did not settle")
    }

    // Producers B then C, both writing shared.txt with different bytes.
    let b = step_run("b");
    let hb = exec
        .launch(&b, &spec("echo b-bytes > /workspace/shared.txt", vec![]))
        .await
        .expect("launch B");
    assert_eq!(settle(&exec, &hb).await, ExecState::Succeeded, "B succeeds");
    let root_b = exec.output(&hb).await.expect("output").expect("B snapshot");

    let c = step_run("c");
    let hc = exec
        .launch(&c, &spec("echo c-bytes > /workspace/shared.txt", vec![]))
        .await
        .expect("launch C");
    assert_eq!(settle(&exec, &hc).await, ExecState::Succeeded, "C succeeds");
    let root_c = exec.output(&hc).await.expect("output").expect("C snapshot");

    // Consumer D declares [B, C]: C's bytes must win, and the collision must
    // ride the termination message back out.
    let d = step_run("d");
    let hd = exec
        .launch(
            &d,
            &spec(
                "grep -q c-bytes /workspace/shared.txt",
                vec![root_b.clone(), root_c.clone()],
            ),
        )
        .await
        .expect("launch D");
    assert_eq!(
        settle(&exec, &hd).await,
        ExecState::Succeeded,
        "D read the LAST declared root's bytes (ADR-0007 last-wins)"
    );

    let report = exec
        .workspace_provisioning(&hd)
        .await
        .expect("workspace_provisioning read")
        .expect(
            "the fetch container's termination summary must be present: the uid-65532 \
             write to /dev/termination-log failed or the kubelet did not capture it \
             (contingency: terminationMessagePolicy: FallbackToLogsOnError)",
        );
    assert_eq!(report.collisions, 1, "one colliding path");
    assert_eq!(report.sample.len(), 1);
    assert_eq!(report.sample[0].path, "shared.txt");
    assert_eq!(
        (report.sample[0].winner, report.sample[0].loser),
        (1, 0),
        "declared indices: root 1 (C) wins over root 0 (B)"
    );
}

/// LIVE `DebugLauncher` (git-bug 16faa7c): a debug Pod opened on a finished
/// step re-materialises that step's snapshot at `/workspace`, and a shell
/// attached to it can read the content.
///
/// The debug Pod shares the fetcher with a real Step (ADR-0061 s3-feed) but
/// three things about its path were never observed working, and this case
/// pins all of them on the real cluster:
///
/// 1. its token is minted on a fence no Step ever produces (`attempt:
///    "debug"`, a single root) — if the service refused it, the fetcher init
///    container fails and the shell container never starts;
/// 2. its token Secret is created AFTER the Pod (so it can be
///    owner-referenced) — if the kubelet's FailedMount retry did not pick it
///    up, the Pod never reaches Running inside `launch_debug`'s wait;
/// 3. the snapshot actually lands: the shell reads A's bytes back through
///    `attach_debug`, the same stream the UI's "open a shell" bridges.
///
/// (The ticket's third concern, a TTL past the token's 24 h cap, is not
/// reachable: the only production caller passes 3600 s.)
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_debug_pod_rematerialises_a_finished_steps_snapshot() {
    use scarab_executor_k8s::DebugLauncher;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let ns = enter_tier();
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    // --- A finished step with a snapshot to debug. ---
    let a = StepRun {
        step: StepId("producer".into()),
        ..step("run-debug")
    };
    let mut spec = busybox_spec("echo scarab-debug-marker > /workspace/out.txt", true);
    spec.timeout_seconds = Some(120);
    let ha = exec.launch(&a, &spec).await.expect("launch A");
    assert_eq!(
        poll_to_terminal(&exec, &ha, 90).await,
        Some(ExecState::Succeeded),
        "A succeeds"
    );
    let root_a = exec
        .output(&ha)
        .await
        .expect("output")
        .expect("A produced a workspace snapshot");

    // --- The debug Pod. `launch_debug` returns only once the shell container
    // is Running, i.e. after the fetcher init container exited 0 — which needs
    // both the late-created token Secret mounted and the `debug` fence's token
    // accepted by the service. ---
    let dp = exec
        .launch_debug(
            &a,
            "busybox:latest",
            &scarab_pipeline::Resources::default(),
            Some(&root_a),
            300,
            None,
        )
        .await
        .expect("the debug Pod reaches Running with its snapshot fed");

    // --- Shell in and read the snapshot back. ---
    let mut io = exec.attach_debug(&dp.name).await.expect("attach");
    io.input
        .write_all(b"cat /workspace/out.txt; exit\n")
        .await
        .expect("type into the shell");
    io.input.flush().await.expect("flush");
    let mut seen = Vec::new();
    let read = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut buf = [0u8; 4096];
        loop {
            match io.output.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    seen.extend_from_slice(&buf[..n]);
                    // The TTY echoes the typed line, which does not contain
                    // the marker — only `cat`'s output does.
                    if String::from_utf8_lossy(&seen).contains("scarab-debug-marker") {
                        break;
                    }
                }
            }
        }
    })
    .await;
    let out = String::from_utf8_lossy(&seen).into_owned();
    exec.teardown_debug(&dp.name).await.expect("teardown");
    exec.cancel(&ha).await.expect("cleanup");
    assert!(
        read.is_ok(),
        "the shell went quiet without output; got: {out:?}"
    );
    assert!(
        out.contains("scarab-debug-marker"),
        "the debug shell must see the finished step's workspace; got: {out:?}"
    );
}

/// LIVE `needs:` + a uid-pinned service sidecar (git-bug 908f534).
///
/// The ticket's worry: a service pinning a non-root uid (ADR-0058
/// `run_as_user`, `999` for the official `postgres` image) used to become the
/// Pod's `fsGroup`, the kubelet would chown `/workspace` to `root:999 0775`, and
/// neither the fetcher nor the step (both only in group 65532) could write it.
/// PR #110 moved the service gid to `supplementalGroups` and pinned `fsGroup`
/// to `WORKSPACE_GID`.
///
/// Observed on kind (k8s 1.36, containerd) with the PRE-#110 shape forced back
/// in (`fsGroup: 999`, `supplementalGroups: [65532]`), this case still passes:
/// the emptyDir is created `drwxrwsrwx` (0777, not 0775), and the kubelet adds
/// `fsGroup` to every container's supplementary groups, so both the fetcher
/// and the step are in group 999 anyway. So this is not a regression test for
/// that shape — it is the ticket's owed proof that the combination works:
/// the step reads the fed input, modifies a fed file, writes into a fed
/// directory and the root, reaches the service on localhost:5432, succeeds,
/// and its drained snapshot holds the result.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_needs_step_with_a_uid_pinned_service_can_write_its_workspace() {
    let ns = enter_tier();
    let ws = workspace_fixture();

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    let run_id = unique_run("run-svc-ws");
    let a = step_run_of(&run_id, "producer");
    let mut producer = busybox_spec(
        "mkdir -p /workspace/sub \
         && echo seeded > /workspace/seed.txt \
         && echo inner > /workspace/sub/inner.txt",
        true,
    );
    producer.timeout_seconds = Some(120);
    let ha = exec.launch(&a, &producer).await.expect("launch producer");
    assert_eq!(
        poll_to_terminal(&exec, &ha, 90).await,
        Some(ExecState::Succeeded),
        "producer succeeds"
    );
    let root_a = exec
        .output(&ha)
        .await
        .expect("output")
        .expect("producer snapshot");

    let b = step_run_of(&run_id, "consumer");
    let mut consumer = busybox_spec(
        "test -f /workspace/seed.txt \
         && echo appended >> /workspace/seed.txt \
         && touch /workspace/sub/from-consumer \
         && touch /workspace/from-consumer \
         && nc -z -w 10 127.0.0.1 5432",
        true,
    );
    consumer.timeout_seconds = Some(180);
    consumer.workspace_inputs = vec![root_a];
    consumer.services = vec![scarab_pipeline::ServiceSpec {
        // Kind-loaded by `just test e2e` and the e2e workflow: a tagged
        // image is IfNotPresent, so the node never pulls it.
        image: "postgres:16".into(),
        command: vec![],
        args: vec![],
        env: [("POSTGRES_HOST_AUTH_METHOD".to_string(), "trust".to_string())].into(),
        ports: vec![5432],
        ready: None,
        run_as_user: Some(999),
        run_as_root: false,
    }];
    let hb = exec.launch(&b, &consumer).await.expect("launch consumer");
    let terminal = poll_to_terminal(&exec, &hb, 180).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "a needs: step beside a uid-999 service must get a writable /workspace"
    );

    let root_b = exec
        .output(&hb)
        .await
        .expect("output")
        .expect("consumer snapshot");
    let mut names: Vec<String> = ws
        .cas
        .tree_entries(&scarab_storage::TreeHash(root_b))
        .await
        .expect("read the consumer's tree")
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "from-consumer".to_string(),
            "seed.txt".to_string(),
            "sub".to_string()
        ],
        "the drain snapshotted the fed input AND the step's own write"
    );

    for h in [ha, hb] {
        exec.cancel(&h).await.expect("cleanup");
    }
}
