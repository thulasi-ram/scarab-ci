//! The orgs whose Pods the operator lets reach the cloud's node metadata
//! service (git-bug dc03e80). That service hands the cloud role of the node
//! to any Pod that asks, and every Step on the node would share it. The
//! chart's NetworkPolicy closes its addresses to every Pod Scarab makes for a
//! Run; a second one opens them to the Pods that carry
//! [`NODE_METADATA_LABEL`], which only this module sets.

use super::PlacementConfig;
use k8s_openapi::api::core::v1::Pod;
use std::collections::BTreeMap;

/// The label the chart's NetworkPolicy for the orgs the operator named
/// selects. Its key and value are the chart's too
/// (`templates/networkpolicy-node-metadata.yaml`).
pub(crate) const NODE_METADATA_LABEL: &str = "scarab.io/node-metadata";
const ALLOWED: &str = "allowed";

impl PlacementConfig {
    /// Label `pod`, made for a Run of `org`, when the operator named that
    /// org, and take the label off any other. Called once every placement
    /// layer is merged, so a layer decides nothing about it. An org name is
    /// one org in any case, as a forge reads it. A Run of no repository has
    /// no org and is never labelled.
    pub(crate) fn mark_node_metadata(&self, pod: &mut Pod, org: Option<&str>) {
        let named = |org: &str| {
            self.node_metadata_orgs
                .iter()
                .any(|o| o.eq_ignore_ascii_case(org))
        };
        if org.is_some_and(named) {
            pod.metadata
                .labels
                .get_or_insert_with(BTreeMap::new)
                .insert(NODE_METADATA_LABEL.to_string(), ALLOWED.to_string());
        } else if let Some(labels) = pod.metadata.labels.as_mut() {
            labels.remove(NODE_METADATA_LABEL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::{apply_placement, apply_service_placement};
    use crate::pod::services::build_service_pod;
    use crate::test_support::{busybox, pod_for};
    use scarab_engine::StepSpec;
    use serde_json::json;

    fn placement(baseline: serde_json::Value) -> PlacementConfig {
        PlacementConfig {
            baseline: Some(baseline),
            node_metadata_orgs: vec!["Acme".into()],
            ..Default::default()
        }
    }

    fn of_org(org: Option<&str>) -> StepSpec {
        StepSpec {
            org: org.map(str::to_string),
            ..busybox()
        }
    }

    fn labels(pod: &Pod) -> BTreeMap<String, String> {
        pod.metadata.labels.clone().unwrap_or_default()
    }

    fn marked(pod: &Pod) -> Option<String> {
        labels(pod).remove(NODE_METADATA_LABEL)
    }

    /// The step Pod and the shared service Pod of an org the operator named
    /// carry the label, whatever the case of the name, with and without a
    /// placement layer; those of another org and of a Run with no org do not.
    /// Every one carries the labels the chart closes the service by.
    #[test]
    fn only_the_pods_of_a_named_org_are_labelled() {
        for baseline in [
            json!(null),
            json!({"spec": {"nodeSelector": {"pool": "ci"}}}),
        ] {
            let config = placement(baseline);
            for (org, want) in [
                (Some("acme"), Some("allowed".to_string())),
                (Some("ACME"), Some("allowed".to_string())),
                (Some("acme-labs"), None),
                (None, None),
            ] {
                let spec = of_org(org);
                let step = apply_placement(pod_for(&spec), "s", &spec, &config).unwrap();
                assert_eq!(marked(&step), want, "step of {org:?}");
                let built = build_service_pod("run-1", "db", 1, "ns", &Default::default());
                let service = apply_service_placement(built, &config, org).unwrap();
                assert_eq!(marked(&service), want, "service of {org:?}");
                // What the chart's blocking policy selects both Pods by.
                for pod in [&step, &service] {
                    let labels = labels(pod);
                    assert_eq!(labels["app.kubernetes.io/managed-by"], "scarab");
                    assert_eq!(labels["scarab.io/run"], "run-1");
                }
            }
        }
    }

    /// No operator layer sets the label for an org that is not named or
    /// takes it from one that is, and none takes away the labels the
    /// blocking policy selects a step Pod by. A step author's overlay may
    /// not touch a `scarab.io/` label at all, whatever the operator lists.
    #[test]
    fn no_placement_layer_sets_or_removes_the_label() {
        let sets = placement(json!({"metadata": {"labels": {
            NODE_METADATA_LABEL: ALLOWED,
            "team": "ci"
        }}}));
        let other = of_org(Some("other"));
        let step = apply_placement(pod_for(&other), "s", &other, &sets).unwrap();
        assert_eq!(marked(&step), None);
        assert_eq!(labels(&step)["team"], "ci");
        let built = build_service_pod("run-1", "db", 1, "ns", &Default::default());
        let service = apply_service_placement(built, &sets, Some("other")).unwrap();
        assert_eq!(marked(&service), None);

        let removes = placement(json!({"metadata": {"labels": {
            NODE_METADATA_LABEL: null,
            "scarab.io/run": null,
            "app.kubernetes.io/managed-by": "other"
        }}}));
        let acme = of_org(Some("acme"));
        let built = pod_for(&acme);
        let mut want = labels(&built);
        want.insert(NODE_METADATA_LABEL.into(), ALLOWED.into());
        let step = apply_placement(built, "s", &acme, &removes).unwrap();
        assert_eq!(labels(&step), want);

        let mut config = placement(json!(null));
        config.author_overlay =
            serde_json::from_value(json!({"label_keys": ["scarab.io/*"]})).unwrap();
        let author = StepSpec {
            k8s_overlay: Some(json!({"metadata": {"labels": {NODE_METADATA_LABEL: ALLOWED}}})),
            ..other
        };
        let err = apply_placement(pod_for(&author), "s", &author, &config)
            .unwrap_err()
            .to_string();
        assert!(err.contains(NODE_METADATA_LABEL), "{err}");
    }
}
