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
    let a_finished_ms = rfc3339_utc_secs(finished.trim())
        .unwrap_or_else(|| panic!("run {run}: `a`'s Pod has no step finishedAt: {finished:?}"))
        * 1000;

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

/// Seconds since the epoch of a `YYYY-MM-DDTHH:MM:SSZ` timestamp (what the
/// kubelet writes), or `None` for any other shape.
fn rfc3339_utc_secs(s: &str) -> Option<i64> {
    let s = s.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let mut t = time.split(':').map(|p| p.parse::<i64>().ok());
    let (hh, mm, ss) = (t.next()??, t.next()??, t.next()??);
    // Days from civil (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

#[test]
fn rfc3339_utc_secs_reads_the_kubelet_shape() {
    assert_eq!(rfc3339_utc_secs("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(
        rfc3339_utc_secs("2026-12-08T16:53:29Z"),
        Some(1_796_748_809)
    );
    assert_eq!(rfc3339_utc_secs("2026-12-08 16:53:29"), None);
}
