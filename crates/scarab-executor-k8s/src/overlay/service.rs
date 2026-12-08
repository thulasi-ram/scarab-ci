//! The operator's placement layers on a shared service's Pod (ADR-0058,
//! git-bug a61acc9): the same merge and checks as a step Pod, with the parts
//! a long-lived service Pod may not take left out or refused.

use super::{json_str, merge_layer, PlacementError, ScarabOwned};
use crate::names::{SERVICE_POD_CONTAINER, STEP_CONTAINER};
use crate::placement::PlacementConfig;
use crate::resources::service_container_resources;
use k8s_openapi::api::core::v1::Pod;

/// Apply the operator layers to a shared service's Pod (ADR-0058), as
/// [`apply_placement`](super::apply_placement) does to a step Pod (git-bug
/// a61acc9): the operator's `default_resources` on the `service` container
/// as requests only ([`service_container_resources`]), then the placement
/// baseline and the `default: true` profile, each merged and checked as for a step Pod.
/// Without them a service Pod on a cluster whose nodes are all tainted
/// never schedules.
///
/// A service names no placement profile, and has no `k8s_overlay` and no
/// `resources` of its own, so these are the only layers. Some parts of each
/// layer are left out ([`service_layer`]):
///
/// - `serviceAccountName`, `serviceAccount` and
///   `automountServiceAccountToken`. The service runs an image the Pipeline
///   names (`postgres:16`), and needs no Kubernetes or cloud identity. A
///   webhook such as EKS's IRSA or Pod Identity gives a Pod the cloud role
///   of its ServiceAccount whether or not the token is mounted, so a
///   layer's ServiceAccount with a role would give that role to the
///   service image. The Pod runs under the namespace's `default`
///   ServiceAccount, which places it the same way: scheduling does not
///   read the ServiceAccount. An image pull secret the operator needs goes
///   in the layer's `imagePullSecrets`, which the service Pod gets.
/// - `restartPolicy`: a step Pod runs once, a service runs until its Run
///   ends, so the service Pod keeps the `Always` it was built with.
/// - `activeDeadlineSeconds`, which would stop the service while Steps use
///   it, and `readinessGates`: the service is ready when its readiness
///   probe passes, and a gate nothing sets would keep it from being ready.
///   A baseline may set both for step Pods.
/// - a `scarab.io/` label the service Pod was not built with. Its Service
///   and NetworkPolicy select the Pod by those labels, and a launch and a
///   teardown find it by them: `scarab.io/service`, for one, would make an
///   older binary's Service select the Pod, and a teardown read the wrong
///   service off it. A label the Pod was built with stays in the layer, so
///   a change to it is refused below.
/// - the `spec.containers` entries named `step`: they change the step
///   container, which a service Pod does not have. Merged, they would add a
///   container with no image.
///
/// Left out rather than refused, so a layer that is valid for step Pods
/// does not fail every shared service. Refused ([`service_pod_kept`]): a
/// layer that changes what [`ScarabOwned`] holds, the Pod's name or
/// namespace, or one of the labels it was built with; and one that sets
/// `hostNetwork: true`, which puts the Pod outside its NetworkPolicy (a
/// step Pod that uses a service refuses it too). Each is the operator's
/// config, which no retry changes: the launch refuses the service with the
/// reason, and the service fails at once.
pub(crate) fn apply_service_placement(
    mut pod: Pod,
    placement: &PlacementConfig,
) -> Result<Pod, PlacementError> {
    if let Some(resources) = service_container_resources(&placement.default_resources) {
        if let Some(c) = pod.spec.as_mut().and_then(|s| {
            s.containers
                .iter_mut()
                .find(|c| c.name == SERVICE_POD_CONTAINER)
        }) {
            c.resources = Some(resources);
        }
    }
    let built_meta = pod.metadata.clone();
    let built_labels = built_meta.labels.clone().unwrap_or_default();
    let service_layer = |layer: &serde_json::Value| service_layer(layer, &built_labels);
    let mut layers: Vec<(String, serde_json::Value)> = Vec::new();
    if let Some(base) = placement.baseline.as_ref().and_then(service_layer) {
        layers.push(("the placement baseline".to_string(), base));
    }
    if let Some(profile) = placement.default_profile() {
        if let Some(k8s) = profile.k8s.as_ref().and_then(service_layer) {
            layers.push((format!("placement_profile `{}`", profile.name), k8s));
        }
    }
    if layers.is_empty() {
        return Ok(pod);
    }
    let mut pod_value = serde_json::to_value(&pod).map_err(|e| format!("pod encode: {e}"))?;
    let built = ScarabOwned::of(&pod_value);
    for (source, layer) in &layers {
        pod = merge_layer(&mut pod_value, &built, source, layer, None)?;
        service_pod_kept(source, &built_meta, &pod)?;
    }
    Ok(pod)
}

/// An operator layer as a shared service's Pod gets it
/// ([`apply_service_placement`]): without the ServiceAccount fields,
/// `restartPolicy`, `activeDeadlineSeconds`, `readinessGates`, the
/// `scarab.io/` labels not in `built_labels`, and the entries for the
/// `step` container. `None` when there is nothing to merge.
fn service_layer(
    layer: &serde_json::Value,
    built_labels: &std::collections::BTreeMap<String, String>,
) -> Option<serde_json::Value> {
    if layer.is_null() {
        return None;
    }
    let mut layer = layer.clone();
    if let Some(labels) = layer
        .pointer_mut("/metadata/labels")
        .and_then(serde_json::Value::as_object_mut)
    {
        labels.retain(|k, _| !k.starts_with(SCARAB_LABEL_PREFIX) || built_labels.contains_key(k));
    }
    if let Some(spec) = layer
        .get_mut("spec")
        .and_then(serde_json::Value::as_object_mut)
    {
        for key in [
            "serviceAccountName",
            "serviceAccount",
            "automountServiceAccountToken",
            "restartPolicy",
            "activeDeadlineSeconds",
            "readinessGates",
        ] {
            spec.remove(key);
        }
        let mut no_containers_left = false;
        if let Some(containers) = spec
            .get_mut("containers")
            .and_then(serde_json::Value::as_array_mut)
        {
            containers.retain(|c| json_str(c, "name") != Some(STEP_CONTAINER));
            no_containers_left = containers.is_empty();
        }
        if no_containers_left {
            spec.remove("containers");
        }
    }
    Some(layer)
}

/// The label prefix Scarab selects and finds its objects by. A layer's
/// label under it that a shared service's Pod was not built with is left
/// out ([`service_layer`]).
const SCARAB_LABEL_PREFIX: &str = "scarab.io/";

/// Refuse a shared service's Pod whose layer `source` changed what its
/// Service, NetworkPolicy, launch and teardown rely on (see
/// [`apply_service_placement`]).
fn service_pod_kept(
    source: &str,
    built: &k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta,
    placed: &Pod,
) -> Result<(), String> {
    if placed.metadata.name != built.name || placed.metadata.namespace != built.namespace {
        return Err(format!(
            "{source} sets `metadata.name` or `metadata.namespace`; Scarab names a shared \
             service's Pod, and a placement layer may not change it"
        ));
    }
    let labels = placed.metadata.labels.clone().unwrap_or_default();
    let built_labels = built.labels.clone().unwrap_or_default();
    for (key, value) in &built_labels {
        if labels.get(key) != Some(value) {
            return Err(format!(
                "{source} removes or changes label `{key}` on a shared service's Pod; the \
                 service's Service and NetworkPolicy select the Pod by its labels, so a \
                 placement layer may not change one"
            ));
        }
    }
    let Some(spec) = placed.spec.as_ref() else {
        return Ok(());
    };
    if spec.host_network == Some(true) {
        return Err(format!(
            "{source} sets `hostNetwork: true`; a shared service's Pod on the host network is \
             outside its NetworkPolicy, so Pods of other Runs could reach it. Remove \
             `hostNetwork` from {source}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::placement::PlacementConfig;

    /// The baseline of the dg1 report (git-bug a61acc9): a pool taint
    /// tolerated, a node selector, the do-not-disrupt annotation, a
    /// ServiceAccount and a change to the step container, with default
    /// resources.
    fn tainted_pool_placement() -> PlacementConfig {
        PlacementConfig {
            baseline: Some(serde_json::json!({
                "metadata": {
                    "labels": {"team": "ci"},
                    "annotations": {"karpenter.sh/do-not-disrupt": "true"}
                },
                "spec": {
                    "tolerations": [{"key": "workload-type", "operator": "Equal",
                                     "value": "ci", "effect": "NoSchedule"}],
                    "nodeSelector": {"workload-type": "ci"},
                    "serviceAccountName": "ci-runner",
                    "automountServiceAccountToken": true,
                    "restartPolicy": "Never",
                    "imagePullSecrets": [{"name": "mirror"}],
                    "containers": [{"name": "step", "env": [{"name": "X", "value": "1"}]}]
                }
            })),
            // With limits, which a service never gets (GH 286).
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(500),
                memory_mib: Some(1024),
                cpu_limit_millis: Some(1000),
                memory_limit_mib: Some(2048),
            },
            profiles: vec![
                scarab_pipeline::PlacementProfile {
                    name: "amd64".into(),
                    default: true,
                    k8s: Some(serde_json::json!({"spec": {
                        "nodeSelector": {"kubernetes.io/arch": "amd64"},
                        "serviceAccountName": "pusher"
                    }})),
                    registry_auth_only: false,
                },
                scarab_pipeline::PlacementProfile {
                    name: "gpu".into(),
                    default: false,
                    k8s: Some(serde_json::json!({"spec": {"nodeSelector": {"gpu": "a100"}}})),
                    registry_auth_only: false,
                },
            ],
            ..Default::default()
        }
    }

    fn postgres() -> scarab_pipeline::ServiceSpec {
        scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            run_as_user: Some(999),
            ..Default::default()
        }
    }

    /// A shared service's Pod gets the operator's baseline, the default
    /// profile and the default resources as requests, and keeps what Scarab
    /// built: its labels, its one `service` container with its security
    /// context, its `Always` restart policy and no API token. It gets no
    /// ServiceAccount from either layer, no limits, and no change a layer
    /// makes to the step container.
    /// Kills: a service Pod created without the baseline, which never
    /// schedules on a cluster whose nodes are all tainted (git-bug a61acc9);
    /// one that runs the service image under a layer's ServiceAccount; one
    /// whose memory limit is a step's default, which OOM-kills a database
    /// that needs more; and one the baseline's `restartPolicy: Never` stops
    /// for good when its container exits.
    #[test]
    fn a_service_pod_gets_the_baseline_and_default_resources_and_keeps_its_own() {
        use crate::pod::services::build_service_pod;
        let built = build_service_pod("run-1", "db", 1, "ns", &postgres());
        let placed = super::apply_service_placement(built.clone(), &tainted_pool_placement())
            .expect("placed");

        let ps = placed.spec.clone().unwrap();
        let tolerations = ps.tolerations.unwrap_or_default();
        assert!(
            tolerations
                .iter()
                .any(|t| t.key.as_deref() == Some("workload-type")
                    && t.value.as_deref() == Some("ci")),
            "{tolerations:?}"
        );
        let selector = ps.node_selector.unwrap();
        assert_eq!(selector["workload-type"], "ci");
        assert_eq!(
            selector["kubernetes.io/arch"], "amd64",
            "the default profile"
        );
        assert!(
            !selector.contains_key("gpu"),
            "a profile that is not the default"
        );
        assert_eq!(ps.restart_policy.as_deref(), Some("Always"));
        assert_eq!(ps.image_pull_secrets.unwrap()[0].name.as_str(), "mirror");
        let annotations = placed.metadata.annotations.clone().unwrap();
        assert_eq!(annotations["karpenter.sh/do-not-disrupt"], "true");
        let labels = placed.metadata.labels.clone().unwrap();
        assert_eq!(labels["team"], "ci");
        for (key, value) in built.metadata.labels.clone().unwrap() {
            assert_eq!(labels.get(&key), Some(&value), "label {key}");
        }
        assert_eq!(ps.service_account_name, None);
        assert_eq!(ps.service_account, None);
        assert_eq!(ps.automount_service_account_token, Some(false));

        let names: Vec<&str> = ps.containers.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["service"]);
        let service = &ps.containers[0];
        let resources = service.resources.clone().expect("default resources");
        assert_eq!(resources.requests.as_ref().unwrap()["cpu"].0, "500m");
        assert_eq!(resources.requests.as_ref().unwrap()["memory"].0, "1024Mi");
        assert_eq!(resources.limits, None, "requests only");
        let built_container = &built.spec.as_ref().unwrap().containers[0];
        assert_eq!(service.security_context, built_container.security_context);
        assert_eq!(service.env, built_container.env);
        assert_eq!(
            ps.security_context,
            built.spec.as_ref().unwrap().security_context
        );
    }

    /// The operator's baseline or default profile may not change what a
    /// shared service's Service and NetworkPolicy select its Pod by, put
    /// the Pod on the host network, outside its NetworkPolicy, or change the
    /// `service` container. Each is refused with the reason and the layer,
    /// as `Refused`, which fails the service at once.
    /// Kills: a baseline label that moved the service Pod out of its
    /// Service's selector, or into another Run's.
    #[test]
    fn a_baseline_may_not_change_a_service_pods_labels_or_network() {
        use crate::pod::services::build_service_pod;
        let refusal = |baseline: serde_json::Value| {
            let placement = PlacementConfig {
                baseline: Some(baseline),
                ..Default::default()
            };
            let built = build_service_pod("run-1", "db", 1, "ns", &postgres());
            let text = super::apply_service_placement(built, &placement)
                .unwrap_err()
                .to_string();
            assert!(text.starts_with("the placement baseline "), "{text}");
            text
        };
        for (baseline, names) in [
            (
                serde_json::json!({"metadata": {"labels": {"scarab.io/run": "run-2"}}}),
                "`scarab.io/run`",
            ),
            (
                serde_json::json!({"metadata": {"labels": {"scarab.io/shared-service": null}}}),
                "`scarab.io/shared-service`",
            ),
            (
                serde_json::json!({"metadata": {"labels": {"scarab.io/take": "2"}}}),
                "`scarab.io/take`",
            ),
            (
                serde_json::json!({"metadata": {"name": "other"}}),
                "`metadata.name`",
            ),
            (
                serde_json::json!({"spec": {"hostNetwork": true}}),
                "hostNetwork",
            ),
            (
                serde_json::json!({"spec": {"containers": [
                    {"name": "service", "securityContext": {"privileged": true}}
                ]}}),
                "container `service`",
            ),
        ] {
            let err = refusal(baseline.clone());
            assert!(err.contains(names), "{baseline}: {err}");
        }

        // The default profile is checked as the baseline is, and named.
        let placement = PlacementConfig {
            profiles: vec![scarab_pipeline::PlacementProfile {
                name: "base".into(),
                default: true,
                k8s: Some(serde_json::json!({"spec": {"hostNetwork": true}})),
                registry_auth_only: false,
            }],
            ..Default::default()
        };
        let built = build_service_pod("run-1", "db", 1, "ns", &postgres());
        let err = super::apply_service_placement(built, &placement)
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("placement_profile `base` sets `hostNetwork: true`"),
            "{err}"
        );
    }

    /// What a baseline valid for step Pods sets and a shared service's Pod
    /// may not take is left out, and the rest of the layer applies: a
    /// deadline, a readiness gate, and a `scarab.io/` label the Pod was not
    /// built with. Empty `readinessGates` are accepted too.
    /// Kills: a baseline with `activeDeadlineSeconds`, `readinessGates` or a
    /// `scarab.io/` label that fails every shared service on upgrade; and
    /// an added `scarab.io/service` that reaches the Pod, which makes a
    /// teardown read the wrong service off it.
    #[test]
    fn a_service_pod_leaves_out_what_a_long_lived_pod_may_not_take() {
        use crate::pod::services::build_service_pod;
        for gates in [
            serde_json::json!([{"conditionType": "example.com/ready"}]),
            serde_json::json!([]),
        ] {
            let placement = PlacementConfig {
                baseline: Some(serde_json::json!({
                    "metadata": {"labels": {
                        "team": "ci",
                        "scarab.io/service": "other",
                        "scarab.io/x": "1"
                    }},
                    "spec": {
                        "activeDeadlineSeconds": 3600,
                        "readinessGates": gates,
                        "nodeSelector": {"workload-type": "ci"}
                    }
                })),
                ..Default::default()
            };
            let built = build_service_pod("run-1", "db", 1, "ns", &postgres());
            let placed = super::apply_service_placement(built.clone(), &placement)
                .unwrap_or_else(|e| panic!("{gates}: {e}"));
            let labels = placed.metadata.labels.clone().unwrap();
            assert_eq!(labels, {
                let mut want = built.metadata.labels.clone().unwrap();
                want.insert("team".into(), "ci".into());
                want
            });
            let ps = placed.spec.unwrap();
            assert_eq!(ps.active_deadline_seconds, None);
            assert_eq!(ps.readiness_gates, None);
            assert_eq!(ps.node_selector.unwrap()["workload-type"], "ci");
        }
    }
}
