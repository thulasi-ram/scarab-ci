//! What a scenario waits for after its last Run ended: the teardown. A Run
//! is terminal before its last Pod has stopped and before the Pod's Secret
//! is gone, and I8 counts whichever is left when the checker looks. The last
//! packs of a drain may not be committed yet either: I10 leaves one out until
//! it is past the linger, so a check before that would not judge it.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use k8s_openapi::api::core::v1::{Secret, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{Api as KubeApi, ListParams};

use crate::check::{labelled, past_linger, uncommitted_recorded_packs, LINGER_BOUND_MS};
use crate::env::{log, Stack};
use crate::pods::{PodView, Views};
use crate::time::now_ms;

/// The longest wait for the teardown. A Pod the server stops has 30 s.
const BOUND: Duration = Duration::from_secs(45);

/// The longest wait when only packs are left. One of a drain that ended with
/// the last Run is past the linger 60 s later; the rest is for a Depot clock
/// that runs ahead.
const PACKS_BOUND: Duration = Duration::from_millis(LINGER_BOUND_MS as u64 + 15_000);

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
/// being deleted, no Secret left of a Pod that is gone, no Service or
/// NetworkPolicy, no Step that has not ended, no message that would start or
/// stop a Pod, and no pack that a finished drain has still to commit. A Pod
/// that ended stays for a while: the server keeps it for its logs. It must
/// stay so for `quiet`. Returns a note when [`BOUND`] or [`PACKS_BOUND`] ran
/// out first.
pub async fn wait(
    stack: &Stack,
    views: &Views,
    runs: &[String],
    quiet: Duration,
) -> Option<String> {
    let objects = Objects::of(stack);
    let started = Instant::now();
    let mut quiet_since = None;
    // A Pod that went away leaves the views, and its Secret may still be there.
    let mut pods = BTreeSet::new();
    loop {
        let mut left = left(stack, views, &objects, runs, &mut pods).await;
        let bound = if left.is_empty() { PACKS_BOUND } else { BOUND };
        left.extend(waiting_packs(&stack.pg, runs).await);
        let waited = started.elapsed();
        if !left.is_empty() {
            quiet_since = None;
        } else if quiet_since.get_or_insert_with(Instant::now).elapsed() >= quiet {
            log(&format!(
                "settled {} ms after the last Run",
                waited.as_millis()
            ));
            return None;
        }
        if !left.is_empty() && waited > bound {
            let note = format!(
                "not settled {} s after the last Run: {}",
                bound.as_secs(),
                left.join("; ")
            );
            log(&note);
            return Some(note);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// What the executor makes for a Run beside its Pods, in the Steps' namespace.
struct Objects {
    secrets: KubeApi<Secret>,
    services: KubeApi<Service>,
    policies: KubeApi<NetworkPolicy>,
}

impl Objects {
    fn of(stack: &Stack) -> Self {
        let (kube, ns) = (&stack.kube, &stack.step_namespace);
        Self {
            secrets: KubeApi::namespaced(kube.clone(), ns),
            services: KubeApi::namespaced(kube.clone(), ns),
            policies: KubeApi::namespaced(kube.clone(), ns),
        }
    }
}

/// What still moves. A read that failed counts: it showed nothing.
async fn left(
    stack: &Stack,
    views: &Views,
    objects: &Objects,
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
    match objects.secrets.list(&ListParams::default()).await {
        Ok(list) => left.extend(
            list.items
                .into_iter()
                .filter_map(|s| s.metadata.name)
                .filter(|name| outlived(name, pods, &of_runs))
                .map(|name| format!("Secret {name} outlives its Pod")),
        ),
        Err(e) => left.push(format!("the Secrets could not be listed: {e}")),
    }
    for (kind, of_runs) in [
        ("Service", labelled(&objects.services, runs).await),
        ("NetworkPolicy", labelled(&objects.policies, runs).await),
    ] {
        match of_runs {
            Ok(there) => left.extend(
                there
                    .into_iter()
                    .map(|(run, name)| format!("{kind} {name} of Run {run} is there")),
            ),
            Err(e) => left.push(e),
        }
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

/// The packs of `runs` I10 cannot judge yet. A read that failed counts.
async fn waiting_packs(pg: &sqlx::PgPool, runs: &[String]) -> Vec<String> {
    match uncommitted_recorded_packs(pg, runs).await {
        Ok(packs) => within_linger(packs, now_ms())
            .into_iter()
            .map(|key| format!("pack {key} is not committed"))
            .collect(),
        Err(e) => vec![e],
    }
}

/// The keys of the `packs` (key, `created_at`) that are not past the linger.
fn within_linger(packs: Vec<(String, i64)>, now_ms: i64) -> Vec<String> {
    packs
        .into_iter()
        .filter(|(_, created_at)| !past_linger(*created_at, now_ms))
        .map(|(key, _)| key)
        .collect()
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

    /// The wait ends at the age I10 starts to judge a pack, and not before.
    #[test]
    fn a_pack_past_the_linger_is_left_to_i10() {
        let now = 1_000_000;
        let packs = vec![
            ("new".to_string(), 1_000),
            ("at the bound".to_string(), 940),
            ("past".to_string(), 939),
        ];
        assert_eq!(within_linger(packs, now), ["new", "at the bound"]);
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
