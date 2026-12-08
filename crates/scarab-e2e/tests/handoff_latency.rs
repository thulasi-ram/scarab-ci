//! **A step's end starts the next step within seconds** (GH 287).
//!
//! Before GH 287 a step was polled once per 30 s outbox claim: its exit was
//! noticed up to 30 s late, and the poll after its workspace drain still saw
//! the egress sidecar running, so the claim was held another 30 s. Two
//! consecutive steps on a warm node spent about a minute between them.
//!
//! This measures from `a`'s step container `finishedAt` (read off its Pod)
//! to `b`'s `AttemptStarted`, so it covers both legs: the attempt watch
//! (exit to first poll) and the settling re-poll (drain to verdict). On the
//! old code the drain-to-verdict leg alone waited about 28 s; the bound is
//! 20 s.

mod support;

use std::time::Duration;

use support::*;

/// The most `b`'s `AttemptStarted` may trail `a`'s exit.
const HANDOFF_BOUND_MS: i64 = 20_000;

#[tokio::test(flavor = "multi_thread")]
async fn the_next_step_starts_within_seconds_of_the_last_one_ending() {
    require_e2e!();

    let base = base_url();
    let http = client();
    let run = create_inline_run(
        &http,
        &base,
        serde_json::json!([
            { "id": "a", "image": "busybox:latest",
              "security": { "run_as_root": true },
              "command": ["sh", "-c", "echo a > /workspace/a.txt"] },
            { "id": "b", "image": "busybox:latest", "needs": ["a"],
              "security": { "run_as_root": true },
              // Keeps the Run (and `a`'s kept Pod) alive while `a` is read.
              "command": ["sh", "-c", "cat /workspace/a.txt && sleep 30"] }
        ]),
    )
    .await;

    wait_for_run(
        &http,
        &base,
        &run,
        Duration::from_secs(240),
        "step `b` running",
        |rs| rs.step("b").status == "running",
    )
    .await;

    let finished = kubectl(&[
        "get",
        "pods",
        "-n",
        &step_namespace(),
        "-l",
        &format!("scarab.io/run={run},scarab.io/step=a"),
        "-o",
        "jsonpath={.items[0].status.containerStatuses[?(@.name==\"step\")].state.terminated.finishedAt}",
    ]);
    let a_finished_ms = chrono::DateTime::parse_from_rfc3339(finished.trim())
        .unwrap_or_else(|e| {
            panic!("run {run}: `a`'s Pod has no step finishedAt: {finished:?} ({e})")
        })
        .timestamp_millis();

    let evs = events(&http, &base, &run).await;
    let b_started_ms = evs
        .iter()
        .filter(|e| event_kind(e) == "AttemptStarted")
        .find(|e| e["kind"]["AttemptStarted"]["step"] == "b")
        .and_then(|e| e["at"].as_i64())
        .unwrap_or_else(|| panic!("run {run}: no AttemptStarted for `b`"));

    // `finishedAt` has whole seconds: up to 1 s early.
    let gap_ms = b_started_ms - a_finished_ms;
    assert!(
        (-1_000..HANDOFF_BOUND_MS).contains(&gap_ms),
        "run {run}: `b` started {gap_ms} ms after `a` exited (bound {HANDOFF_BOUND_MS} ms)"
    );

    let rs = wait_for_terminal(&http, &base, &run, Duration::from_secs(180)).await;
    assert_eq!(rs.status, "succeeded", "run {run}");
}
