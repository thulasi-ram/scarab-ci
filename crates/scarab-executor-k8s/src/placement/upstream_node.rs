//! Node stickiness (GH 287): a step with one upstream step prefers the node
//! the upstream's Pod ran on.
//!
//! The node is read from the upstream's Pod (`spec.nodeName` of its latest
//! Succeeded Pod), found by the run, step and attempt labels every step Pod
//! carries. Nothing is stored: when the Pod is gone, the node is unknown and
//! the step gets no preference. The preference is soft; the scheduler still
//! places the Pod anywhere its other constraints allow.
//!
//! An upstream whose step container had a privileged grant gives no
//! preference: it can have left a process on its node that reads the Secrets
//! of the next Pod there (git-bug 625c337).
//!
//! The only gain is the node's image cache: a step Pod fetches its workspace
//! from the Depot, so no files are node-local. The executor does not know
//! whether an upstream is a gate, so a gate as the sole upstream costs one
//! LIST that finds no Pod and gives no preference.

use super::privileged_only::privileged_grants;
use super::PlacementConfig;
use crate::names::{pod_name_for, sanitize_label, STEP_CONTAINER};
use k8s_openapi::api::core::v1::{
    Affinity, NodeAffinity, NodeSelectorRequirement, NodeSelectorTerm, Pod, PreferredSchedulingTerm,
};
use kube::api::{Api, ListParams};
use scarab_engine::StepRun;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The weight of the preference: half of the 1-100 range, so an operator's
/// own preferred terms can outweigh it.
const PREFERENCE_WEIGHT: i32 = 50;

/// How many (run, upstream) pairs the memo holds before it starts over.
const MEMO_CAPACITY: usize = 1024;

/// How long an absence (no node found) is remembered. A found node is kept
/// for good; an absence is a hint that goes stale, because the LIST is served
/// from a watch cache that may lag a moment behind the Pod's phase.
const ABSENCE_TTL: Duration = Duration::from_secs(30);

/// A step's one upstream: the run and step ids, as authored.
#[derive(Debug, PartialEq, Eq, Hash, Clone)]
struct Upstream {
    run: String,
    step: String,
}

impl Upstream {
    /// The step's one upstream, or `None` when the step gets no preference:
    /// the operator turned it off, or the step has no upstream or several (a
    /// fan-in has no one node to prefer).
    fn of(placement: &PlacementConfig, step: &StepRun) -> Option<Self> {
        if !placement.prefer_upstream_node {
            return None;
        }
        let [upstream] = step.needs.as_slice() else {
            return None;
        };
        Some(Self {
            run: step.run.0.clone(),
            step: upstream.0.clone(),
        })
    }

    /// The label selector for the upstream's attempt Pods: a debug Pod
    /// carries the run and step labels too, and runs wherever the operator
    /// attached to.
    fn selector(&self) -> String {
        format!(
            "scarab.io/run={},scarab.io/step={},scarab.io/attempt,!scarab.io/debug",
            sanitize_label(&self.run),
            sanitize_label(&self.step)
        )
    }

    /// Whether `pod` is an attempt Pod of exactly this upstream. The labels
    /// are sanitized and cut at 63 characters, so two step ids can share
    /// them; the Pod's name hashes the exact fence.
    fn owns(&self, pod: &Pod) -> bool {
        let Some(attempt) = pod
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get("scarab.io/attempt"))
        else {
            return false;
        };
        pod.metadata.name.as_deref() == Some(&pod_name_for(&self.run, &self.step, attempt))
    }
}

/// What one read of an upstream's Pods found, and when.
struct Remembered {
    /// The node, or `None` when there is none to prefer
    /// ([`node_of_latest_success`]).
    node: Option<String>,
    at: Instant,
}

/// The nodes upstream steps ran on, read from the API server and remembered
/// for the executor's lifetime.
///
/// A fan-out of N steps off one upstream asks the same question N times, so
/// the answer is read once per (run, upstream) and kept. The entry is a hint:
/// a stale one only costs a worse placement. The LIST is served from the API
/// server's watch cache (`resourceVersion=0`), which may lag by a moment, so
/// a found node is kept for good but an absence only for [`ABSENCE_TTL`]. That
/// still bounds a fan-out off a gate, or off an upstream whose Pod is gone,
/// to one LIST per window.
#[derive(Default)]
pub(crate) struct UpstreamNodes {
    /// One slot per upstream. Its lock is held across the LIST, so the
    /// launches of a fan-out that start together wait for one read.
    slots: Mutex<HashMap<Upstream, Arc<tokio::sync::Mutex<Option<Remembered>>>>>,
}

impl UpstreamNodes {
    /// `pod` with a preference for the node the step's one upstream last ran
    /// on, or `pod` as it is when the step gets no preference, the
    /// upstream's Pod is gone, or the read fails: a preference is never
    /// worth failing a launch for.
    pub(crate) async fn prefer(
        &self,
        pod: Pod,
        placement: &PlacementConfig,
        pods: &Api<Pod>,
        step: &StepRun,
    ) -> Pod {
        let Some(upstream) = Upstream::of(placement, step) else {
            return pod;
        };
        let read = |upstream: &Upstream| {
            let selector = upstream.selector();
            let upstream = upstream.clone();
            async move {
                match pods
                    .list(&ListParams::default().labels(&selector).match_any())
                    .await
                {
                    Ok(list) => Some(node_of_latest_success(&upstream, &list.items)),
                    Err(e) => {
                        tracing::debug!(error = %e, %selector, "could not read the upstream's Pods; no node preference");
                        None
                    }
                }
            }
        };
        match self.node_of(&upstream, Instant::now, read).await {
            Some(node) => prefer_node(pod, &node),
            None => pod,
        }
    }

    /// The remembered node of `upstream`, reading it with `read` when nothing
    /// is remembered or the remembered absence is older than [`ABSENCE_TTL`].
    /// `read` answers `None` when it failed, which remembers nothing.
    async fn node_of<F, Fut>(
        &self,
        upstream: &Upstream,
        now: impl Fn() -> Instant,
        read: F,
    ) -> Option<String>
    where
        F: FnOnce(&Upstream) -> Fut,
        Fut: Future<Output = Option<Option<String>>>,
    {
        let slot = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if slots.len() >= MEMO_CAPACITY && !slots.contains_key(upstream) {
                slots.clear();
            }
            slots.entry(upstream.clone()).or_default().clone()
        };
        let mut known = slot.lock().await;
        let current = known.as_ref().is_some_and(|r| {
            r.node.is_some() || now().saturating_duration_since(r.at) < ABSENCE_TTL
        });
        if !current {
            if let Some(node) = read(upstream).await {
                *known = Some(Remembered { node, at: now() });
            }
        }
        known.as_ref().and_then(|r| r.node.clone())
    }
}

/// The node of the newest Succeeded Pod among `pods` that belongs to
/// `upstream` and was bound to a node. `None` when that Pod's step container
/// had a privileged grant.
fn node_of_latest_success(upstream: &Upstream, pods: &[Pod]) -> Option<String> {
    pods.iter()
        .filter(|p| upstream.owns(p))
        .filter(|p| p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Succeeded"))
        .filter_map(|p| {
            let node = p
                .spec
                .as_ref()?
                .node_name
                .as_deref()
                .filter(|n| !n.is_empty())?;
            Some((p, node))
        })
        .max_by_key(|(p, _)| p.metadata.creation_timestamp.as_ref().map(|t| t.0))
        .filter(|(p, _)| !had_privileged_grant(p))
        .map(|(_, node)| node.to_string())
}

/// Whether the step container of `pod`, as the API server stores it, has a
/// privileged grant, also one a placement layer gave it.
fn had_privileged_grant(pod: &Pod) -> bool {
    pod.spec
        .iter()
        .flat_map(|spec| &spec.containers)
        .filter(|c| c.name == STEP_CONTAINER)
        .filter_map(|c| c.security_context.as_ref())
        .any(|security| {
            let added = security.capabilities.as_ref().and_then(|c| c.add.as_ref());
            !privileged_grants(
                security.privileged == Some(true),
                added.map(Vec::as_slice).unwrap_or_default(),
            )
            .is_empty()
        })
}

/// `pod` with a preferred node-affinity term for `node` added to its
/// affinity. An affinity the baseline, a profile or the step's overlay set is
/// kept: the term is appended to its preferred terms. The node is matched by
/// its name, which has no length limit and no label to mismatch.
fn prefer_node(mut pod: Pod, node: &str) -> Pod {
    let term = PreferredSchedulingTerm {
        weight: PREFERENCE_WEIGHT,
        preference: NodeSelectorTerm {
            match_expressions: None,
            match_fields: Some(vec![NodeSelectorRequirement {
                key: "metadata.name".into(),
                operator: "In".into(),
                values: Some(vec![node.to_string()]),
            }]),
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

    fn upstream(step: &str) -> Upstream {
        Upstream {
            run: "run-1".into(),
            step: step.into(),
        }
    }

    /// A Pod of `build`'s attempt `a1`, named the way a launch names it.
    fn pod_on(node: Option<&str>, phase: &str, created: &str) -> Pod {
        pod_of("build", node, phase, created)
    }

    fn pod_of(step: &str, node: Option<&str>, phase: &str, created: &str) -> Pod {
        serde_json::from_value(json!({
            "metadata": {
                "name": pod_name_for("run-1", step, "a1"),
                "creationTimestamp": created,
                "labels": { "scarab.io/attempt": "a1" },
            },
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
    fn one_upstream_selects_that_steps_attempt_pods_and_no_debug_pod() {
        let up = Upstream::of(&PlacementConfig::default(), &step_needing(&["build"])).unwrap();
        assert_eq!(
            up.selector(),
            "scarab.io/run=run-1,scarab.io/step=build,scarab.io/attempt,!scarab.io/debug"
        );
    }

    /// Reads `upstream`'s node through `nodes` at `at` (an offset from a fixed
    /// start), counting each read and answering `found`.
    async fn node_at(
        nodes: &UpstreamNodes,
        start: Instant,
        at: Duration,
        reads: &std::cell::Cell<u32>,
        found: Option<&str>,
    ) -> Option<String> {
        nodes
            .node_of(
                &upstream("build"),
                || start + at,
                |_| async {
                    reads.set(reads.get() + 1);
                    Some(found.map(str::to_string))
                },
            )
            .await
    }

    #[tokio::test]
    async fn an_absence_is_read_once_per_window_and_a_node_once() {
        let (nodes, start, reads) = (UpstreamNodes::default(), Instant::now(), Default::default());
        let secs = Duration::from_secs;
        // A fan-out off a gate: many launches, one read.
        for _ in 0..5 {
            assert_eq!(node_at(&nodes, start, secs(0), &reads, None).await, None);
        }
        assert_eq!(reads.get(), 1);
        assert_eq!(node_at(&nodes, start, secs(29), &reads, None).await, None);
        assert_eq!(reads.get(), 1, "still inside the window");
        // Past the window the absence is read again; the node is found now.
        let found = node_at(&nodes, start, secs(31), &reads, Some("node-1")).await;
        assert_eq!(found.as_deref(), Some("node-1"));
        assert_eq!(reads.get(), 2);
        // A found node is kept for good.
        let kept = node_at(&nodes, start, secs(3600), &reads, None).await;
        assert_eq!(kept.as_deref(), Some("node-1"));
        assert_eq!(reads.get(), 2);
    }

    #[tokio::test]
    async fn a_failed_read_is_not_remembered() {
        let nodes = UpstreamNodes::default();
        let reads = std::cell::Cell::new(0);
        for _ in 0..2 {
            let got = nodes
                .node_of(&upstream("build"), Instant::now, |_| async {
                    reads.set(reads.get() + 1);
                    None
                })
                .await;
            assert_eq!(got, None);
        }
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn a_fan_in_or_a_root_step_selects_nothing() {
        let placement = PlacementConfig::default();
        assert!(Upstream::of(&placement, &step_needing(&["a", "b"])).is_none());
        assert!(Upstream::of(&placement, &step_needing(&[])).is_none());
    }

    #[test]
    fn the_operator_can_turn_it_off() {
        let placement: PlacementConfig =
            serde_json::from_value(json!({ "prefer_upstream_node": false })).unwrap();
        assert!(Upstream::of(&placement, &step_needing(&["build"])).is_none());
        let on: PlacementConfig = serde_json::from_value(json!({})).unwrap();
        assert!(on.prefer_upstream_node, "on unless the file says false");
    }

    #[test]
    fn a_pod_of_a_step_whose_label_collides_is_not_the_upstreams() {
        // `a_b` and `a-b` sanitize to one label; their Pod names differ.
        let pods = [pod_of(
            "a_b",
            Some("node-1"),
            "Succeeded",
            "2026-12-08T10:00:00Z",
        )];
        assert_eq!(node_of_latest_success(&upstream("a-b"), &pods), None);
        assert_eq!(
            node_of_latest_success(&upstream("a_b"), &pods).as_deref(),
            Some("node-1")
        );
    }

    #[test]
    fn the_node_is_read_from_the_newest_succeeded_pod() {
        let pods = [
            pod_on(Some("node-old"), "Succeeded", "2026-12-08T10:00:00Z"),
            pod_on(Some("node-new"), "Succeeded", "2026-12-08T11:00:00Z"),
            pod_on(Some("node-failed"), "Failed", "2026-12-08T12:00:00Z"),
        ];
        assert_eq!(
            node_of_latest_success(&upstream("build"), &pods).as_deref(),
            Some("node-new")
        );
    }

    // Attack: a Step with a privileged grant leaves a process on its node, and the Step after it, which holds the deploy Secrets, is steered to that node. Safe outcome: no preference, whatever node an older attempt without the grant ran on.
    #[test]
    fn the_node_of_a_privileged_upstream_is_not_preferred() {
        let older = pod_on(Some("node-old"), "Succeeded", "2026-12-08T10:00:00Z");
        for (security, node) in [
            (json!({ "privileged": true }), None),
            (json!({ "capabilities": { "add": ["SYS_ADMIN"] } }), None),
            (
                json!({ "privileged": false, "capabilities": { "drop": ["ALL"], "add": ["CHOWN"] } }),
                Some("node-new"),
            ),
        ] {
            let mut newest = pod_on(Some("node-new"), "Succeeded", "2026-12-08T11:00:00Z");
            newest.spec.as_mut().unwrap().containers[0].security_context =
                Some(serde_json::from_value(security.clone()).unwrap());
            assert_eq!(
                node_of_latest_success(&upstream("build"), &[older.clone(), newest]).as_deref(),
                node,
                "{security}"
            );
        }
    }

    #[test]
    fn an_unknown_node_is_none() {
        assert_eq!(node_of_latest_success(&upstream("build"), &[]), None);
        let unbound = [pod_on(None, "Succeeded", "2026-12-08T10:00:00Z")];
        assert_eq!(node_of_latest_success(&upstream("build"), &unbound), None);
        let running = [pod_on(Some("n"), "Running", "2026-12-08T10:00:00Z")];
        assert_eq!(node_of_latest_success(&upstream("build"), &running), None);
    }

    #[test]
    fn the_preferred_term_names_the_node_by_name_at_weight_50() {
        let pod = prefer_node(pod_for(&busybox()), "node-1");
        let terms = preferred(&pod);
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].weight, 50);
        assert!(terms[0].preference.match_expressions.is_none());
        let req = &terms[0].preference.match_fields.as_ref().unwrap()[0];
        assert_eq!(req.key, "metadata.name");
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
