//! Secret inputs end to end (ADR 0108, ADR 0109), on the kind release: the
//! `scarab` CLI starts a Run with a text and a file, and three Steps run on
//! the cluster.
//!
//! - `rotate` names both: it finds each whole value in its file, and the text
//!   in a variable too, then prints it.
//! - `lib/check`, a library's Step, finds the file under the library's own
//!   name for it.
//! - `other` names none and finds neither the files nor the variable.
//! - The log has `***` in place of the printed value, and neither value is in
//!   the Run or its events.

mod support;

use std::time::Duration;

use support::fixture_forge::fixture_repo;
use support::*;

const PASSWORD: &str = "e2e-typed-secret-value-a1b2";
/// Not text: only a secret file may hold it.
const KEY: &[u8] = b"first line of the key\n\xff\x00\n";

// The Steps compare checksums, so no value is in the Pipeline. busybox runs
// as root, so each Step takes the `run_as_root` grant.
fn pipeline_yaml() -> String {
    format!(
        r#"
on:
  manual: {{}}
interface:
  inputs:
    - {{ name: password, secret: true }}
    - {{ name: key, type: file, secret: true }}
steps:
  - id: rotate
    image: busybox:latest
    security:
      run_as_root: true
    secrets:
      - {{ input: password, name: NEW_PASSWORD, env: true }}
      - {{ input: key }}
    command:
      - sh
      - -c
      - |
        set -e
        echo "{password}  /scarab/secrets/NEW_PASSWORD" | sha256sum -c
        echo "{key}  /scarab/secrets/key" | sha256sum -c
        test "$NEW_PASSWORD" = "$(cat /scarab/secrets/NEW_PASSWORD)"
        echo "printed=$NEW_PASSWORD"
  - id: lib
    invoke: file:.scarab/lib/check.yaml
    with: {{ cert: "${{{{ inputs.key }}}}" }}
  - id: other
    image: busybox:latest
    security:
      run_as_root: true
    command:
      - sh
      - -c
      - test ! -e /scarab/secrets/NEW_PASSWORD && test ! -e /scarab/secrets/key && test -z "$NEW_PASSWORD"
"#,
        password = sum(PASSWORD.as_bytes()),
        key = sum(KEY),
    )
}

fn sum(v: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(v))
}

fn library_yaml() -> String {
    format!(
        r#"
kind: library
interface:
  inputs:
    - {{ name: cert, type: file, secret: true }}
steps:
  - id: check
    image: busybox:latest
    security:
      run_as_root: true
    secrets: [{{ input: cert }}]
    command:
      - sh
      - -c
      - echo "{cert}  /scarab/secrets/cert" | sha256sum -c && test ! -e /scarab/secrets/NEW_PASSWORD
"#,
        cert = sum(KEY),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_secret_reaches_only_the_step_that_names_it() {
    require_e2e!();

    let base = base_url();
    let http = client();
    let yaml = pipeline_yaml();
    let library = library_yaml();
    let (org, repo) = fixture_repo(
        &http,
        &base,
        "typed-secret",
        &[
            (".scarab/rotate.yaml", yaml.as_str()),
            (".scarab/lib/check.yaml", library.as_str()),
        ],
    )
    .await;
    let dir = std::env::temp_dir().join(format!("scarab-e2e-secrets-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a work directory");
    std::fs::write(dir.join("key"), KEY).expect("write the key");

    let out = std::process::Command::new(cli_bin())
        .current_dir(&dir)
        .env("TYPED_PASSWORD", PASSWORD)
        .args(["run", &format!("{org}/{repo}"), "rotate", "--ref", "main"])
        .args(["--server", &base])
        .args(["--secret", "password=env:TYPED_PASSWORD"])
        .args(["--secret", "key=@key"])
        .output()
        .expect("run the scarab CLI (build it first: `cargo build -p scarab-cli`)");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "`scarab run --secret` failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run = String::from_utf8_lossy(&out.stdout).trim().to_string();

    let rs = wait_for_terminal(&http, &base, &run, Duration::from_secs(240)).await;
    let log = logs(&http, &base, &run).await;
    assert_eq!(rs.status, "succeeded", "run {run}; logs:\n{log}");
    assert!(log.contains("printed=***"), "logs:\n{log}");

    let detail = http
        .get(format!("{base}/v1/runs/{run}"))
        .send()
        .await
        .expect("GET run")
        .text()
        .await
        .expect("run detail");
    assert!(
        detail.contains("27 characters, ends in a1b2"),
        "the Run shows the masked text: {detail}"
    );
    let events = serde_json::to_string(&events(&http, &base, &run).await).expect("events");
    for text in [&log, &detail, &events] {
        assert!(!text.contains(PASSWORD), "{text}");
        assert!(!text.contains("line of the key"), "{text}");
    }
}
