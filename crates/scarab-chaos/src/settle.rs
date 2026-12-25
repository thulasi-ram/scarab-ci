//! What a scenario waits for after its last Run ended: the teardown. A Run
//! is terminal before its last Pod has stopped and before the Pod's Secret
//! is gone, and I8 counts whichever is left when the checker looks.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api as KubeApi, ListParams};

use crate::env::{log, Stack};
use crate::pods::{PodView, Views};

/// The longest wait. A Pod the server stops has 30 s.
const BOUND: Duration = Duration::from_secs(45);

/// `step_runs.status` values a Step ends in.
const STEP_ENDED: &[&str] = &["succeeded", "failed", "skipped", "cancelled"];

/// The outbox messages that start or stop a Pod or a shared service.
const UNIT_INTENTS: &[&str] = &[
    crate::servers::LAUNCH_STEP,
    "cancel_attempt",
    "cancel_run",
    "cancel_services",
    "supersede_teardown",
];

/// Wait until nothing of `runs` is still moving: no Pod starting, running or
/// being deleted, no Secret left of a Pod that is gone, no Step that has not
/// ended and no message that would start or stop a Pod. A Pod that ended
/// stays for a while: the server keeps it for its logs. Returns a note when
/// [`BOUND`] ran out first.
pub async fn wait(stack: &Stack, views: &Views, runs: &[String]) -> Option<String> {
    let secrets: KubeApi<Secret> = KubeApi::namespaced(stack.kube.clone(), &stack.step_namespace);
    let started = Instant::now();
    // A Pod that went away leaves the views, and its Secret may still be there.
    let mut pods = BTreeSet::new();
    loop {
        let left = left(stack, views, &secrets, runs, &mut pods).await;
        let waited = started.elapsed();
        if left.is_empty() {
            log(&format!(
                "settled {} ms after the last Run",
                waited.as_millis()
            ));
            return None;
        }
        if waited > BOUND {
            let note = format!(
                "not settled {} s after the last Run: {}",
                BOUND.as_secs(),
                left.join("; ")
            );
            log(&note);
            return Some(note);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// What still moves. A read that failed counts: it showed nothing.
async fn left(
    stack: &Stack,
    views: &Views,
    secrets: &KubeApi<Secret>,
    runs: &[String],
    pods: &mut BTreeSet<String>,
) -> Vec<String> {
    let of_runs: Vec<PodView> = views
        .lock()
        .expect("views lock")
        .values()
        .filter(|p| p.run.as_ref().is_some_and(|r| runs.contains(r)))
        .cloned()
        .collect();
    let mut left: Vec<String> = of_runs
        .iter()
        .filter(|p| moving(p))
        .map(|p| format!("Pod {} is {}", p.name, p.phase))
        .collect();
    pods.extend(of_runs.iter().map(|p| p.name.clone()));
    match secrets.list(&ListParams::default()).await {
        Ok(list) => left.extend(
            list.items
                .into_iter()
                .filter_map(|s| s.metadata.name)
                .filter(|name| outlived(name, pods, &of_runs))
                .map(|name| format!("Secret {name} outlives its Pod")),
        ),
        Err(e) => left.push(format!("the Secrets could not be listed: {e}")),
    }
    match open_rows(&stack.pg, runs).await {
        Ok((0, 0)) => {}
        Ok((steps, intents)) => left.push(format!(
            "{steps} Step(s) have not ended and {intents} launch or teardown message(s) wait"
        )),
        Err(e) => left.push(e),
    }
    left
}

/// A Pod that has not ended, or that is being deleted.
fn moving(p: &PodView) -> bool {
    p.deleting || !matches!(p.phase.as_str(), "Succeeded" | "Failed")
}

/// Whether `secret` is the per-Pod Secret of one of `pods` that is gone.
fn outlived(secret: &str, pods: &BTreeSet<String>, there: &[PodView]) -> bool {
    secret
        .strip_suffix("-workspace")
        .is_some_and(|pod| pods.contains(pod) && !there.iter().any(|p| p.name == pod))
}

/// (Steps of `runs` that have not ended, their waiting [`UNIT_INTENTS`]).
async fn open_rows(pg: &sqlx::PgPool, runs: &[String]) -> Result<(i64, i64), String> {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM step_runs
                  WHERE run_id = ANY($1) AND NOT (status = ANY($2))),
                (SELECT count(*) FROM outbox
                  WHERE run_id = ANY($1) AND kind = ANY($3)
                    AND dispatched_at IS NULL AND dead_lettered_at IS NULL)",
    )
    .bind(runs)
    .bind(STEP_ENDED)
    .bind(UNIT_INTENTS)
    .fetch_one(pg)
    .await
    .map_err(|e| format!("postgres: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(name: &str, phase: &str, deleting: bool) -> PodView {
        let mut json = serde_json::json!({
            "metadata": { "name": name }, "status": { "phase": phase }
        });
        if deleting {
            json["metadata"]["deletionTimestamp"] = "2026-01-01T00:00:00Z".into();
        }
        PodView::from_json(&json)
    }

    #[test]
    fn a_pod_that_ended_and_stays_does_not_hold_the_scenario_back() {
        for (phase, deleting, holds) in [
            ("Pending", false, true),
            ("Running", false, true),
            ("Unknown", false, true),
            ("Succeeded", false, false),
            ("Failed", false, false),
            ("Failed", true, true),
        ] {
            assert_eq!(
                moving(&pod("p", phase, deleting)),
                holds,
                "{phase} {deleting}"
            );
        }
    }

    #[test]
    fn a_secret_outlives_only_a_pod_that_is_gone() {
        let pods = BTreeSet::from(["gone".to_string(), "there".to_string()]);
        let there = [pod("there", "Succeeded", false)];
        assert!(outlived("gone-workspace", &pods, &there));
        assert!(!outlived("there-workspace", &pods, &there));
        assert!(!outlived("other-workspace", &pods, &there));
        assert!(!outlived("gone", &pods, &there));
    }
}
