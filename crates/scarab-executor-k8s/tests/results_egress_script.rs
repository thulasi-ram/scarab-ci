//! The results-egress sidecar's entrypoint, `docker/sidecar/scarab-results-egress.sh`,
//! run with the host's `/bin/sh`, `curl` and `jq` against a listener on
//! localhost standing in for the server. Only the ingest's 202 counts as
//! delivered: a 200 with HTML (what the server's web UI fallback sent when a
//! raw `/` in a Step id made the URL match no API route) is a failure the
//! sidecar logs, retries, and exits non-zero on.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SCRIPT: &str = include_str!("../../../docker/sidecar/scarab-results-egress.sh");

/// One request the listener received: its header lines (lower-cased
/// names) and its body.
type Received = Arc<Mutex<Vec<(Vec<String>, String)>>>;

/// Serve every request on a fresh localhost port with `reply` (a full HTTP
/// response), counting the requests. Returns the base URL and the count.
fn serve(reply: &'static str) -> (String, Arc<AtomicUsize>) {
    let (base, count, _) = serve_recording(reply);
    (base, count)
}

/// [`serve`], keeping each request's headers and body.
fn serve_recording(reply: &'static str) -> (String, Arc<AtomicUsize>, Received) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let received: Received = Arc::default();
    let (seen, kept) = (count.clone(), received.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0usize;
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if line == "\r\n" {
                    break;
                }
                headers.push(line.trim_end().to_string());
            }
            let mut body = vec![0u8; length];
            let _ = reader.read_exact(&mut body);
            kept.lock()
                .unwrap()
                .push((headers, String::from_utf8_lossy(&body).into_owned()));
            seen.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (base, count, received)
}

/// Run the script with one result in its results dir, posting to `url`;
/// SIGTERM it once it watches, as the kubelet does after the step exits.
/// Returns its exit code and stderr.
fn drain_to(url: &str) -> (Option<i32>, String) {
    drain_files_to(url, &[("image.json", r#"{"digest":"sha256:ab"}"#)])
}

/// [`drain_to`] with `files` (name, content) in the results dir.
fn drain_files_to(url: &str, files: &[(&str, &str)]) -> (Option<i32>, String) {
    let results = tempfile::tempdir().unwrap();
    for (name, content) in files {
        std::fs::write(results.path().join(name), content).unwrap();
    }
    drain_dir_to(url, results.path())
}

/// [`drain_to`] with `results` as the results dir.
fn drain_dir_to(url: &str, results: &std::path::Path) -> (Option<i32>, String) {
    let mut child = Command::new("/bin/sh")
        .args(["-c", SCRIPT, "scarab-results-egress"])
        .env("SCARAB_RESULTS", results)
        .env("SCARAB_RESULTS_URL", url)
        .env("SCARAB_RESULTS_TOKEN", "token")
        .env("SCARAB_ATTEMPT", "a1")
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the sidecar script (needs /bin/sh, curl and jq)");
    // Let it reach its watch loop, then terminate it.
    std::thread::sleep(Duration::from_millis(500));
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(
            start.elapsed() < Duration::from_secs(60),
            "the sidecar did not finish its drain"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    (status.code(), stderr)
}

#[test]
fn a_202_from_the_ingest_is_delivered() {
    let (base, count) =
        serve("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (code, stderr) = drain_to(&format!("{base}/v1/runs/r/steps/amd64%2Fimage/results"));
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("results posted"), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[test]
fn an_html_200_is_a_failed_delivery() {
    let (base, count) = serve(
        "HTTP/1.1 200 OK\r\ncontent-type: text/html; charset=utf-8\r\n\
         content-length: 15\r\nconnection: close\r\n\r\n<!doctype html>",
    );
    let (code, stderr) = drain_to(&format!("{base}/v1/runs/r/steps/amd64/image/results"));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(!stderr.contains("results posted"), "{stderr}");
    assert!(stderr.contains("answered 200 text/html"), "{stderr}");
    assert!(stderr.contains("NOT delivered"), "{stderr}");
    assert_eq!(
        count.load(Ordering::SeqCst),
        6,
        "retried like any other failure"
    );
}

#[test]
fn an_error_answer_is_a_failed_delivery() {
    let (base, count) = serve(
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 23\r\nconnection: close\r\n\r\n\
         authentication required",
    );
    let (code, stderr) = drain_to(&format!("{base}/v1/runs/r/steps/build/results"));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("answered 401"), "{stderr}");
    assert!(stderr.contains("authentication required"), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 6);
}

/// RS1 (git-bug 869e9e3): the step wrote only `tag`, not `tag.json`, and a
/// `bad.json` of invalid JSON. Nothing is read as a result, and the sidecar
/// still posts: an empty object, with the files it did not read listed in
/// the `x-scarab-results-skipped` header, so the server can say so on the
/// step. It used to log "no results to drain" and post nothing.
#[test]
fn files_not_read_are_listed_in_a_post_of_no_results() {
    let (base, count, received) =
        serve_recording("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (code, stderr) = drain_files_to(
        &format!("{base}/v1/runs/r/steps/build/results"),
        &[("tag", "v1"), ("bad.json", "not json")],
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 1, "{stderr}");
    let (headers, body) = received.lock().unwrap()[0].clone();
    assert_eq!(body, "{}");
    let skipped = headers
        .iter()
        .find_map(|h| h.strip_prefix("x-scarab-results-skipped: "))
        .unwrap_or_else(|| panic!("no skipped header: {headers:#?}"));
    let skipped: serde_json::Value = serde_json::from_str(skipped).unwrap();
    assert_eq!(
        skipped,
        serde_json::json!({ "misnamed": ["tag"], "invalid": ["bad.json"] })
    );
}

/// A results dir with nothing in it posts nothing, as before.
#[test]
fn an_empty_results_dir_posts_nothing() {
    let (base, count) =
        serve("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let (code, stderr) = drain_files_to(&format!("{base}/v1/runs/r/steps/build/results"), &[]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("no results to drain"), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// The `x-scarab-results-skipped` header of the one request in `received`.
fn skipped_header(received: &Received) -> String {
    let (headers, _) = received.lock().unwrap()[0].clone();
    headers
        .iter()
        .find_map(|h| h.strip_prefix("x-scarab-results-skipped: "))
        .unwrap_or_else(|| panic!("no skipped header: {headers:#?}"))
        .to_string()
}

/// RS1, review F3: a sub-directory and a dotfile under `/scarab/results`
/// are not read either, and are listed, not dropped without a word. A
/// dotfile named like a result (`.digest.json`) is misnamed, not read.
#[test]
fn a_sub_directory_and_a_dotfile_are_listed_as_misnamed() {
    let (base, count, received) =
        serve_recording("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let results = tempfile::tempdir().unwrap();
    std::fs::create_dir(results.path().join("out")).unwrap();
    std::fs::write(results.path().join("out/digest.json"), "{}").unwrap();
    std::fs::write(results.path().join(".digest.json"), r#""sha256:ab""#).unwrap();
    let (code, stderr) = drain_dir_to(
        &format!("{base}/v1/runs/r/steps/build/results"),
        results.path(),
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 1, "{stderr}");
    assert_eq!(received.lock().unwrap()[0].1, "{}");
    let skipped: serde_json::Value = serde_json::from_str(&skipped_header(&received)).unwrap();
    let mut misnamed: Vec<String> = serde_json::from_value(skipped["misnamed"].clone()).unwrap();
    misnamed.sort();
    assert_eq!(misnamed, [".digest.json", "out/"], "{skipped}");
    assert!(skipped.get("invalid").is_none(), "{skipped}");
}

/// Review: the skipped header stays a few KiB whatever the step writes.
/// 40 files with 150-character names of non-ASCII text (6 to 12 bytes each
/// once escaped) are sent as the first names that fit, cut short, and the
/// count of the rest in `more`.
#[test]
fn the_skipped_header_is_capped_and_counts_what_it_leaves_out() {
    let (base, count, received) =
        serve_recording("HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
    let results = tempfile::tempdir().unwrap();
    for i in 0..40 {
        let name = format!("{i:02}{}", "\u{1F600}".repeat(60));
        std::fs::write(results.path().join(name), "x").unwrap();
    }
    let (code, stderr) = drain_dir_to(
        &format!("{base}/v1/runs/r/steps/build/results"),
        results.path(),
    );
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(count.load(Ordering::SeqCst), 1, "{stderr}");
    let header = skipped_header(&received);
    assert!(header.len() <= 4096, "{} bytes", header.len());
    let skipped: serde_json::Value = serde_json::from_str(&header).unwrap();
    let listed = skipped["misnamed"].as_array().unwrap().len();
    assert!(listed >= 1, "{skipped}");
    assert_eq!(
        listed as u64 + skipped["more"].as_u64().unwrap(),
        40,
        "{skipped}"
    );
}
