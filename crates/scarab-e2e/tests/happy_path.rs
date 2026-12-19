//! Scenario 1 — **happy path through the `scarab` CLI binary.**
//!
//! Dispatch a one-step busybox pipeline (`scarab run <org>/<repo> <pipeline>`)
//! against a seeded repo, watch the run execute on the kind cluster to
//! `succeeded`, and assert the logs came back. This covers the one wired CLI
//! command end-to-end: CLI → dispatch API → forge read-at-ref → compile →
//! admission → k8s Pod → log pipeline.
//!
//! Seeding mirrors production shape (ADR-0046): a `ForgeConnection` (kind
//! Forgejo) + repo binding in the stack's registry, its credential at the
//! reserved `_forge` secret scope, and the connection's `base_url` pointing at
//! a tiny in-test fake Forgejo that serves the pipeline YAML at a pinned SHA.

mod support;

use std::time::Duration;

use support::fixture_forge::fixture_repo;
use support::*;

// busybox runs as root, so the step takes the self-service `run_as_root`
// grant (ADR-0039) — the hardened baseline's `runAsNonRoot` rejects the image
// otherwise (CreateContainerConfigError on the cluster).
const PIPELINE_YAML: &str = r#"
on:
  manual: {}
steps:
  - id: hello
    image: busybox:latest
    security:
      run_as_root: true
    command: ["sh", "-c", "echo hello from scarab e2e"]
"#;

#[tokio::test(flavor = "multi_thread")]
async fn happy_path_cli_dispatch_to_succeeded_with_logs() {
    require_e2e!();

    let base = base_url();
    let http = client();

    // --- seed: fake forge + connection + binding + credential ---------------
    let (org, repo) = fixture_repo(
        &http,
        &base,
        "happy",
        &[(".scarab/e2e.yaml", PIPELINE_YAML)],
    )
    .await;
    let (org, repo) = (org.as_str(), repo.as_str());

    // --- dispatch through the CLI binary -------------------------------------
    let out = std::process::Command::new(cli_bin())
        .args([
            "run",
            &format!("{org}/{repo}"),
            "e2e",
            "--ref",
            "main",
            "--server",
            &base,
        ])
        .output()
        .expect("run the scarab CLI (build it first: `cargo build -p scarab-cli`)");
    assert!(
        out.status.success(),
        "`scarab run` failed (exit {:?}):\nstdout: {}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let run = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(!run.is_empty(), "`scarab run` printed no run id");

    // --- its step Pod runs in the step namespace, not the release's ---------
    // (git-bug 19c3d42.) Read while the Run runs: a step Pod stays after its
    // step ends, but this does not depend on that.
    let (step_ns, release_ns) = (step_namespace(), namespace());
    assert_ne!(
        step_ns, release_ns,
        "the kind release must launch step Pods outside its own namespace, as the chart's \
         default does"
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let step_pods = loop {
        let found = pods_of_run_in(&step_ns, &run);
        if !found.is_empty() {
            break found;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "run {run}: no Pod labelled with it in the step namespace {step_ns} within 60 s"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    assert_eq!(
        pods_of_run_in(&release_ns, &run),
        Vec::<String>::new(),
        "run {run}: a Pod of it in the release namespace {release_ns} (its step Pods: {step_pods:?})"
    );

    // --- the run executes on the cluster to `succeeded` ----------------------
    let rs = wait_for_terminal(&http, &base, &run, Duration::from_secs(180)).await;
    assert_eq!(
        rs.status, "succeeded",
        "dispatched run must succeed, got `{}`",
        rs.status
    );
    assert_eq!(rs.step("hello").attempts, 1);

    // --- and its logs are non-empty, carrying the step's output --------------
    let text = logs(&http, &base, &run).await;
    assert!(
        text.contains("hello from scarab e2e"),
        "expected the step output in the run logs; got: {text:?}"
    );
}
