//! The chart's NetworkPolicy for the node metadata service (git-bug dc03e80)
//! on a real cluster, against Pods the executor made.

use crate::support::{
    busybox_spec, enter_tier, kube_client, step_run_of, terminal_with_log, tier_var, unique_run,
};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{DeleteParams, PostParams};
use scarab_engine::ports::ExecState;
use scarab_engine::{Executor, StepSpec};
use scarab_executor_k8s::{K8sExecutor, PlacementConfig};
use serde_json::json;

/// A Step does not reach an address the policy lists, and still reaches the
/// server and the Data Depot; a Step of an org the operator named reaches it.
/// The listed address is this host's, where the test listens: kind has no
/// metadata service. The two policies are the chart's
/// (`templates/networkpolicy-node-metadata.yaml`, checked by
/// `scripts/chart_render_check.sh`) with that address in the list and this
/// Run's id in the selector, so the suite's other Pods keep reaching the
/// host.
/// Kills: an executor label the chart's policy does not select, and an
/// allow-all rule that cuts a Step off from the cluster's own Services.
#[tokio::test]
#[ignore = "requires a dev kubernetes cluster; opt in with SCARAB_TEST_KUBE=1"]
async fn a_step_reaches_a_closed_address_only_for_a_named_org() {
    let ns = enter_tier();
    let client = kube_client().await;
    let host = tier_var("SCARAB_E2E_POD_HOST_IP");
    let depot = tier_var("SCARAB_TEST_WORKSPACE_POD_URL");
    let user = tier_var("SCARAB_TEST_SERVER_USER");
    let (server_ns, server) = user
        .strip_prefix("system:serviceaccount:")
        .and_then(|u| u.split_once(':'))
        .expect("the server's ServiceAccount");
    let server = format!("http://{server}.{server_ns}.svc");
    // The kernel completes a connection nothing accepts, so the listener only
    // has to live as long as the Steps.
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let run = unique_run("node-metadata");
    let exec =
        K8sExecutor::with_client(ns.clone(), client.clone()).with_placement(PlacementConfig {
            node_metadata_orgs: vec!["acme".into()],
            ..Default::default()
        });
    let policies: kube::Api<NetworkPolicy> = kube::Api::namespaced(client, &ns);
    let policy = |suffix: &str, label: serde_json::Value, egress: serde_json::Value| {
        let mut labels = json!({"app.kubernetes.io/managed-by": "scarab", "scarab.io/run": run});
        labels
            .as_object_mut()
            .unwrap()
            .extend(label.as_object().unwrap().clone());
        serde_json::from_value::<NetworkPolicy>(json!({
            "metadata": {"name": format!("{run}-{suffix}")},
            "spec": {
                "podSelector": {"matchLabels": labels},
                "policyTypes": ["Egress"],
                "egress": egress
            }
        }))
        .unwrap()
    };
    let closed = policy(
        "closed",
        json!({}),
        json!([{"to": [
            {"ipBlock": {"cidr": "0.0.0.0/0", "except": [format!("{host}/32")]}},
            {"ipBlock": {"cidr": "::/0"}},
            {"namespaceSelector": {}}
        ]}]),
    );
    let open = policy(
        "open",
        json!({"scarab.io/node-metadata": "allowed"}),
        json!([{}]),
    );
    for p in [&closed, &open] {
        policies.create(&PostParams::default(), p).await.unwrap();
    }

    // kindnet programs a new Pod's policy a moment after the Pod starts, so
    // each script waits for its answer to hold: five attempts in a row, a
    // second apart.
    let probe = |want: &str| {
        format!(
            "same=0; n=0; while [ $same -lt 5 ]; do \
               if nc -z -w 1 {host} {port}; then got=open; else got=closed; fi; \
               if [ $got = {want} ]; then same=$((same+1)); else same=0; fi; \
               n=$((n+1)); [ $n -lt 40 ] || {{ echo \"the host stays $got\"; exit 1; }}; \
               sleep 1; \
             done; \
             for u in {depot}/healthz {server}/healthz; do \
               wget -q -T 10 -O /dev/null $u || {{ echo \"no answer from $u\"; exit 1; }}; \
             done"
        )
    };
    let spec = |org: &str, want: &str| StepSpec {
        org: Some(org.into()),
        ..busybox_spec(&probe(want), true)
    };
    let steps = [("other", "closed"), ("acme", "open")];
    let mut handles = Vec::new();
    for (org, want) in steps {
        let step = step_run_of(&run, org);
        handles.push(exec.launch(&step, &spec(org, want)).await.expect("launch"));
    }
    let mut ended = Vec::new();
    for h in &handles {
        ended.push(terminal_with_log(&exec, &ns, h, 180).await);
    }
    for p in [&closed, &open] {
        let name = p.metadata.name.as_deref().unwrap();
        let _ = policies.delete(name, &DeleteParams::default()).await;
    }
    drop(listener);
    for ((org, want), (state, log)) in steps.iter().zip(ended) {
        assert_eq!(
            state,
            Some(ExecState::Succeeded),
            "a Step of `{org}` should find the host {want}; {log}"
        );
    }
}
