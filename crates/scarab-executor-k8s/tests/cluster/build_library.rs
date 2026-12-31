//! The build library on a real cluster: building and pushing images to a local
//! registry.

use crate::support::{
    busybox_spec, enter_tier, kube_client, poll_to_terminal, terminal_with_log, tier_var,
    unique_run, workspace_fixture, WorkspaceFixture,
};
use scarab_engine::ports::ExecState;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Executor, RunId, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_executor_k8s::K8sExecutor;

/// The build Step the build library makes for an invoke `image` with the
/// default `platforms` (`native`).
const NATIVE_BUILD: &str = "image/build[arch=native]";

/// The build library: the pinned copy in scarab-testkit.
const BUILD_LIBRARY: &str = include_str!("../../../scarab-testkit/fixtures/libraries/build.yaml");

/// The build library (the pinned copy in scarab-testkit) compiled as Run
/// creation stores it, for one invoke `image` whose `with:` holds `with`
/// (YAML lines, each after the first indented six spaces). Every build Step
/// runs in the `rootless-buildkit` sandbox with no registry credential; the
/// push Step `image/push` holds
/// the credential and is not sandboxed.
fn build_library_ir(with: &str) -> scarab_pipeline::PipelineIr {
    library_ir(BUILD_LIBRARY, with)
}

/// [`build_library_ir`] for the library file `content`, invoked in the
/// Environment `ci`, which a Step that reads secrets needs.
fn library_ir(content: &str, with: &str) -> scarab_pipeline::PipelineIr {
    let ir = scarab_pipeline::compile_with_libraries(
        &format!(
            "environment: ci\nsteps:\n  - id: image\n    invoke: lib:scarab-ci::image::build\n    with:\n      {with}"
        ),
        &scarab_pipeline::Libraries {
            installed: std::collections::BTreeMap::from([(
                "scarab-ci::image::build".to_string(),
                scarab_pipeline::InstalledLibrary {
                    content: content.to_string(),
                    source: "github.com/scarab-ci/image//build.yaml@test".into(),
                    cloud_identities: Default::default(),
                },
            )]),
            ..Default::default()
        },
    )
    .expect("the build library compiles");
    let builds: Vec<_> = ir
        .steps
        .iter()
        .filter(|s| s.id.starts_with("image/build["))
        .collect();
    assert!(!builds.is_empty(), "no build Step");
    for s in builds {
        assert!(!s.registry_auth.asks(), "{}", s.id);
        assert_eq!(
            s.sandbox(),
            Some(scarab_pipeline::Sandbox::RootlessBuildkit),
            "{}",
            s.id
        );
    }
    let push = ir
        .steps
        .iter()
        .find(|s| s.id == "image/push")
        .expect("the push Step");
    assert!(push.registry_auth.asks());
    assert_eq!(push.sandbox(), None);
    ir
}

/// The value of `name` in `spec`'s env.
fn env_of(spec: &StepSpec, name: &str) -> String {
    spec.env
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| panic!("no {name} in {:?}", spec.env))
}

/// A stub results API on the server's own route, on a free host port:
/// records the Step id `Path` decodes and the body of every POST the
/// results sidecars make. The library's Steps are `image/<id>`, so the
/// sidecar's URL must carry the id as ONE encoded segment. This stub used
/// to accept any path, and so did not see the raw `/` that sent every
/// invoked Step's results to the server's web UI fallback (a 200 that
/// stored nothing).
async fn results_listener() -> (
    u16,
    std::sync::Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>>,
) {
    let received: std::sync::Arc<tokio::sync::Mutex<Vec<(String, serde_json::Value)>>> =
        Default::default();
    let rec = received.clone();
    let app = axum::Router::new().route(
        "/v1/runs/{run}/steps/{step}/results",
        axum::routing::post(
            move |axum::extract::Path((_run, step)): axum::extract::Path<(String, String)>,
                  axum::Json(body): axum::Json<serde_json::Value>| {
                let rec = rec.clone();
                async move {
                    rec.lock().await.push((step, body));
                    axum::http::StatusCode::ACCEPTED
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, received)
}

/// The `image` result the build Step `step` posted to [`results_listener`],
/// waiting up to a minute for it.
async fn image_result(
    received: &tokio::sync::Mutex<Vec<(String, serde_json::Value)>>,
    step: &str,
) -> serde_json::Value {
    for _ in 0..60 {
        let image = received
            .lock()
            .await
            .iter()
            .filter(|(s, _)| s == step)
            .find_map(|(_, body)| body.get("image").cloned());
        if let Some(image) = image {
            return image;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("the build Step {step} published no image result");
}

/// The running fence of the build library's Step `image/<id>` in `run`.
fn build_library_step_run(run: &str, id: &str, needs: Vec<StepId>) -> StepRun {
    library_step_run(run, &format!("image/{id}"), needs)
}

/// The running fence of the Step `step` (its full id) in `run`.
fn library_step_run(run: &str, step: &str, needs: Vec<StepId>) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId(run.to_string()),
        step: StepId(step.to_string()),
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
        needs,
        gate_kind: None,
    }
}

/// The build library's Step `image/<id>` from `ir`, rendered as the
/// scheduler renders it at launch (no results of its needs), with the
/// workspace `inputs`.
fn build_library_spec(ir: &scarab_pipeline::PipelineIr, id: &str, inputs: Vec<String>) -> StepSpec {
    build_library_spec_with(ir, id, inputs, &Default::default())
}

/// [`build_library_spec`], rendered with `results` as its needs' results.
fn build_library_spec_with(
    ir: &scarab_pipeline::PipelineIr,
    id: &str,
    inputs: Vec<String>,
    results: &scarab_pipeline::Results,
) -> StepSpec {
    library_spec_with(ir, &format!("image/{id}"), inputs, results)
}

/// The library Step `step` (its full id) from `ir`, rendered as the
/// scheduler renders it at launch with `results` as its needs' results and
/// the workspace `inputs`, and admitted as Run creation admits it.
fn library_spec_with(
    ir: &scarab_pipeline::PipelineIr,
    step: &str,
    inputs: Vec<String>,
    results: &scarab_pipeline::Results,
) -> StepSpec {
    let s = ir
        .steps
        .iter()
        .find(|s| s.id == step)
        .expect("the library's Step");
    let rendered = scarab_pipeline::render(
        scarab_pipeline::Templates {
            image: &s.image,
            command: &s.command,
            env: &s.env,
        },
        s.scope.as_ref(),
        &s.matrix_values,
        scarab_pipeline::Facts::Launch {
            params: &Default::default(),
            declared: &[],
            results,
            statuses: &Default::default(),
            event: &Default::default(),
        },
    )
    .expect("the build library's Step renders");
    // What the server's launch decorator adds for a sandboxed or
    // registry_auth Step: this is not a fork pull request's build, so
    // it is pushed.
    let mut env = rendered.env;
    env.push((
        scarab_pipeline::FORK_PR_ENV.to_string(),
        "false".to_string(),
    ));
    StepSpec {
        image: rendered.image,
        command: rendered.command,
        env,
        secrets: s.secrets.clone(),
        secret_inputs: vec![],
        // As Run creation admits it: `run_as_user: 0` is root, a non-zero
        // uid rides as itself (git-bug 1a20384).
        run_as_root: s.security.as_ref().is_some_and(|sec| sec.runs_as_root()),
        run_as_user: s.security.as_ref().and_then(|sec| sec.non_root_uid()),
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: Some(600),
        workspace_inputs: inputs,
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: s.sandbox().map(|sandbox| scarab_engine::SandboxConfig {
            sandbox,
            org: "acme".into(),
            library: "ab".repeat(32),
        }),
        // The local test registry takes pushes with no credential:
        // nothing resolves, so nothing is mounted.
        registry_auth: s
            .registry_auth
            .asks()
            .then(|| scarab_engine::RegistryAuthConfig {
                owner: "acme".into(),
                name: "app".into(),
                ..Default::default()
            }),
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

/// LIVE `lib:scarab-ci::image::build` (ADR-0018, amendment of
/// 2026-11-12) with the default `platforms`, `native`: the library's two
/// Steps, compiled from the build library and rendered as the scheduler
/// renders them. The build Step `image/build[arch=native]` runs in the
/// `rootless-buildkit` sandbox with no registry credential and writes a
/// trivial image, built from a CAS-materialized workspace, as an OCI layout
/// into its workspace; the push Step reads that workspace and, with the
/// pinned crane, pushes the layout by digest to a local in-cluster
/// registry, tags it `live`, and tags it `live2` (`extra_tags`). Results
/// are collected (the real results sidecar, posting to a stub listener on
/// the host), so the build Step's `image` result is BuildKit's own metadata
/// file extended by the script, and the push Step is rendered with it: its
/// digest check meets a real BuildKit layout (git-bug 23a29ab). The same
/// push rendered with another digest is refused (exit 2). A verification
/// Step, in the crane image, finds one image under `live` (not an index)
/// with the built digest, and `live2` on the same digest. This proves what
/// the unit tests run with host tools: `sha256sum` and the metadata
/// rewrite in the BuildKit image, `realpath` and `find` in crane's busybox,
/// and `crane push <dir> <repo>@<digest>` (issue #218). Needs a registry
/// Service in the cluster (SCARAB_TEST_REGISTRY, e.g.
/// `registry.default.svc.cluster.local:5000`, plain HTTP, hence the
/// library's `insecure_push` input), SCARAB_TEST_SIDECAR_IMAGE and
/// SCARAB_TEST_HOST_IP. `#[ignore]`d + SCARAB_TEST_KUBE gated.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn the_build_library_builds_and_pushes_to_a_local_registry() {
    let ns = enter_tier();
    let registry = tier_var("SCARAB_TEST_REGISTRY");
    let sidecar_image = tier_var("SCARAB_TEST_SIDECAR_IMAGE");
    let host_ip = tier_var("SCARAB_TEST_HOST_IP");
    // The build step inherits its context as a workspace input, so the fetcher
    // provisions it (ADR-0061 s3-feed).
    let ws = workspace_fixture();
    let run_id = unique_run("run-build");
    let (port, received) = results_listener().await;

    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client)
        // The kind node starts no Pod with `hostUsers: false` until e2e.sh
        // has mounted a clean sysfs on it (git-bug dfa1b5f), and the stack
        // runs builds without the process sandbox: so does this case.
        .with_buildkit_process_sandbox(false)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone())
        .with_results_egress(scarab_executor_k8s::ResultsEgress {
            base_url: format!("http://{host_ip}:{port}"),
            token_secret: b"live-build-results-secret".to_vec(),
            sidecar_image,
        });

    // The build context: a trivial Dockerfile, ingested as the upstream
    // (checkout) workspace — through the SERVICE, so the fetcher can read it
    // back. Through the DEPOT CLIENT, not the tiered handle: `TieredCas::ingest`
    // refuses by design (ADR-0064 — drains write warm, then flush), and warm is
    // all a fetcher's read needs.
    use scarab_storage::Cas as _;
    let ctx = tempfile::tempdir().expect("context dir");
    std::fs::write(
        ctx.path().join("Dockerfile"),
        "FROM busybox\nRUN echo scarab-built > /built.txt\n",
    )
    .unwrap();
    let root = ws
        .depot
        .ingest(ctx.path().to_str().unwrap())
        .await
        .expect("ingest context")
        .root
        .0;

    let repo = format!("{registry}/scarab-test");
    let image = format!("{repo}:live");
    let ir = build_library_ir(&format!(
        "image: {image}\n      push: true\n      insecure_push: true\n      extra_tags: live2\n"
    ));
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [NATIVE_BUILD, "image/push"]);
    let none = scarab_pipeline::Results::default();

    let build = library_step_run(&run_id, NATIVE_BUILD, vec![StepId("checkout".into())]);
    let build_spec = library_spec_with(&ir, NATIVE_BUILD, vec![root], &none);
    assert_eq!(env_of(&build_spec, "SCARAB_BUILD_PLATFORM"), "native");
    let h = exec
        .launch(&build, &build_spec)
        .await
        .expect("launch build");
    let terminal = poll_to_terminal(&exec, &h, 300).await;
    assert_eq!(terminal, Some(ExecState::Succeeded), "build step succeeds");
    // The layout reaches the push Step through the build Step's workspace.
    let built = exec
        .output(&h)
        .await
        .expect("output")
        .expect("the build Step published its workspace");
    // The build Step's `image` result: what buildctl wrote with
    // --metadata-file.
    let metadata = image_result(&received, NATIVE_BUILD).await;
    let digest = metadata["containerimage.digest"]
        .as_str()
        .unwrap_or_else(|| panic!("no containerimage.digest in {metadata}"))
        .to_string();
    assert!(digest.starts_with("sha256:"), "{digest}");
    // Issue #218: the script extends BuildKit's metadata in the BuildKit
    // image itself (its `sha256sum` hashes the Step id): `digest` copies
    // `containerimage.digest`, and `layout` names the keyed layout path.
    assert_eq!(metadata["digest"], digest.as_str(), "{metadata}");
    let layout = format!(
        "/workspace/.scarab-build/{}/oci",
        &scarab_storage::sha256_hex(NATIVE_BUILD.as_bytes())[..32]
    );
    assert_eq!(metadata["layout"], layout.as_str(), "{metadata}");
    let reported = |image: serde_json::Value| -> scarab_pipeline::Results {
        std::collections::BTreeMap::from([(
            NATIVE_BUILD.to_string(),
            std::collections::BTreeMap::from([("image".to_string(), image)]),
        )])
    };
    let push_spec = |image: serde_json::Value| {
        library_spec_with(&ir, "image/push", vec![built.clone()], &reported(image))
    };
    let real = push_spec(metadata.clone());
    assert_eq!(
        env_of(&real, "SCARAB_PUSH_LAYOUTS"),
        format!("{layout} {digest}")
    );
    assert_eq!(env_of(&real, "SCARAB_PUSH_LAYOUT_COUNT"), "1");
    assert_eq!(env_of(&real, "SCARAB_PUSH"), "true");

    let push = library_step_run(&run_id, "image/push", vec![StepId(NATIVE_BUILD.into())]);
    let ph = exec.launch(&push, &real).await.expect("launch push");
    let (terminal, log) = terminal_with_log(&exec, &ns, &ph, 300).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "push step succeeds: BuildKit's layout holds the digest BuildKit reported\n{log}"
    );

    // The same layout, with the build Step said to have built another
    // image: refused before crane runs. The push Step's line is rendered
    // from the result's `digest`.
    let mut other = metadata.clone();
    let zero = serde_json::Value::String(format!("sha256:{}", "0".repeat(64)));
    other["digest"] = zero.clone();
    other["containerimage.digest"] = zero;
    let wrong = StepRun {
        run: RunId(unique_run("run-build-wrong")),
        ..push.clone()
    };
    let wh = exec
        .launch(&wrong, &push_spec(other))
        .await
        .expect("launch push with another digest");
    match poll_to_terminal(&exec, &wh, 300).await {
        Some(ExecState::Failed { exit_code, .. }) => assert_eq!(
            exit_code,
            Some(2),
            "a digest other than the layout's is refused (exit 2)"
        ),
        other => panic!("push with another digest: expected Failed(2), got {other:?}"),
    }

    // The registry, read from inside the cluster in the same crane image:
    // one image (not an index) under `live`, with the built digest, and the
    // extra tag on the same digest.
    let verify = StepSpec {
        command: vec![
            "/busybox/sh".into(),
            "-c".into(),
            format!(
                "set -eu; m=$(crane manifest --insecure {image}); echo \"$m\"; \
                 if echo \"$m\" | grep -q '\"manifests\"'; then echo 'an index'; exit 1; fi; \
                 echo \"$m\" | grep -q '\"config\"'; \
                 [ \"$(crane digest --insecure {image})\" = '{digest}' ]; \
                 [ \"$(crane digest --insecure {repo}:live2)\" = '{digest}' ]"
            ),
        ],
        env: vec![],
        workspace_inputs: vec![],
        registry_auth: None,
        ..real.clone()
    };
    let vh = exec
        .launch(&library_step_run(&run_id, "verify", vec![]), &verify)
        .await
        .expect("launch verify");
    assert_eq!(
        poll_to_terminal(&exec, &vh, 120).await,
        Some(ExecState::Succeeded),
        "the registry holds the image under its tag and the extra tag"
    );

    for handle in [&vh, &wh, &ph, &h] {
        exec.cancel(handle).await.expect("cleanup");
    }
}

/// LIVE `lib:scarab-ci::image::build` with `platforms` naming one
/// platform, the node's (`linux/<Node .status.nodeInfo .architecture>`):
/// compiled as Run creation stores it, the one build Step
/// `image/build[arch=linux/<arch>]` builds in the sandbox with `--opt
/// platform=` on real BuildKit, after its script reads busybox's `uname -m`
/// and finds the node of that architecture; its `image` result (posted by
/// the real results sidecar) feeds the push Step's `SCARAB_PUSH_LAYOUTS`
/// template, a `map` over the build Steps joined with Scarab's `join`,
/// rendered here as the scheduler renders it, with count 1. One listed
/// platform is one image: the push Step pushes it by digest and tags it
/// `live`, with no index and no arch tag, and a verification Step finds
/// the image of that architecture under `live` and no `live-<arch>` tag.
/// The kind node has one architecture, so a build of two platforms cannot
/// run here; the index path runs live in
/// [`the_build_library_push_step_joins_two_architectures_in_a_local_registry`].
/// Needs SCARAB_TEST_REGISTRY, SCARAB_TEST_SIDECAR_IMAGE and
/// SCARAB_TEST_HOST_IP, as the build library's case does. `#[ignore]`d +
/// SCARAB_TEST_KUBE gated.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn the_build_library_builds_one_listed_platform_and_pushes_one_image() {
    let ns = enter_tier();
    let registry = tier_var("SCARAB_TEST_REGISTRY");
    let sidecar_image = tier_var("SCARAB_TEST_SIDECAR_IMAGE");
    let host_ip = tier_var("SCARAB_TEST_HOST_IP");
    let ws = workspace_fixture();
    let run_id = unique_run("run-one-platform");
    let (port, received) = results_listener().await;

    let client = kube_client().await;
    // The platform is the node's: a one-architecture cluster builds one.
    let nodes: kube::Api<k8s_openapi::api::core::v1::Node> = kube::Api::all(client.clone());
    let arch = nodes
        .list(&Default::default())
        .await
        .expect("list nodes")
        .items
        .into_iter()
        .find_map(|n| n.status?.node_info.map(|i| i.architecture))
        .expect("a node's architecture");
    let platform = format!("linux/{arch}");
    let exec = K8sExecutor::with_client(ns.clone(), client)
        // The kind node starts no Pod with `hostUsers: false` until e2e.sh
        // has mounted a clean sysfs on it (git-bug dfa1b5f), and the stack
        // runs builds without the process sandbox: so does this case.
        .with_buildkit_process_sandbox(false)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone())
        .with_results_egress(scarab_executor_k8s::ResultsEgress {
            base_url: format!("http://{host_ip}:{port}"),
            token_secret: b"live-one-platform-results-secret".to_vec(),
            sidecar_image,
        });

    use scarab_storage::Cas as _;
    let ctx = tempfile::tempdir().expect("context dir");
    std::fs::write(
        ctx.path().join("Dockerfile"),
        "FROM busybox\nRUN echo scarab-one-platform > /built.txt\n",
    )
    .unwrap();
    let root = ws
        .depot
        .ingest(ctx.path().to_str().unwrap())
        .await
        .expect("ingest context")
        .root
        .0;

    let repo = format!("{registry}/scarab-one-platform");
    let target = format!("{repo}:live");
    let ir = build_library_ir(&format!(
        "image: \"{target}\"\n      platforms: \"{platform}\"\n      push: true\n      insecure_push: true\n"
    ));
    let build_id = format!("image/build[arch={platform}]");
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [build_id.as_str(), "image/push"]);
    let none = scarab_pipeline::Results::default();

    let build = library_step_run(&run_id, &build_id, vec![StepId("checkout".into())]);
    let build_spec = library_spec_with(&ir, &build_id, vec![root], &none);
    assert_eq!(env_of(&build_spec, "SCARAB_BUILD_PLATFORM"), platform);
    let h = exec
        .launch(&build, &build_spec)
        .await
        .expect("launch the build Step");
    assert_eq!(
        poll_to_terminal(&exec, &h, 300).await,
        Some(ExecState::Succeeded),
        "the build Step succeeds on a node of its architecture"
    );
    let built = exec
        .output(&h)
        .await
        .expect("output")
        .expect("the build Step published its workspace");
    let image = image_result(&received, &build_id).await;
    let digest = image["digest"]
        .as_str()
        .unwrap_or_else(|| panic!("no digest in {image}"))
        .to_string();
    let layout = format!(
        "/workspace/.scarab-build/{}/oci",
        &scarab_storage::sha256_hex(build_id.as_bytes())[..32]
    );
    assert_eq!(image["layout"], layout.as_str(), "{image}");

    let results: scarab_pipeline::Results = std::collections::BTreeMap::from([(
        build_id.clone(),
        std::collections::BTreeMap::from([("image".to_string(), image.clone())]),
    )]);
    let push = library_spec_with(&ir, "image/push", vec![built], &results);
    assert_eq!(
        env_of(&push, "SCARAB_PUSH_LAYOUTS"),
        format!("{layout} {digest}")
    );
    assert_eq!(env_of(&push, "SCARAB_PUSH_LAYOUT_COUNT"), "1");
    let ph = exec
        .launch(
            &library_step_run(&run_id, "image/push", vec![StepId(build_id.clone())]),
            &push,
        )
        .await
        .expect("launch push");
    let (terminal, log) = terminal_with_log(&exec, &ns, &ph, 300).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "the push Step pushes the one image\n{log}"
    );

    let verify = StepSpec {
        command: vec![
            "/busybox/sh".into(),
            "-c".into(),
            format!(
                "set -eu; m=$(crane manifest --insecure {target}); echo \"$m\"; \
                 if echo \"$m\" | grep -q '\"manifests\"'; then echo 'an index'; exit 1; fi; \
                 [ \"$(crane digest --insecure {target})\" = '{digest}' ]; \
                 crane config --insecure {target} | grep -q '\"architecture\":\"{arch}\"'; \
                 if crane digest --insecure {repo}:live-{arch}; then echo 'an arch tag'; exit 1; fi"
            ),
        ],
        env: vec![],
        workspace_inputs: vec![],
        registry_auth: None,
        ..push.clone()
    };
    let vh = exec
        .launch(&library_step_run(&run_id, "verify", vec![]), &verify)
        .await
        .expect("launch verify");
    assert_eq!(
        poll_to_terminal(&exec, &vh, 120).await,
        Some(ExecState::Succeeded),
        "the registry holds one image of the platform under its tag, and no arch tag"
    );

    for handle in [&vh, &ph, &h] {
        exec.cancel(handle).await.expect("cleanup");
    }
}

// Attack: a commit holds a symlink (`escape -> /etc`, or relative, `up -> ../../etc`) and the Pipeline names it as the build context, so BuildKit would send files from outside the workspace (the build Pod's own filesystem, a credential mount) as the context. The unit tests run the guard with the host's `/bin/sh` and `realpath`; this runs it in the build image itself (busybox in moby/buildkit:rootless). Safe outcome: the build Step exits 2 before buildctl runs.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn the_build_library_refuses_a_committed_symlink_context_out_of_the_workspace() {
    let ns = enter_tier();
    let ws = workspace_fixture();
    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns, client)
        // The kind node starts no Pod with `hostUsers: false` until e2e.sh
        // has mounted a clean sysfs on it (git-bug dfa1b5f), and the stack
        // runs builds without the process sandbox: so does this case.
        .with_buildkit_process_sandbox(false)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    // The checkout: a Dockerfile, and symlinks that leave the workspace,
    // recorded as symlinks and recreated as symlinks in the build Pod.
    use scarab_storage::Cas as _;
    let ctx = tempfile::tempdir().expect("context dir");
    std::fs::write(ctx.path().join("Dockerfile"), "FROM busybox\n").unwrap();
    std::os::unix::fs::symlink("/etc", ctx.path().join("escape")).unwrap();
    std::os::unix::fs::symlink("../../etc", ctx.path().join("up")).unwrap();
    let root = ws
        .depot
        .ingest(ctx.path().to_str().unwrap())
        .await
        .expect("ingest context")
        .root
        .0;

    let build_id = NATIVE_BUILD.trim_start_matches("image/");
    for context in ["escape", "up"] {
        let run_id = unique_run("run-build-guard");
        let ir = build_library_ir(&format!(
            "image: registry.example/scarab-test:guard\n      context: {context}\n"
        ));
        let build = build_library_step_run(&run_id, build_id, vec![StepId("checkout".into())]);
        let h = exec
            .launch(
                &build,
                &build_library_spec(&ir, build_id, vec![root.clone()]),
            )
            .await
            .expect("launch build");
        match poll_to_terminal(&exec, &h, 300).await {
            Some(ExecState::Failed { exit_code, .. }) => assert_eq!(
                exit_code,
                Some(2),
                "context {context}: the guard refuses it (exit 2) before buildctl runs"
            ),
            other => panic!("context {context}: expected Failed(2), got {other:?}"),
        }
        exec.cancel(&h).await.expect("cleanup build");
    }
}

/// The build library as an org's own copy that gives its build Step two
/// secrets and passes each to BuildKit as a build secret, under its name in
/// lower case.
fn build_library_with_secrets() -> String {
    let mut library = BUILD_LIBRARY.to_string();
    for (at, added) in [
        // The library's own list names every secret its Steps read.
        (
            "\n  build_sandbox: { reason: \"Runs BuildKit to build the Dockerfile\" }\n",
            "  secrets:\n    - { name: BUILD_TOKEN, reason: \"The Dockerfile reads it\" }\n    \
             - { name: OTHER_TOKEN, reason: \"The Dockerfile must not find it\" }\n",
        ),
        (
            "\n    security: { sandbox: rootless-buildkit }\n",
            "    secrets: [BUILD_TOKEN, OTHER_TOKEN]\n",
        ),
        (
            "\n        case \"${SCARAB_BUILD_CACHE-none}\" in\n",
            r#"        for pair in BUILD_TOKEN:build_token OTHER_TOKEN:other_token; do
          file=${SCARAB_SECRETS:-/scarab/secrets}/${pair%%:*}
          if [ -f "$file" ]; then
            set -- "$@" --secret "id=${pair#*:},src=$file"
          elif [ "$fork" = false ]; then
            fail "secret ${pair%%:*} was not given to this step"
          fi
        done
"#,
        ),
    ] {
        assert_eq!(library.matches(at).count(), 1, "{at}");
        library = library.replace(at, &format!("\n{added}{}", &at[1..]));
    }
    library
}

/// LIVE build secrets (git-bug 3cd6b6d): a build Step with two secrets, in
/// a Pod made for BuildKit's process sandbox. The Dockerfile's `RUN` mounts
/// one of them, checks its digest, and finds no other secret: not beside the
/// one it mounted, nor in the command line, environment or root directory of
/// any process under `/proc`, where it sees no buildkitd, rootlesskit or
/// buildctl either. Then a Step that reads the build Step's workspace finds
/// neither value in any blob of the image: its layers (uncompressed), its
/// config, which holds the history, and its manifest. The same scan finds a
/// text the `RUN` wrote to a file, so it does read the layers.
///
/// It needs a node that starts a Pod with `hostUsers: false`. `just test
/// e2e` prepares the kind node for that (deploy/kind/e2e.sh).
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_dockerfile_reads_a_mounted_build_secret_and_no_other() {
    let ns = enter_tier();
    let ws = workspace_fixture();
    let run_id = unique_run("run-build-secret");
    let exec = K8sExecutor::with_client(ns.clone(), kube_client().await)
        .with_buildkit_process_sandbox(true)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone());

    // Neither text below holds a value: the Dockerfile's commands are in the
    // image's history and in the RUN's own /proc entry. The pattern matches
    // both values and does not match itself.
    let (build_token, other_token) = ("sekret-build-token-live", "sekret-other-token-live");
    let values = "sekret-[a-z]+-token-live";
    let dockerfile = r#"FROM busybox
RUN --mount=type=secret,id=build_token set -eu; \
  test "$(sha256sum < /run/secrets/build_token | cut -d' ' -f1)" = DIGEST; \
  test "$(ls /run/secrets)" = build_token; \
  for p in /proc/[0-9]*; do \
    if cat $p/cmdline $p/environ 2>/dev/null | tr '\0' '\n' | grep -E 'VALUES|[b]uildkitd|[r]ootlesskit|[b]uildctl'; then \
      echo "$p is outside this RUN"; exit 1; \
    fi; \
    test ! -e $p/root/scarab; \
  done; \
  printf 'layer-%s' marker > /proof.txt
"#
    .replace("DIGEST", &scarab_storage::sha256_hex(build_token.as_bytes()))
    .replace("VALUES", values);

    use scarab_storage::Cas as _;
    let ctx = tempfile::tempdir().expect("context dir");
    std::fs::write(ctx.path().join("Dockerfile"), dockerfile).unwrap();
    let root = ws
        .depot
        .ingest(ctx.path().to_str().unwrap())
        .await
        .expect("ingest context")
        .root
        .0;

    // `push: true` writes the image to the workspace; nothing is pushed.
    let ir = library_ir(
        &build_library_with_secrets(),
        "image: registry.example/scarab-test:secret\n      push: true\n",
    );
    let spec = StepSpec {
        resolved_secrets: scarab_engine::ResolvedSecrets(vec![
            ("BUILD_TOKEN".into(), build_token.into()),
            ("OTHER_TOKEN".into(), other_token.into()),
        ]),
        ..library_spec_with(&ir, NATIVE_BUILD, vec![root], &Default::default())
    };
    let build = library_step_run(&run_id, NATIVE_BUILD, vec![StepId("checkout".into())]);
    let h = exec.launch(&build, &spec).await.expect("launch build");
    let (terminal, log) = terminal_with_log(&exec, &ns, &h, 300).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "the RUN reads the secret it mounts and finds no other\n{log}"
    );
    let built = exec
        .output(&h)
        .await
        .expect("output")
        .expect("the build Step published its workspace");

    // `tr`: busybox grep reads a line only up to its first NUL. The first
    // `grep` proves the pattern can match in this busybox: with a typo in it
    // every blob would look clean.
    let scan = StepSpec {
        workspace_inputs: vec![built],
        ..busybox_spec(
            &format!(
                "set -eu; marked=0; \
                 echo sekret-x-token-live | grep -qE '{values}'; \
                 for f in /workspace/{}/blobs/sha256/*; do \
                   {{ gunzip < \"$f\" 2>/dev/null || cat \"$f\"; }} | tr '\\0' '\\n' > /tmp/blob; \
                   if grep -E '{values}' /tmp/blob; then echo \"$f holds a secret\"; exit 1; fi; \
                   if grep -q layer-marker /tmp/blob; then marked=$((marked+1)); fi; \
                 done; \
                 test \"$marked\" = 1",
                layout_rel(NATIVE_BUILD)
            ),
            true,
        )
    };
    let sh = exec
        .launch(&library_step_run(&run_id, "scan", vec![]), &scan)
        .await
        .expect("launch scan");
    let (terminal, log) = terminal_with_log(&exec, &ns, &sh, 120).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "no blob of the image holds a secret value\n{log}"
    );

    for handle in [&sh, &h] {
        exec.cancel(handle).await.expect("cleanup");
    }
}

/// An OCI image layout holding one image of `arch` with one empty layer,
/// written under `dir`, and its manifest's digest. `label` makes a second
/// image of the same platform with another digest.
fn single_arch_layout(dir: &std::path::Path, arch: &str, label: Option<&str>) -> String {
    let blobs = dir.join("blobs/sha256");
    std::fs::create_dir_all(&blobs).unwrap();
    let put = |bytes: &[u8]| {
        let hex = scarab_storage::sha256_hex(bytes);
        std::fs::write(blobs.join(&hex), bytes).unwrap();
        (format!("sha256:{hex}"), bytes.len())
    };
    // An empty tar archive: two zero blocks.
    let (layer, layer_size) = put(&[0u8; 1024]);
    // The config and manifest are indented one key per line, as Go's
    // `json.MarshalIndent` writes them, so the push Step's checks read
    // that form in the real crane image's busybox.
    let mut config = serde_json::json!({
        "architecture": arch,
        "os": "linux",
        "rootfs": { "type": "layers", "diff_ids": [layer] },
    });
    if let Some(l) = label {
        config["config"] = serde_json::json!({ "Labels": { "scarab.test": l } });
    }
    let (config, config_size) = put(serde_json::to_string_pretty(&config).unwrap().as_bytes());
    let manifest = serde_json::to_string_pretty(&serde_json::json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {
            "mediaType": "application/vnd.oci.image.config.v1+json",
            "digest": config,
            "size": config_size,
        },
        "layers": [{
            "mediaType": "application/vnd.oci.image.layer.v1.tar",
            "digest": layer,
            "size": layer_size,
        }],
    }))
    .unwrap();
    let (manifest, manifest_size) = put(manifest.as_bytes());
    std::fs::write(dir.join("oci-layout"), r#"{"imageLayoutVersion":"1.0.0"}"#).unwrap();
    std::fs::write(
        dir.join("index.json"),
        format!(
            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json","manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"{manifest}","size":{manifest_size}}}]}}"#
        ),
    )
    .unwrap();
    manifest
}

/// Where the build Step `step` writes its layout, relative to the
/// workspace: `.scarab-build/<key>/oci`, the key the first 32 hex
/// characters of the SHA-256 of the Step's id.
fn layout_rel(step: &str) -> String {
    format!(
        ".scarab-build/{}/oci",
        &scarab_storage::sha256_hex(step.as_bytes())[..32]
    )
}

/// A workspace holding, for each build Step in `builds`, a layout of the
/// architecture (and label, see [`single_arch_layout`]) at the same place
/// in `archs`, at the path that Step writes it; ingested through the Depot
/// as the build Steps' output would be. Returns its root, the build Steps'
/// `image` results naming each layout and digest, and the digests.
async fn layouts_workspace(
    ws: &WorkspaceFixture,
    builds: [&str; 2],
    archs: [(&str, Option<&str>); 2],
) -> (String, scarab_pipeline::Results, Vec<String>) {
    use scarab_storage::Cas as _;
    let dir = tempfile::tempdir().expect("layouts dir");
    let mut results = scarab_pipeline::Results::default();
    let mut digests = vec![];
    for (step, (arch, label)) in builds.into_iter().zip(archs) {
        let digest = single_arch_layout(&dir.path().join(layout_rel(step)), arch, label);
        results.insert(
            step.to_string(),
            std::collections::BTreeMap::from([(
                "image".to_string(),
                serde_json::json!({
                    "containerimage.digest": digest,
                    "digest": digest,
                    "layout": format!("/workspace/{}", layout_rel(step)),
                }),
            )]),
        );
        digests.push(digest);
    }
    let root = ws
        .depot
        .ingest(dir.path().to_str().unwrap())
        .await
        .expect("ingest layouts")
        .root
        .0;
    (root, results, digests)
}

/// LIVE: the push Step of `lib:scarab-ci::image::build` with two
/// `platforms`, linux/amd64 and linux/arm64, joins two layouts into an
/// index with the pinned crane in a local in-cluster registry. The kind
/// node has one architecture, so BuildKit cannot build both here: the
/// layouts are written on the host (one image each, its config naming
/// its architecture) at the paths the two build Steps would write them,
/// `.scarab-build/<key>/oci` with each key from the Step's compiled id,
/// and reach the push Step as its workspace input. The push Step is
/// rendered as the scheduler renders it with each build Step's `image`
/// result naming its layout and digest, and pushes both images by digest,
/// joins them under `live`, tags them `live-amd64` and `live-arm64`, and
/// tags the index `live2`; a verification Step reads the registry back.
/// Given an amd64 layout for both build Steps it is refused (exit 2) in the
/// real image's busybox: an index holds one image per platform. The push
/// Step checks each layout against its build's result, so it runs with the
/// results egress, as Scarab runs it, and its own `push` result names the
/// index the verification reads. Needs SCARAB_TEST_REGISTRY,
/// SCARAB_TEST_SIDECAR_IMAGE and SCARAB_TEST_HOST_IP, as the build
/// library's case does. `#[ignore]`d + SCARAB_TEST_KUBE gated.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn the_build_library_push_step_joins_two_architectures_in_a_local_registry() {
    let ns = enter_tier();
    let registry = tier_var("SCARAB_TEST_REGISTRY");
    let sidecar_image = tier_var("SCARAB_TEST_SIDECAR_IMAGE");
    let host_ip = tier_var("SCARAB_TEST_HOST_IP");
    let ws = workspace_fixture();
    // The push Step checks each layout against its build's result, and
    // refuses (exit 2) when Scarab collects no results: /scarab/results
    // exists only with the results egress.
    let (port, received) = results_listener().await;
    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client)
        // The kind node starts no Pod with `hostUsers: false` until e2e.sh
        // has mounted a clean sysfs on it (git-bug dfa1b5f), and the stack
        // runs builds without the process sandbox: so does this case.
        .with_buildkit_process_sandbox(false)
        .with_workspace_cas(ws.cas.clone())
        .with_workspace_depot(ws.depot.clone())
        .with_workspace_service(ws.fetch.clone())
        .with_results_egress(scarab_executor_k8s::ResultsEgress {
            base_url: format!("http://{host_ip}:{port}"),
            token_secret: b"live-index-results-secret".to_vec(),
            sidecar_image,
        });

    let repo = format!("{registry}/scarab-index");
    let target = format!("{repo}:live");
    let ir = build_library_ir(&format!(
        "image: \"{target}\"\n      platforms: \"linux/amd64,linux/arm64\"\n      push: true\n      insecure_push: true\n      extra_tags: live2\n"
    ));
    let (amd64_id, arm64_id) = (
        "image/build[arch=linux/amd64]",
        "image/build[arch=linux/arm64]",
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, [amd64_id, arm64_id, "image/push"]);
    let builds = [amd64_id, arm64_id];
    let needs = vec![StepId(amd64_id.into()), StepId(arm64_id.into())];
    let (root, results, digests) =
        layouts_workspace(&ws, builds, [("amd64", None), ("arm64", None)]).await;
    let (amd64, arm64) = (&digests[0], &digests[1]);
    let push = library_spec_with(&ir, "image/push", vec![root], &results);
    assert_eq!(
        env_of(&push, "SCARAB_PUSH_LAYOUTS"),
        format!(
            "/workspace/{} {amd64}\n/workspace/{} {arm64}",
            layout_rel(amd64_id),
            layout_rel(arm64_id)
        )
    );
    assert_eq!(env_of(&push, "SCARAB_PUSH_LAYOUT_COUNT"), "2");
    let run_id = unique_run("run-index");
    let ph = exec
        .launch(
            &library_step_run(&run_id, "image/push", needs.clone()),
            &push,
        )
        .await
        .expect("launch push");
    let (terminal, log) = terminal_with_log(&exec, &ns, &ph, 300).await;
    assert_eq!(
        terminal,
        Some(ExecState::Succeeded),
        "the push Step joins amd64 and arm64\n{log}"
    );
    // Its `push` result names the index, which the verification reads back.
    let mut pushed = None;
    for _ in 0..60 {
        pushed = received
            .lock()
            .await
            .iter()
            .filter(|(s, _)| s == "image/push")
            .find_map(|(_, body)| body.get("push").cloned());
        if pushed.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let pushed = pushed.expect("the push Step published its push result");
    let index = pushed["digest"].as_str().expect("a digest").to_string();
    assert_eq!(
        pushed["ref"],
        format!("{repo}@{index}").as_str(),
        "{pushed}"
    );

    // The verification Step runs in the same image, as the same user, as
    // the push Step, with no registry credential.
    let verify = StepSpec {
        command: vec![
            "/busybox/sh".into(),
            "-c".into(),
            format!(
                "set -eu; m=$(crane manifest --insecure {target}); echo \"$m\"; \
                 echo \"$m\" | grep -q '\"manifests\"'; \
                 echo \"$m\" | grep -q '{amd64}'; echo \"$m\" | grep -q '{arm64}'; \
                 echo \"$m\" | grep -q '\"architecture\":\"arm64\"'; \
                 [ \"$(crane digest --insecure {repo}:live-amd64)\" = '{amd64}' ]; \
                 [ \"$(crane digest --insecure {repo}:live-arm64)\" = '{arm64}' ]; \
                 [ \"$(crane digest --insecure {target})\" = '{index}' ]; \
                 [ \"$(crane digest --insecure {repo}:live2)\" = '{index}' ]"
            ),
        ],
        env: vec![],
        workspace_inputs: vec![],
        registry_auth: None,
        ..push.clone()
    };
    let vh = exec
        .launch(&library_step_run(&run_id, "verify", vec![]), &verify)
        .await
        .expect("launch verify");
    assert_eq!(
        poll_to_terminal(&exec, &vh, 120).await,
        Some(ExecState::Succeeded),
        "the registry holds an index of the two images, their arch tags and the extra tag"
    );

    // Two images of one platform: refused before any registry write.
    let (root, results, _) =
        layouts_workspace(&ws, builds, [("amd64", None), ("amd64", Some("b"))]).await;
    let same = library_spec_with(&ir, "image/push", vec![root], &results);
    let sh = exec
        .launch(
            &library_step_run(&unique_run("run-index-same"), "image/push", needs),
            &same,
        )
        .await
        .expect("launch push of one platform twice");
    let (terminal, log) = terminal_with_log(&exec, &ns, &sh, 300).await;
    match terminal {
        Some(ExecState::Failed { exit_code, .. }) => {
            assert_eq!(exit_code, Some(2), "{log}");
            assert!(
                log.contains("an index holds one image per platform"),
                "two amd64 images are refused for their platform\n{log}"
            );
        }
        other => panic!("two amd64 images: expected Failed(2), got {other:?}\n{log}"),
    }

    for handle in [&sh, &vh, &ph] {
        exec.cancel(handle).await.expect("cleanup");
    }
}
