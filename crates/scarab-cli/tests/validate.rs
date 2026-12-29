//! ADR-0075 §2: `scarab validate`, driven as the real `scarab` binary.
//! Offline it reads the libraries a Pipeline invokes from the repository on
//! disk; with `--server` it dry-runs the `run.create` Policies through the
//! REAL server router (in process, on an ephemeral port) over an in-memory
//! PolicyStore holding an org Policy that denies a local library on `main`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use serde_json::json;

use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore, InMemoryPolicies};

const DENY_MESSAGE: &str = "The repository's own deploy library may not be used on main.";

const LIB: &str = r#"
kind: library
steps:
  - { id: helm, image: busybox, command: ["true"] }
"#;

/// Invokes the library, which invokes nothing.
const CI_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: test, image: busybox, command: ["true"] }
  - { id: ship, invoke: file:.scarab/lib/deploy.yaml, needs: [test] }
"#;

/// Invokes no library.
const PLAIN_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: test, image: busybox, command: ["true"] }
"#;

/// The real router with policies configured and no login (a dev server
/// treats every caller as Owner), on an ephemeral port.
async fn serve() -> String {
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let policies = Arc::new(InMemoryPolicies::new());
    let body = Policy::from_json(json!({
        "name": "no-deploy-lib-on-main",
        "checkpoint": "run.create",
        "mode": "enforce",
        "rules": [{
            "when": "trigger.ref == \"refs/heads/main\" && steps.exists(s, s.origin.exists(o, o.kind == \"file\" && o.name == \".scarab/lib/deploy.yaml\"))",
            "effect": "deny",
            "message": DENY_MESSAGE
        }]
    }))
    .unwrap();
    policies
        .create(&NewPolicy {
            id: "pol-1".into(),
            scope: PolicyScope::Org { org: "acme".into() },
            body,
            author: "amy".into(),
            reason: "test".into(),
            at: 1,
            source: None,
            step_up_ref: None,
        })
        .await
        .unwrap();
    let st =
        AppState::new(db, Arc::new(FakeClock::new(1_000_000_000)), logs).with_policies(policies);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(st);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// A fresh git repository on `main` holding `.scarab/ci.yaml` (the
/// invoking Pipeline), `.scarab/plain.yaml` and the library.
fn repo() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "scarab-validate-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".scarab/lib")).unwrap();
    std::fs::write(dir.join(".scarab/ci.yaml"), CI_YAML).unwrap();
    std::fs::write(dir.join(".scarab/plain.yaml"), PLAIN_YAML).unwrap();
    std::fs::write(dir.join(".scarab/lib/deploy.yaml"), LIB).unwrap();
    for args in [
        &["init", "-q"][..],
        &["symbolic-ref", "HEAD", "refs/heads/main"],
    ] {
        let st = git(&dir).args(args).status().expect("git");
        assert!(st.success(), "git {args:?}");
    }
    dir
}

fn git(dir: &Path) -> Command {
    let mut c = Command::new("git");
    c.arg("-C").arg(dir);
    clean_env(&mut c);
    c
}

fn clean_env(c: &mut Command) {
    for v in ["SCARAB_SERVER", "SCARAB_TOKEN", "GIT_DIR", "GIT_WORK_TREE"] {
        c.env_remove(v);
    }
}

/// The real `scarab` binary, run in `dir`.
fn scarab(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args(args).current_dir(dir).stdin(Stdio::null());
    clean_env(&mut c);
    c
}

async fn output(mut cmd: Command) -> Output {
    tokio::task::spawn_blocking(move || cmd.output().expect("run scarab"))
        .await
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_reads_invoked_libraries_from_the_repository() {
    let dir = repo();
    let out = output(scarab(&dir, &["validate", ".scarab/ci.yaml"])).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    // `test` and the inlined `ship/helm`.
    assert!(stdout.contains("ok: 2 step(s)"), "{stdout}");

    // A library that is not on disk is named.
    std::fs::remove_file(dir.join(".scarab/lib/deploy.yaml")).unwrap();
    let out = output(scarab(&dir, &["validate", ".scarab/ci.yaml"])).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("`.scarab/lib/deploy.yaml`"), "{stderr}");
}

/// git-bug bcf2c11: a secret is a file unless its entry says `env: true`,
/// so `scarab validate` warns about a command that reads it as `$NAME`.
/// The Pipeline is still valid: the exit code stays 0.
#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_warns_when_a_command_reads_a_file_only_secret() {
    let dir = repo();
    std::fs::write(
        dir.join(".scarab/secrets.yaml"),
        "on:\n  push: {}\nenvironment: prod\nsteps:\n  - id: deploy\n    image: busybox\n    secrets: [ARGOCD_AUTH_TOKEN, { name: NPM_TOKEN, env: true }]\n    command: [sh, -c, 'argocd login --auth-token \"$ARGOCD_AUTH_TOKEN\" && npm publish # $NPM_TOKEN']\n",
    )
    .unwrap();
    let out = output(scarab(&dir, &["validate", ".scarab/secrets.yaml"])).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    let warnings: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("warning:"))
        .collect();
    assert_eq!(warnings.len(), 1, "{stdout}");
    assert!(
        warnings[0].contains("`$ARGOCD_AUTH_TOKEN`")
            && warnings[0].contains("{ name: ARGOCD_AUTH_TOKEN, env: true }"),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn server_dry_run_allows_a_pipeline_without_the_library() {
    let base = serve().await;
    let dir = repo();
    let out = output(scarab(
        &dir,
        &[
            "validate",
            ".scarab/plain.yaml",
            "--server",
            &base,
            "--org",
            "acme",
            "--project",
            "web",
        ],
    ))
    .await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains("policy no-deploy-lib-on-main (org, enforce): passed"),
        "{stdout}"
    );
    assert!(
        stdout.contains("decided for push on refs/heads/main"),
        "the rule reads the trigger: {stdout}"
    );
    assert!(stdout.contains("outcome: allow"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread")]
async fn server_dry_run_denies_the_library_with_the_policys_message() {
    let base = serve().await;
    let dir = repo();
    let args = [
        "validate",
        ".scarab/ci.yaml",
        "--server",
        &base,
        "--org",
        "acme",
        "--project",
        "web",
    ];
    // The ref defaults to the current branch, `main`.
    let out = output(scarab(&dir, &args)).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("(org, enforce): denied"), "{stdout}");
    assert!(stdout.contains(DENY_MESSAGE), "{stdout}");
    assert!(
        stdout.contains("rule 0 reads trigger.ref: decided for push on refs/heads/main"),
        "{stdout}"
    );
    assert!(stdout.contains("outcome: deny"), "{stdout}");

    // The same Pipeline for a push to another branch is allowed.
    let mut other = args.to_vec();
    other.extend(["--ref", "refs/heads/dev"]);
    let out = output(scarab(&dir, &other)).await;
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(
        stdout.contains("decided for push on refs/heads/dev"),
        "{stdout}"
    );
}

/// A pull request's Run is admitted on `refs/pull/<n>/head`, never on its
/// branch, so the CLI does not default a pull request to the current branch.
#[tokio::test(flavor = "multi_thread")]
async fn server_dry_run_of_a_pull_request_decides_for_its_pull_ref() {
    let base = serve().await;
    let dir = repo();
    let args = [
        "validate",
        ".scarab/ci.yaml",
        "--server",
        &base,
        "--org",
        "acme",
        "--project",
        "web",
        "--event",
        "pull_request",
    ];
    let out = output(scarab(&dir, &args)).await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--pr"), "{stderr}");

    let mut with_pr = args.to_vec();
    with_pr.extend(["--pr", "7", "--fork"]);
    let out = output(scarab(&dir, &with_pr)).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains("decided for pull_request on refs/pull/7/head"),
        "{stdout}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn server_dry_run_without_a_project_is_a_usage_error() {
    let base = serve().await;
    let dir = repo();
    let out = output(scarab(
        &dir,
        &[
            "validate",
            ".scarab/ci.yaml",
            "--server",
            &base,
            "--org",
            "acme",
        ],
    ))
    .await;
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--project"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread")]
async fn scarab_server_in_the_environment_does_not_contact_a_server() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let dir = repo();
    let mut cmd = scarab(&dir, &["validate", ".scarab/ci.yaml"]);
    cmd.env("SCARAB_SERVER", format!("http://{addr}"));
    let out = output(cmd).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("ok: 2 step(s)"), "{stdout}");
    assert!(!stdout.contains("outcome"), "{stdout}");
    // The binary has exited: any connection it made is in the backlog.
    match listener.accept() {
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("the CLI connected to SCARAB_SERVER: {other:?}"),
    }
}

/// ADR-0078: for a Pipeline that names an Environment, offline validate
/// says which `manual` gates are Environment approval gates and where the
/// Environment would add one, and that both depend on server settings.
#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_names_the_environment_approval_gates() {
    let dir = repo();
    std::fs::write(
        dir.join(".scarab/deploy.yaml"),
        r#"
on:
  push: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: qa, gate: manual, needs: [build] }
  - { id: smoke, image: busybox, command: ["true"], needs: [qa] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: migrate, image: busybox, secrets: [DB], needs: [approve] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [build] }
"#,
    )
    .unwrap();
    let out = output(scarab(&dir, &["validate", ".scarab/deploy.yaml"])).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    for line in [
        "gate `qa`: a plain gate",
        "gate `approve`: an Environment approval gate",
        "if `prod` has approvers, it adds gate `environment-approval` (needs: [build]) in front \
         of `ship`",
        "server settings this check does not read",
    ] {
        assert!(stdout.contains(line), "want `{line}` in:\n{stdout}");
    }

    // A Pipeline that names no Environment says nothing about gates.
    let out = output(scarab(&dir, &["validate", ".scarab/plain.yaml"])).await;
    assert!(!text(&out.stdout).contains("gate"), "{}", text(&out.stdout));
}

/// ADR 0107: whether a cloud identity is usable before approval is a server
/// setting, so offline validate says what the gates are either way, also
/// beside a gate whose own line changes. An `approve_when` on a gate with only
/// such a Step after it fails, as the server refuses it unless the identity is
/// usable before approval, and the message says where the answer is.
/// Kills: the gate in front of `plan` printed as a fact; an added gate that is
/// gone and not said to be; a green check of a Pipeline whose every Run is
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_says_both_answers_for_a_step_with_only_a_cloud_identity() {
    const IF_USABLE: &str =
        "if the cloud identities these steps ask for are usable before approval";
    let dir = repo();
    let validate = |steps: &'static str| {
        let path = dir.join(".scarab/deploy.yaml");
        std::fs::write(
            path,
            format!("on: {{ push: {{}} }}\nenvironment: prod\nsteps:\n{steps}"),
        )
        .unwrap();
        output(scarab(&dir, &["validate", ".scarab/deploy.yaml"]))
    };
    let out = validate(
        r#"
  - { id: plan, image: busybox, command: ["true"], identities: [aws-plan] }
  - { id: approve, gate: manual, needs: [plan] }
  - { id: apply, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#,
    )
    .await;
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    let (gated, usable) = stdout
        .split_once(IF_USABLE)
        .unwrap_or_else(|| panic!("says both:\n{stdout}"));
    assert!(gated.contains("in front of `plan`"), "{stdout}");
    assert!(usable.contains("the Environment adds no gate"), "{stdout}");

    let out = validate(
        r#"
  - { id: plan, image: busybox, command: ["true"], identities: [aws-plan] }
  - { id: look, gate: manual }
  - { id: drift, image: busybox, command: ["true"], identities: [aws-plan], needs: [look] }
"#,
    )
    .await;
    let stdout = text(&out.stdout);
    let (gated, usable) = stdout.split_once(IF_USABLE).expect("says both");
    assert!(gated.contains("in front of `plan`"), "{stdout}");
    assert!(usable.contains("gate `look`: a plain gate"), "{stdout}");
    assert!(usable.contains("the Environment adds no gate"), "{stdout}");

    let out = validate(
        r#"
  - { id: look, gate: { kind: manual, approve_when: "true" } }
  - { id: plan, image: busybox, command: ["true"], identities: [aws-plan], needs: [look] }
"#,
    )
    .await;
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains(
            "error: every Run is refused, unless the cloud identities behind this gate are usable \
             before approval (`--server` gives the exact answer): gate `look`"
        ),
        "{stdout}"
    );
}

/// ADR 0094 §8: offline validate shows each Step's `skip_when`, once for a
/// matrix Step's copies.
#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_shows_a_skip_condition() {
    let dir = repo();
    std::fs::write(
        dir.join(".scarab/deploy.yaml"),
        r#"
on:
  push: {}
steps:
  - { id: plan, image: busybox, command: ["true"], results: [changes] }
  - id: approve
    needs: [plan]
    gate: manual
    skip_when: "outputs.plan.changes == 0"
  - id: notify
    needs: [plan]
    image: busybox
    matrix: { dimensions: { to: [a, b] } }
    skip_when: "run.steps.plan.status == 'failed'"
"#,
    )
    .unwrap();
    let out = output(scarab(&dir, &["validate", ".scarab/deploy.yaml"])).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(
            "gate `approve`: skipped when it is reached if `outputs.plan.changes == 0` is true"
        ),
        "{stdout}"
    );
    assert_eq!(
        stdout.matches("step `notify`: skipped").count(),
        1,
        "{stdout}"
    );
}

/// ADR-0091 §2: a `gate.approve_when` on an Environment approval gate
/// refuses every Run, so offline validate fails on it with the server's
/// message, naming the Step that makes the gate the Environment's.
#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_fails_on_a_condition_on_the_environment_approval_gate() {
    let dir = repo();
    std::fs::write(
        dir.join(".scarab/deploy.yaml"),
        r#"
on:
  push: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, needs: [build], gate: { kind: manual, approve_when: "true" } }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#,
    )
    .unwrap();
    let out = output(scarab(&dir, &["validate", ".scarab/deploy.yaml"])).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(
        stdout.contains(
            "error: every Run is refused: gate `approve` has `gate.approve_when`, but Step \
             `ship` after it uses environment `prod`'s authority"
        ),
        "{stdout}"
    );
    assert!(
        !stdout.contains("gate `approve`: an Environment approval gate"),
        "{stdout}"
    );
}

/// ADR 0097 §2, §9: offline validate prints each plugin gate's chosen
/// connection in the three forms a Pipeline names it: none (`default`), a
/// name, and an input Run creation decides.
#[tokio::test(flavor = "multi_thread")]
async fn offline_validate_names_each_plugin_gates_connection() {
    let dir = repo();
    std::fs::write(
        dir.join(".scarab/deploy.yaml"),
        r#"
on:
  push: {}
interface: { inputs: [{ name: argo, type: string }] }
steps:
  - { id: bump, image: busybox, command: ["true"] }
  - id: live
    needs: [bump]
    invoke: plugin:argocd-prod/wait-live
    with: { app: web }
    gate: { expires_after: 600 }
  - id: live-qa
    needs: [bump]
    invoke: { plugin: argocd-nonprod/wait-live, connections: { argocd: qa } }
    with: { app: web }
    gate: { expires_after: 600 }
  - id: live-pick
    needs: [bump]
    invoke: { plugin: argocd-nonprod/wait-live, connections: { argocd: "${{ inputs.argo }}" } }
    with: { app: web }
    gate: { expires_after: 600 }
"#,
    )
    .unwrap();
    let out = output(scarab(&dir, &["validate", ".scarab/deploy.yaml"])).await;
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    for line in [
        "gate `live`: `plugin:argocd-prod/wait-live` chooses connection `default` in every slot",
        "gate `live-qa`: `plugin:argocd-nonprod/wait-live` chooses connection `qa` in slot \
         `argocd`; `default` in any other slot",
        "gate `live-pick`: `plugin:argocd-nonprod/wait-live` chooses the connection in slot \
         `argocd` from input `argo`, decided when the Run is created; `default` in any other slot",
    ] {
        assert_eq!(stdout.matches(line).count(), 1, "{line}\n{stdout}");
    }
}
