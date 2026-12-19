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
      - test "$SCARAB_PARAM_NOTES" = notes/release.md && test "$(cat notes/release.md)" = hello && echo changed > notes/release.md && echo other > other.txt
  - id: next
    needs: [read]
    image: busybox:latest
    security:
      run_as_root: true
    command: ["sh", "-c", "test \"$(cat notes/release.md)\" = hello"]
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
        &[(".scarab/notes.yaml", PIPELINE_YAML)],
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
         and `next` saw the original bytes; logs:\n{}",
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
