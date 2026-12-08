//! Node stickiness (GH 287): a step with one upstream step prefers the node
//! the upstream's Pod ran on.
//!
//! The node is read from the upstream's Pod (`spec.nodeName` of its latest
//! Succeeded Pod), found by the run and step labels every step Pod carries.
//! Nothing is stored: when the Pod is gone, the node is unknown and the step
//! gets no preference. The preference is soft; the scheduler still places the
//! Pod anywhere its other constraints allow.

use crate::names::sanitize_label;
use crate::placement::PlacementConfig;
use k8s_openapi::api::core::v1::{
    Affinity, NodeAffinity, NodeSelectorRequirement, NodeSelectorTerm, Pod, PreferredSchedulingTerm,
};
use scarab_engine::StepRun;

/// The weight of the preference: half of the 1-100 range, so an operator's
/// own preferred terms can outweigh it.
const PREFERENCE_WEIGHT: i32 = 50;

/// The label selector for the Pods of the step's one upstream, or `None` when
/// the step gets no preference: the operator turned it off, or the step has
/// no upstream or several (a fan-in has no one node to prefer).
pub(crate) fn upstream_selector(placement: &PlacementConfig, step: &StepRun) -> Option<String> {
    if !placement.prefer_upstream_node {
        return None;
    }
    let [upstream] = step.needs.as_slice() else {
        return None;
    };
    Some(format!(
        "scarab.io/run={},scarab.io/step={}",
        sanitize_label(&step.run.0),
        sanitize_label(&upstream.0)
    ))
}

/// The node of the newest Succeeded Pod among `pods` that was bound to one.
pub(crate) fn node_of_latest_success(pods: &[Pod]) -> Option<String> {
    pods.iter()
        .filter(|p| p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Succeeded"))
        .filter_map(|p| {
            let node = p
                .spec
                .as_ref()?
                .node_name
                .as_deref()
                .filter(|n| !n.is_empty())?;
            Some((p.metadata.creation_timestamp.as_ref().map(|t| t.0), node))
        })
        .max_by_key(|(created, _)| *created)
        .map(|(_, node)| node.to_string())
}

/// `pod` with a preferred node-affinity term for `node` added to its
/// affinity. An affinity the baseline, a profile or the step's overlay set is
/// kept: the term is appended to its preferred terms.
pub(crate) fn prefer_node(mut pod: Pod, node: &str) -> Pod {
    let term = PreferredSchedulingTerm {
        weight: PREFERENCE_WEIGHT,
        preference: NodeSelectorTerm {
            match_expressions: Some(vec![NodeSelectorRequirement {
                key: "kubernetes.io/hostname".into(),
                operator: "In".into(),
                values: Some(vec![node.to_string()]),
            }]),
            match_fields: None,
        },
    };
    let spec = pod.spec.get_or_insert_with(Default::default);
    let affinity: &mut Affinity = spec.affinity.get_or_insert_with(Default::default);
    let node_affinity: &mut NodeAffinity =
        affinity.node_affinity.get_or_insert_with(Default::default);
    node_affinity
        .preferred_during_scheduling_ignored_during_execution
        .get_or_insert_with(Vec::new)
        .push(term);
    pod
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{busybox, pod_for, step_with_attempt};
    use scarab_engine::StepId;
    use serde_json::json;

    fn step_needing(needs: &[&str]) -> StepRun {
        let mut s = step_with_attempt("run-1", "test", "1");
        s.needs = needs.iter().map(|n| StepId((*n).into())).collect();
        s
    }

    fn pod_on(node: Option<&str>, phase: &str, created: &str) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": "p", "creationTimestamp": created },
            "spec": { "nodeName": node, "containers": [{ "name": "step", "image": "i" }] },
            "status": { "phase": phase },
        }))
        .unwrap()
    }

    fn preferred(pod: &Pod) -> Vec<PreferredSchedulingTerm> {
        pod.spec
            .as_ref()
            .and_then(|s| s.affinity.as_ref())
            .and_then(|a| a.node_affinity.as_ref())
            .and_then(|n| {
                n.preferred_during_scheduling_ignored_during_execution
                    .clone()
            })
            .unwrap_or_default()
    }

    #[test]
    fn one_upstream_selects_that_steps_pods() {
        let sel = upstream_selector(&PlacementConfig::default(), &step_needing(&["build"]));
        assert_eq!(
            sel.as_deref(),
            Some("scarab.io/run=run-1,scarab.io/step=build")
        );
    }

    #[test]
    fn a_fan_in_or_a_root_step_selects_nothing() {
        let placement = PlacementConfig::default();
        assert!(upstream_selector(&placement, &step_needing(&["a", "b"])).is_none());
        assert!(upstream_selector(&placement, &step_needing(&[])).is_none());
    }

    #[test]
    fn the_operator_can_turn_it_off() {
        let placement: PlacementConfig =
            serde_json::from_value(json!({ "prefer_upstream_node": false })).unwrap();
        assert!(upstream_selector(&placement, &step_needing(&["build"])).is_none());
        let on: PlacementConfig = serde_json::from_value(json!({})).unwrap();
        assert!(on.prefer_upstream_node, "on unless the file says false");
    }

    #[test]
    fn the_node_is_read_from_the_newest_succeeded_pod() {
        let pods = [
            pod_on(Some("node-old"), "Succeeded", "2026-12-08T10:00:00Z"),
            pod_on(Some("node-new"), "Succeeded", "2026-12-08T11:00:00Z"),
            pod_on(Some("node-failed"), "Failed", "2026-12-08T12:00:00Z"),
        ];
        assert_eq!(node_of_latest_success(&pods).as_deref(), Some("node-new"));
    }

    #[test]
    fn an_unknown_node_is_none() {
        assert_eq!(node_of_latest_success(&[]), None);
        let unbound = [pod_on(None, "Succeeded", "2026-12-08T10:00:00Z")];
        assert_eq!(node_of_latest_success(&unbound), None);
        let running = [pod_on(Some("n"), "Running", "2026-12-08T10:00:00Z")];
        assert_eq!(node_of_latest_success(&running), None);
    }

    #[test]
    fn the_preferred_term_names_the_hostname_at_weight_50() {
        let pod = prefer_node(pod_for(&busybox()), "node-1");
        let terms = preferred(&pod);
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].weight, 50);
        let req = &terms[0].preference.match_expressions.as_ref().unwrap()[0];
        assert_eq!(req.key, "kubernetes.io/hostname");
        assert_eq!(req.operator, "In");
        assert_eq!(req.values.as_deref(), Some(&["node-1".to_string()][..]));
    }

    #[test]
    fn a_profile_affinity_is_kept() {
        let mut pod = pod_for(&busybox());
        pod.spec.as_mut().unwrap().affinity = serde_json::from_value(json!({
            "nodeAffinity": {
                "requiredDuringSchedulingIgnoredDuringExecution": { "nodeSelectorTerms": [
                    { "matchExpressions": [{ "key": "pool", "operator": "In", "values": ["ci"] }] }
                ]},
                "preferredDuringSchedulingIgnoredDuringExecution": [
                    { "weight": 10, "preference": { "matchExpressions": [
                        { "key": "zone", "operator": "In", "values": ["a"] }
                    ]}}
                ]
            },
            "podAntiAffinity": {}
        }))
        .unwrap();
        let pod = prefer_node(pod, "node-1");
        let affinity = pod.spec.unwrap().affinity.unwrap();
        let node_affinity = affinity.node_affinity.unwrap();
        assert!(node_affinity
            .required_during_scheduling_ignored_during_execution
            .is_some());
        assert!(affinity.pod_anti_affinity.is_some());
        let terms = node_affinity
            .preferred_during_scheduling_ignored_during_execution
            .unwrap();
        assert_eq!(
            terms.iter().map(|t| t.weight).collect::<Vec<_>>(),
            vec![10, 50]
        );
    }
}
