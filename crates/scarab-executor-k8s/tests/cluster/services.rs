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
async fn step_reaches(exec: &K8sExecutor, ns: &str, run: &str, step: &str, mark: &str) {
    let cmd = format!(
        "i=0; while [ $i -lt 30 ]; do \
           if out=$(wget -q -T 2 -O - http://db:8080/); then \
             echo \"db answered: $out\"; [ \"$out\" = {mark} ] && exit 0; exit 3; \
           fi; i=$((i+1)); sleep 1; \
         done; echo 'db never answered'; exit 4"
    );
    let mut spec = busybox_spec(&cmd, true);
    spec.uses = vec!["db".to_string()];
    spec.service_take = Some(1);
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
        .launch_service(&RunId(a.clone()), 1, "db", &marked_server("from-a"))
        .await
        .expect("launch Run A's db");
    let hb = exec
        .launch_service(&RunId(b.clone()), 1, "db", &marked_server("from-b"))
        .await
        .expect("launch Run B's db");
    wait_ready(&exec, &ha).await;
    wait_ready(&exec, &hb).await;

    step_reaches(&exec, &ns, &a, "use-db", "from-a").await;
    step_reaches(&exec, &ns, &b, "use-db", "from-b").await;

    // Run A ends: its teardown leaves Run B's Service alone.
    exec.teardown_service(&ha)
        .await
        .expect("tear down Run A's db");
    step_reaches(&exec, &ns, &b, "use-db-again", "from-b").await;

    exec.teardown_service(&hb)
        .await
        .expect("tear down Run B's db");
}
