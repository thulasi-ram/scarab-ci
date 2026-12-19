//! A file input end to end (ADR 0096 §2-§4), on the kind release: upload
//! `notes.md`, dispatch a Pipeline whose input `notes` places it at
//! `notes/release.md`, and watch two Steps on the cluster.
//!
//! - `read` finds `SCARAB_PARAM_NOTES` set to the path and the bytes at the
//!   path, then overwrites the file and writes `other.txt`.
//! - `next` (needs `read`) still finds the original bytes: it receives the
//!   Run's file itself, after `read`'s snapshot.
//! - `read`'s published snapshot holds `other.txt` and nothing at the
//!   path: it inherited nothing there, so the drain's inherited-path rule
//!   publishes nothing.
//!   Without `--inherited-path` on the drain, `read`'s edited file would be
//!   in that snapshot and this case fails.
//! - The Run shows the pinned file, and the download serves its bytes.
//! - A library Step whose file input `doc` is bound to `notes` finds the
//!   file at its own path, `docs/in.md`, and nothing at the Pipeline's;
//!   `read` finds nothing at `docs/in.md`.
//!
//! A second case runs the `scarab` CLI: `--file notes=./notes.md` uploads
//! the file and starts a Run, and `--file notes=run:<id>` starts another
//! Run with that Run's file.

mod support;

use std::time::Duration;

use support::fixture_forge::fixture_repo;
use support::*;

const PATH: &str = "notes/release.md";

// busybox runs as root, so each Step takes the self-service `run_as_root`
// grant (ADR-0039); the hardened baseline's `runAsNonRoot` rejects it
// otherwise.
const PIPELINE_YAML: &str = r#"
on:
  manual: {}
interface:
  inputs:
    - { name: notes, type: file, path: notes/release.md }
steps:
  - id: read
    image: busybox:latest
    security:
      run_as_root: true
    command:
      - sh
      - -c
      - test "$SCARAB_PARAM_NOTES" = notes/release.md && test "$(cat notes/release.md)" = hello && test ! -e docs/in.md && echo changed > notes/release.md && echo other > other.txt
  - id: next
    needs: [read]
    image: busybox:latest
    security:
      run_as_root: true
    command: ["sh", "-c", "test \"$(cat notes/release.md)\" = hello"]
  - id: doc
    invoke: file:.scarab/lib/doc.yaml
    with:
      doc: "${{ inputs.notes }}"
"#;

/// A library whose file input `doc` lands at `docs/in.md`: its Step finds
/// the file there and its path in `SCARAB_PARAM_DOC`, and nothing at the
/// Pipeline's path.
const DOC_LIBRARY_YAML: &str = r#"
kind: library
interface:
  inputs:
    - { name: doc, type: file, path: docs/in.md }
steps:
  - id: show
    image: busybox:latest
    security:
      run_as_root: true
    command:
      - sh
      - -c
      - test "$SCARAB_PARAM_DOC" = docs/in.md && test "$(cat docs/in.md)" = hello && test ! -e notes/release.md
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_file_input_reaches_pipeline_steps_and_never_a_step_snapshot() {
    require_e2e!();

    let base = base_url();
    let http = client();
    let (org, repo) = fixture_repo(
        &http,
        &base,
        "files",
        &[
            (".scarab/notes.yaml", PIPELINE_YAML),
            (".scarab/lib/doc.yaml", DOC_LIBRARY_YAML),
        ],
    )
    .await;

    // --- upload ---------------------------------------------------------------
    let resp = http
        .post(format!(
            "{base}/v1/repos/{org}/{repo}/uploads?filename=notes.md"
        ))
        .header("content-type", "application/octet-stream")
        .body("hello")
        .send()
        .await
        .expect("POST uploads");
    let status = resp.status();
    let upload: serde_json::Value = resp.json().await.expect("upload response is JSON");
    assert!(status.is_success(), "upload failed ({status}): {upload}");
    let upload_id = upload["id"].as_str().expect("upload id").to_string();
    let sha256 = upload["sha256"]
        .as_str()
        .expect("upload sha256")
        .to_string();

    // --- dispatch ---------------------------------------------------------------
    let resp = http
        .post(format!("{base}/v1/repos/{org}/{repo}/dispatch"))
        .json(&serde_json::json!({
            "ref": "main",
            "pipeline": "notes",
            "params": { "notes": { "upload": upload_id } },
        }))
        .send()
        .await
        .expect("POST dispatch");
    let status = resp.status();
    let created: serde_json::Value = resp.json().await.expect("dispatch response is JSON");
    assert!(status.is_success(), "dispatch failed ({status}): {created}");
    let run = created["id"].as_str().expect("run id").to_string();

    let rs = wait_for_terminal(&http, &base, &run, Duration::from_secs(240)).await;
    assert_eq!(
        rs.status,
        "succeeded",
        "run {run}: `read` saw the file at its path with the path in SCARAB_PARAM_NOTES, \
         `next` saw the original bytes, and the library Step saw the file at docs/in.md \
         only; logs:\n{}",
        logs(&http, &base, &run).await
    );

    // --- `read`'s snapshot exists and is browsable -----------------------------
    // Without this, a snapshot that was never published (or a Browse that
    // answers 404 for everything) would pass the absence checks below.
    let resp = http
        .get(format!("{base}/v1/runs/{run}/steps/read/workspace"))
        .send()
        .await
        .expect("GET read's workspace root");
    assert_eq!(resp.status().as_u16(), 200, "GET read's workspace root");
    let root: serde_json::Value = resp.json().await.expect("listing is JSON");
    assert_eq!(root["available"], true, "{root}");
    assert!(
        root["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .any(|e| e["name"] == "other.txt"),
        "`read`'s snapshot must hold the other.txt it wrote: {root}"
    );

    // --- `read`'s snapshot holds nothing at the path ---------------------------
    let resp = http
        .get(format!(
            "{base}/v1/runs/{run}/steps/read/workspace?path=notes"
        ))
        .send()
        .await
        .expect("GET read's workspace");
    match resp.status().as_u16() {
        // No `notes` directory in the snapshot at all.
        404 => {}
        200 => {
            let listing: serde_json::Value = resp.json().await.expect("listing is JSON");
            assert_eq!(listing["available"], true, "{listing}");
            let names: Vec<&str> = listing["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .filter_map(|e| e["name"].as_str())
                .collect();
            assert!(
                !names.contains(&"release.md"),
                "the file input leaked into `read`'s published snapshot: {listing}"
            );
        }
        other => panic!("GET read's workspace at `notes`: unexpected {other}"),
    }
    let resp = http
        .get(format!(
            "{base}/v1/runs/{run}/steps/read/workspace/file?path={PATH}"
        ))
        .send()
        .await
        .expect("GET read's workspace file");
    assert_eq!(
        resp.status().as_u16(),
        404,
        "`read`'s snapshot must hold nothing at {PATH}: {}",
        resp.text().await.unwrap_or_default()
    );

    // --- the Run shows the pinned file -----------------------------------------
    let detail: serde_json::Value = http
        .get(format!("{base}/v1/runs/{run}"))
        .send()
        .await
        .expect("GET run")
        .json()
        .await
        .expect("run detail is JSON");
    assert_eq!(
        detail["params"]["notes"],
        serde_json::json!({ "filename": "notes.md", "size": 5, "sha256": sha256 }),
        "{detail}"
    );

    // --- and serves it ----------------------------------------------------------
    let resp = http
        .get(format!("{base}/v1/runs/{run}/params/notes/file"))
        .send()
        .await
        .expect("GET the file");
    assert_eq!(resp.status().as_u16(), 200);
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(header("content-type"), "application/octet-stream");
    assert!(
        header("content-disposition").starts_with("attachment;"),
        "{}",
        header("content-disposition")
    );
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert_eq!(header("content-security-policy"), "sandbox");
    assert_eq!(resp.bytes().await.expect("body").as_ref(), b"hello");
}

/// A Pipeline whose one Step checks the file input `notes` at its path.
const CLI_PIPELINE_YAML: &str = r#"
on:
  manual: {}
interface:
  inputs:
    - { name: notes, type: file, path: notes/release.md }
steps:
  - id: read
    image: busybox:latest
    security:
      run_as_root: true
    command: ["sh", "-c", "test \"$(cat notes/release.md)\" = hello"]
"#;

/// `scarab run <org>/<repo> notes --file <value>`, run in `dir`; its
/// stdout, which must be the Run id alone.
fn cli_run(base: &str, org: &str, repo: &str, file: &str, dir: &std::path::Path) -> String {
    let out = std::process::Command::new(cli_bin())
        .current_dir(dir)
        .args([
            "run",
            &format!("{org}/{repo}"),
            "notes",
            "--ref",
            "main",
            "--server",
            base,
            "--file",
            file,
        ])
        .output()
        .expect("run the scarab CLI (build it first: `cargo build -p scarab-cli`)");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "`scarab run --file {file}` failed (exit {:?}):\nstdout: {stdout}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let run = stdout.trim().to_string();
    assert!(
        !run.is_empty() && !run.contains(char::is_whitespace),
        "stdout must be the Run id alone: {stdout:?}"
    );
    run
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cli_uploads_a_file_and_a_second_run_reuses_it() {
    require_e2e!();

    let base = base_url();
    let http = client();
    let (org, repo) = fixture_repo(
        &http,
        &base,
        "files-cli",
        &[(".scarab/notes.yaml", CLI_PIPELINE_YAML)],
    )
    .await;
    let dir = std::env::temp_dir().join(format!("scarab-e2e-files-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a work directory");
    std::fs::write(dir.join("notes.md"), "hello").expect("write notes.md");

    let first = cli_run(&base, &org, &repo, "notes=./notes.md", &dir);
    let rs = wait_for_terminal(&http, &base, &first, Duration::from_secs(240)).await;
    assert_eq!(
        rs.status,
        "succeeded",
        "run {first}: logs:\n{}",
        logs(&http, &base, &first).await
    );

    let second = cli_run(&base, &org, &repo, &format!("notes=run:{first}"), &dir);
    let rs = wait_for_terminal(&http, &base, &second, Duration::from_secs(240)).await;
    assert_eq!(
        rs.status,
        "succeeded",
        "run {second}: the reused file reached `read`; logs:\n{}",
        logs(&http, &base, &second).await
    );
    let detail: serde_json::Value = http
        .get(format!("{base}/v1/runs/{second}"))
        .send()
        .await
        .expect("GET run")
        .json()
        .await
        .expect("run detail is JSON");
    assert_eq!(
        detail["file_params"][0]["from_run"]["id"],
        first.as_str(),
        "{detail}"
    );
    assert_eq!(
        detail["params"]["notes"]["from_run"],
        first.as_str(),
        "{detail}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
