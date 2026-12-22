//! Shared services (ADR-0058) on a real cluster: what a Step reaches when it
//! names a service in `uses:`.

use crate::support::{
    busybox_spec, enter_tier, kube_client, step_run_of, terminal_with_log, unique_run,
};
use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::{Executor, RunId};
use scarab_executor_k8s::K8sExecutor;
use scarab_pipeline::{ReadyProbe, ServiceSpec};

/// A busybox web server on 8080 that answers `mark`.
fn marked_server(mark: &str) -> ServiceSpec {
    ServiceSpec {
        image: "busybox:latest".into(),
        command: vec![
            "sh".into(),
            "-c".into(),
            format!(
                "mkdir -p /tmp/www && echo {mark} > /tmp/www/index.html && \
                 exec httpd -f -p 8080 -h /tmp/www"
            ),
        ],
        ports: vec![8080],
        ready: Some(ReadyProbe {
            tcp: Some(8080),
            ..Default::default()
        }),
        // busybox runs as root; the hardened baseline refuses it otherwise.
        run_as_root: true,
        ..Default::default()
    }
}

/// Wait up to 120 s for a shared service's Pod to be ready.
async fn wait_ready(exec: &K8sExecutor, h: &ExecHandle) {
    for _ in 0..120 {
        if exec.service_ready(h).await.unwrap_or(false) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    panic!("the shared service {} was not ready in 120 s", h.0);
}

/// A Step of `run` that fetches `http://db:8080/` and succeeds only when the
/// answer is `mark`. It retries for about a minute: kindnet programs a new Pod's
/// NetworkPolicy a moment after the Pod starts, and until then a connection
/// can fail. A wrong answer fails at once.
async fn step_reaches(exec: &K8sExecutor, ns: &str, run: &str, take: i64, step: &str, mark: &str) {
    let cmd = format!(
        "i=0; while [ $i -lt 30 ]; do \
           if out=$(wget -q -T 2 -O - http://db:8080/); then \
             echo \"db answered: $out\"; [ \"$out\" = {mark} ] && exit 0; exit 3; \
           fi; i=$((i+1)); sleep 1; \
         done; echo 'db never answered'; exit 4"
    );
    let mut spec = busybox_spec(&cmd, true);
    spec.uses = vec!["db".to_string()];
    spec.service_take = Some(take);
    let h = exec
        .launch(&step_run_of(run, step), &spec)
        .await
        .expect("launch the step");
    let (state, log) = terminal_with_log(exec, ns, &h, 180).await;
    assert_eq!(
        state,
        Some(ExecState::Succeeded),
        "a Step of {run} must reach its own Run's `db` ({mark}); log:\n{log}"
    );
    exec.cancel(&h).await.expect("clean up the step Pod");
}

/// Two Runs in one step namespace that both declare a shared service `db`:
/// each Run's Step reaches its own Run's service at `db:8080`, and still
/// does after the other Run's service is torn down.
/// Kills: one k8s Service named `db` for both Runs, so the second Run's
/// Steps resolved `db` to the first Run's service Pod (git-bug 4f065ab):
/// where NetworkPolicy is enforced the connection is refused, where it is
/// not the Step reads the other Run's service; and the first Run's
/// teardown deleting the `db` the second Run resolves.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn two_runs_that_declare_db_each_reach_their_own() {
    let ns = enter_tier();
    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client);
    let (a, b) = (unique_run("svc-a"), unique_run("svc-b"));

    // Run A's service first: before the fix, Run B's launch found the
    // Service `db` A made and left it in place.
    let ha = exec
        .launch_service(&RunId(a.clone()), 1, "db", &marked_server("from-a"), None)
        .await
        .expect("launch Run A's db");
    let hb = exec
        .launch_service(&RunId(b.clone()), 1, "db", &marked_server("from-b"), None)
        .await
        .expect("launch Run B's db");
    wait_ready(&exec, &ha).await;
    wait_ready(&exec, &hb).await;

    step_reaches(&exec, &ns, &a, 1, "use-db", "from-a").await;
    step_reaches(&exec, &ns, &b, 1, "use-db", "from-b").await;

    // Run A ends: its teardown leaves Run B's Service alone.
    exec.teardown_service(&ha)
        .await
        .expect("tear down Run A's db");
    step_reaches(&exec, &ns, &b, 1, "use-db-again", "from-b").await;

    exec.teardown_service(&hb)
        .await
        .expect("tear down Run B's db");
}

/// The step container's log of the Pod `h` names so far; empty when it
/// cannot be read yet.
async fn step_log(ns: &str, h: &ExecHandle) -> String {
    use k8s_openapi::api::core::v1::Pod;
    let pods: kube::Api<Pod> = kube::Api::namespaced(kube_client().await, ns);
    let params = kube::api::LogParams {
        container: Some("step".into()),
        ..Default::default()
    };
    pods.logs(&h.0, &params).await.unwrap_or_default()
}

/// Two Takes of one Run, each with its own `db`. A Step of Take 1 still
/// running when a Rerun started Take 2 (cancelled, in its termination
/// grace) keeps Take 1's Service, and never reaches Take 2's instance;
/// Take 2's Steps reach Take 2's. Take 1's teardown keeps its Service while
/// that Step runs, and removes it once the Step is gone.
/// Kills: one Service per Run that a Rerun's launch took over in place, so
/// the earlier Take's Step reached the Rerun's fresh instance (git-bug
/// 4f40f09).
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn each_take_reaches_its_own_db_while_an_earlier_takes_step_runs() {
    let ns = enter_tier();
    let client = kube_client().await;
    let exec = K8sExecutor::with_client(ns.clone(), client);
    let run = unique_run("svc-takes");
    let rid = RunId(run.clone());
    let h1 = exec
        .launch_service(&rid, 1, "db", &marked_server("take-1"), None)
        .await
        .expect("launch Take 1's db");
    wait_ready(&exec, &h1).await;

    // A Step of Take 1 that asks `db` every second, logging each answer,
    // until the test stops it.
    let cmd = "while true; do \
                 if out=$(wget -q -T 2 -O - http://db:8080/ 2>/dev/null); then \
                   echo \"answer: $out\"; \
                 fi; sleep 1; \
               done";
    let mut spec = busybox_spec(cmd, true);
    spec.uses = vec!["db".to_string()];
    spec.service_take = Some(1);
    let held = exec
        .launch(&step_run_of(&run, "take-1-step"), &spec)
        .await
        .expect("launch the Take 1 Step");
    // It reaches Take 1's db before Take 2 starts (kindnet programs a new
    // Pod's NetworkPolicy a moment after it starts).
    let mut reached = false;
    for _ in 0..180 {
        if step_log(&ns, &held).await.contains("answer: take-1") {
            reached = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(reached, "the Take 1 Step never reached Take 1's db");

    let h2 = exec
        .launch_service(&rid, 2, "db", &marked_server("take-2"), None)
        .await
        .expect("launch Take 2's db");
    wait_ready(&exec, &h2).await;
    assert!(
        !exec.teardown_service(&h1).await.expect("tear down Take 1"),
        "Take 1's Service is kept while its Step runs"
    );
    step_reaches(&exec, &ns, &run, 2, "take-2-step", "take-2").await;

    let log = step_log(&ns, &held).await;
    let answers: Vec<&str> = log.lines().filter(|l| l.starts_with("answer: ")).collect();
    assert!(
        answers.iter().all(|a| *a == "answer: take-1"),
        "the Take 1 Step reached another Take's db; log:\n{log}"
    );

    // The Step stops; once its Pod is gone Take 1's Service goes.
    exec.cancel(&held).await.expect("stop the Take 1 Step");
    let mut gone = false;
    for _ in 0..120 {
        if exec
            .teardown_service(&h1)
            .await
            .expect("tear down Take 1 again")
        {
            gone = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    assert!(gone, "Take 1's Service was kept after its Step stopped");
    exec.teardown_service(&h2).await.expect("tear down Take 2");
}

/// A shared service's Pod carries the operator's placement baseline and
/// default resources on a real API server, and still becomes ready: the
/// baseline's node selector (one the kind node matches), a toleration, a
/// label and an annotation, and the default resources as requests only on
/// its container. The kind node has no taint to tolerate, and tainting the
/// stack's one node would stop every other Pod in it, so this proves what
/// the API server admits and the Pod carries, not the scheduling on a
/// tainted node.
/// Kills: a service Pod created without the operator's placement, which on
/// a cluster whose nodes are all tainted stays Pending (git-bug a61acc9).
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_shared_service_pod_carries_the_placement_baseline() {
    use k8s_openapi::api::core::v1::Pod;
    let ns = enter_tier();
    let client = kube_client().await;
    let placement: scarab_executor_k8s::PlacementConfig =
        serde_json::from_value(serde_json::json!({
            "baseline": {
                "metadata": {
                    "labels": {"team": "ci"},
                    "annotations": {"karpenter.sh/do-not-disrupt": "true"}
                },
                "spec": {
                    "nodeSelector": {"kubernetes.io/os": "linux"},
                    "tolerations": [{"key": "workload-type", "operator": "Equal",
                                     "value": "ci", "effect": "NoSchedule"}]
                }
            },
            "default_resources": {"cpu_millis": 100, "memory_mib": 64}
        }))
        .expect("placement");
    let exec = K8sExecutor::with_client(ns.clone(), client.clone()).with_placement(placement);
    let run = unique_run("svc-placed");
    let h = exec
        .launch_service(&RunId(run), 1, "db", &marked_server("placed"), None)
        .await
        .expect("launch the db");
    wait_ready(&exec, &h).await;

    let pods: kube::Api<Pod> = kube::Api::namespaced(client, &ns);
    let pod = pods.get(&h.0).await.expect("the service Pod");
    let spec = pod.spec.clone().unwrap();
    assert_eq!(
        spec.node_selector.unwrap_or_default()["kubernetes.io/os"],
        "linux"
    );
    assert!(
        spec.tolerations
            .unwrap_or_default()
            .iter()
            .any(|t| t.key.as_deref() == Some("workload-type")),
        "the baseline's toleration"
    );
    let labels = pod.metadata.labels.clone().unwrap_or_default();
    assert_eq!(labels.get("team").map(String::as_str), Some("ci"));
    assert!(
        labels.contains_key("scarab.io/shared-service"),
        "{labels:?}"
    );
    assert_eq!(
        pod.metadata.annotations.unwrap_or_default()["karpenter.sh/do-not-disrupt"],
        "true"
    );
    let resources = spec.containers[0].resources.clone().unwrap_or_default();
    assert_eq!(resources.requests.unwrap_or_default()["memory"].0, "64Mi");
    assert_eq!(resources.limits, None, "requests only");

    exec.teardown_service(&h).await.expect("tear down the db");
}
