//! Which placement profiles a Step of a Run that builds fork code may name
//! (git-bug 952b9d8).
//!
//! The author of a fork's pull request writes the Pipeline its Run reads, so
//! they choose the profiles too. Most only choose nodes, and those a fork may
//! name. Any other could give a stranger a credential or a way to the node,
//! so the Step is refused, unless the operator says with `allow_fork_code`
//! that a fork may have the profile. What counts as choosing nodes is a list
//! ([`beyond_node_choice`]): a field it does not hold closes the profile. So
//! does `only_for`: a fork's pull request runs in the Project it is opened on,
//! and the operator gave the profile to that Project, not to the fork's
//! author. The mark works the other way too: `false` keeps a fork off nodes
//! that only cost money.
//!
//! What a fork's Step gets without naming it, the baseline and the default
//! profile, is not decided here: the server warns of it when it loads the
//! config.

use super::fragment::beyond_node_choice;
use super::PlacementConfig;
use scarab_pipeline::PlacementProfile;

impl PlacementConfig {
    /// The refusal of the first profile in `names` that Step `step` may not
    /// name in a Run that builds fork code; `None` when it may name them all.
    /// The caller knows whether the Run does. A name the registry does not
    /// hold is refused elsewhere.
    pub fn fork_code_refusal(&self, step: &str, names: &[String]) -> Option<String> {
        names
            .iter()
            .filter_map(|name| self.profile(name))
            .find(|p| !self.allows_fork_code(p))
            .map(|p| fork_code_refusal(step, &p.name))
    }

    /// Whether a Step of fork code may name `profile`: as the operator
    /// marked it, else when nothing in it closes it.
    pub(super) fn allows_fork_code(&self, profile: &PlacementProfile) -> bool {
        profile
            .allow_fork_code
            .unwrap_or_else(|| self.closed_by(profile).is_none())
    }

    /// What closes `profile` to fork code while it has no `allow_fork_code`
    /// mark: `only_for`, whatever else the profile holds, or else the first
    /// field not known to do no more than choose nodes and the like. Two
    /// profiles without `only_for` stay open whatever they hold: the default
    /// one, which the Step gets when it names none, and a
    /// `registry_auth_only` one, which a fork's push Step runs without.
    fn closed_by(&self, profile: &PlacementProfile) -> Option<String> {
        if profile.only_for.is_some() {
            return Some("only_for".to_string());
        }
        let is_default = self
            .default_profile()
            .is_some_and(|default| default.name == profile.name);
        if is_default || profile.registry_auth_only {
            return None;
        }
        beyond_node_choice(profile.k8s.as_ref()?)
    }

    /// The profiles without an `allow_fork_code` mark that a Step of fork
    /// code may not name, each with the first field that closes it. The
    /// server logs them at start, so an operator finds the ones to mark
    /// before a fork's Run is refused.
    pub fn closed_to_fork_code(&self) -> Vec<(&str, String)> {
        self.profiles
            .iter()
            .filter(|p| p.allow_fork_code.is_none())
            .filter_map(|p| Some((p.name.as_str(), self.closed_by(p)?)))
            .collect()
    }

    /// The mistake in an `allow_fork_code` mark the server refuses to start
    /// with. The chart refuses the same
    /// (`templates/configmap-placement.yaml`).
    pub(super) fn validate_fork_code(&self) -> Result<(), String> {
        match self
            .profiles
            .iter()
            .find(|p| p.default && p.allow_fork_code == Some(false))
        {
            Some(p) => Err(format!(
                "placement profile `{}` sets both `default` and `allow_fork_code: false`; a \
                 fork's step that names no profile would run on it",
                p.name
            )),
            None => Ok(()),
        }
    }
}

/// The refusal, at Run creation and at launch. The author of the fork reads
/// it, so it does not say what the profile gives.
pub(super) fn fork_code_refusal(step: &str, name: &str) -> String {
    format!(
        "step `{step}` names placement profile `{name}`, which the operator does not give to \
         code from a fork"
    )
}

#[cfg(test)]
mod tests {
    use super::super::StepAsks;
    use super::*;
    use serde_json::{json, Value};

    fn config(profiles: Value) -> PlacementConfig {
        serde_json::from_value(json!({ "profiles": profiles })).unwrap()
    }

    fn refused(profile: Value) -> bool {
        let name = profile["name"].as_str().unwrap().to_string();
        config(json!([profile]))
            .fork_code_refusal("build", &[name])
            .is_some()
    }

    // Attack: a fork's pull request names an operator profile that carries a
    // credential, opens the node, or does something nobody has looked at. Safe
    // outcome: refused, with the field that closes the profile named to the
    // operator. The profiles most Pipelines name, which choose nodes, stay open
    // to forks: refusing those would refuse every fork's Run of such a Pipeline.
    #[test]
    fn a_fork_may_name_only_a_profile_that_gives_no_credential_and_no_node() {
        let profile = |k8s: Value| json!({ "name": "p", "k8s": k8s });
        let with = |spec: Value| profile(json!({ "spec": spec }));
        let volume = |v: Value| with(json!({ "volumes": [v] }));
        let step = |mut c: Value| {
            c["name"] = json!("step");
            with(json!({ "containers": [c] }))
        };
        let meta = |m: Value| profile(json!({ "metadata": m }));
        let acme = json!({ "orgs": ["acme"] });
        for (closed, by) in [
            // A fork's Run is in the listed Project. `only_for` closes the
            // profile with no other field, and with one that is open alone.
            (json!({ "name": "p", "only_for": acme }), "only_for"),
            (
                json!({
                    "name": "p",
                    "only_for": acme,
                    "k8s": { "spec": { "nodeSelector": { "gpu": "a100" } } },
                }),
                "only_for",
            ),
            (
                json!({ "name": "p", "only_for": acme, "registry_auth_only": true }),
                "only_for",
            ),
            (
                with(json!({ "serviceAccountName": "deployer" })),
                "spec.serviceAccountName",
            ),
            (
                with(json!({ "serviceAccount": null })),
                "spec.serviceAccount",
            ),
            (
                with(json!({ "automountServiceAccountToken": true })),
                "spec.automountServiceAccountToken",
            ),
            // Without the field Kubernetes mounts the token.
            (
                with(json!({ "automountServiceAccountToken": null })),
                "spec.automountServiceAccountToken",
            ),
            (with(json!({ "hostPID": true })), "spec.hostPID"),
            (with(json!({ "hostNetwork": true })), "spec.hostNetwork"),
            (
                with(json!({ "shareProcessNamespace": true })),
                "spec.shareProcessNamespace",
            ),
            (
                with(json!({ "runtimeClassName": "kata" })),
                "spec.runtimeClassName",
            ),
            (
                with(json!({ "securityContext": null })),
                "spec.securityContext",
            ),
            (
                with(json!({ "nodeSelectors": { "a": "b" } })),
                "spec.nodeSelectors",
            ),
            (
                with(json!({ "initContainers": [{ "name": "login" }] })),
                "spec.initContainers",
            ),
            (
                with(json!({ "containers": [{ "name": "dockerd" }] })),
                "spec.containers[0]",
            ),
            (
                meta(json!({ "annotations": { "iam.amazonaws.com/role": "deploy" } })),
                "metadata.annotations.iam.amazonaws.com/role",
            ),
            (
                meta(json!({ "labels": { "team": "ci" } })),
                "metadata.labels",
            ),
            (meta(Value::Null), "metadata"),
            (
                volume(json!({ "name": "v", "hostPath": { "path": "/mnt/cache" } })),
                "spec.volumes[0].hostPath",
            ),
            (
                volume(json!({ "name": "v", "secret": { "secretName": "npmrc" } })),
                "spec.volumes[0].secret",
            ),
            (
                volume(json!({ "name": "v", "nfs": { "server": "s", "path": "/" } })),
                "spec.volumes[0].nfs",
            ),
            (
                volume(json!({ "name": "v", "persistentVolumeClaim": { "claimName": "c" } })),
                "spec.volumes[0].persistentVolumeClaim",
            ),
            (
                volume(json!({ "name": "v", "csi": { "driver": "d" } })),
                "spec.volumes[0].csi",
            ),
            (
                volume(json!({ "name": "v", "projected": { "sources": [
                    { "configMap": { "name": "c" } },
                    { "serviceAccountToken": { "path": "t" } },
                ] } })),
                "spec.volumes[0].projected.sources[1].serviceAccountToken",
            ),
            // Merged into the baseline's volume of that name, whose sources
            // would stay.
            (
                volume(json!({ "name": "v", "projected": {} })),
                "spec.volumes[0].projected.sources",
            ),
            (
                with(json!({
                    "volumes": [{ "name": "npmrc" }],
                    "containers": [{ "name": "step", "volumeMounts": [
                        { "name": "npmrc", "mountPath": "/npmrc" }
                    ] }],
                })),
                "spec.volumes[0]",
            ),
            (
                step(json!({ "volumeMounts": [{ "name": "npmrc", "mountPath": "/npmrc" }] })),
                "spec.containers[0].volumeMounts[0].name",
            ),
            (
                step(json!({ "envFrom": [{ "secretRef": { "name": "s" } }] })),
                "spec.containers[0].envFrom[0].secretRef",
            ),
            (
                step(json!({ "env": [
                    { "name": "T", "valueFrom": { "secretKeyRef": { "name": "s", "key": "k" } } }
                ] })),
                "spec.containers[0].env[0].valueFrom.secretKeyRef",
            ),
            (
                step(json!({ "securityContext": { "seccompProfile": { "type": "Unconfined" } } })),
                "spec.containers[0].securityContext",
            ),
            (
                step(json!({ "resources": { "claims": [{ "name": "device" }] } })),
                "spec.containers[0].resources.claims",
            ),
        ] {
            assert!(refused(closed.clone()), "{closed}");
            assert_eq!(
                config(json!([closed])).closed_to_fork_code(),
                [("p", by.to_string())]
            );
        }
        for open in [
            json!({ "name": "p" }),
            meta(json!({ "annotations": {
                "karpenter.sh/do-not-disrupt": "true",
                "cluster-autoscaler.kubernetes.io/safe-to-evict": "false",
            } })),
            with(json!({
                "nodeSelector": { "kubernetes.io/arch": "arm64", "pool": null },
                "tolerations": [{ "key": "ci", "operator": "Exists" }],
                "affinity": { "podAntiAffinity": {} },
                "topologySpreadConstraints": [],
                "schedulerName": "volcano",
                "priorityClassName": "ci",
                "priority": 10,
                "preemptionPolicy": "Never",
                "terminationGracePeriodSeconds": 60,
                "activeDeadlineSeconds": 3600,
                "resources": { "limits": { "memory": "8Gi" } },
            })),
            with(json!({
                "dnsPolicy": "ClusterFirst",
                "dnsConfig": { "options": [{ "name": "ndots", "value": "1" }] },
                "hostAliases": [{ "ip": "10.0.0.1", "hostnames": ["cache"] }],
                "enableServiceLinks": false,
                "imagePullSecrets": [{ "name": "registry" }],
            })),
            with(json!({
                "serviceAccountName": "default",
                "serviceAccount": "",
                "automountServiceAccountToken": false,
                "hostPID": false,
                "hostIPC": false,
                "hostNetwork": false,
            })),
            with(json!({
                "volumes": [
                    { "name": "scratch", "emptyDir": {} },
                    { "name": "ca", "configMap": { "name": "ca" } },
                    { "name": "pod", "downwardAPI": { "items": [] } },
                    { "name": "both", "projected": { "sources": [
                        { "configMap": { "name": "ca" } },
                        { "downwardAPI": { "items": [] } },
                    ] } },
                ],
                "containers": [{
                    "name": "step",
                    "imagePullPolicy": "Always",
                    "resources": { "requests": { "cpu": "2" }, "limits": { "nvidia.com/gpu": 1 } },
                    "env": [
                        { "name": "A", "value": "b" },
                        { "name": "C", "valueFrom": { "configMapKeyRef": { "name": "c", "key": "k" } } },
                        { "name": "F", "valueFrom": { "fieldRef": { "fieldPath": "status.podIP" } } },
                        { "name": "R", "valueFrom": { "resourceFieldRef": { "resource": "limits.cpu" } } },
                    ],
                    "envFrom": [{ "prefix": "CI_", "configMapRef": { "name": "c" } }],
                    "volumeMounts": [{ "name": "ca", "mountPath": "/ca", "readOnly": true }],
                }],
            })),
        ] {
            assert_eq!(
                config(json!([open])).closed_to_fork_code(),
                Vec::<(&str, String)>::new()
            );
            assert!(!refused(open.clone()), "{open}");
        }
    }

    #[test]
    fn the_operators_mark_decides_before_what_the_profile_holds() {
        let account = json!({ "spec": { "serviceAccountName": "reader" } });
        let nodes = json!({ "spec": { "nodeSelector": { "gpu": "a100" } } });
        assert!(!refused(
            json!({ "name": "p", "allow_fork_code": true, "k8s": account })
        ));
        assert!(!refused(json!({
            "name": "p", "allow_fork_code": true, "only_for": { "orgs": ["acme"] }, "k8s": account
        })));
        assert!(refused(
            json!({ "name": "p", "allow_fork_code": false, "k8s": nodes })
        ));
        // A fork's Step gets the default profile when it names none, so
        // naming it gives nothing more; and a fork's push Step is left
        // without the push profile, not refused.
        assert!(!refused(
            json!({ "name": "p", "default": true, "k8s": account })
        ));
        assert!(!refused(
            json!({ "name": "p", "registry_auth_only": true, "k8s": account })
        ));
        let err = config(json!([{ "name": "p", "default": true, "allow_fork_code": false }]))
            .validate()
            .unwrap_err();
        assert!(err.contains("`allow_fork_code: false`"), "{err}");
    }

    // Run creation refuses the Step only when the Run builds fork code, and
    // the text lists no other profile and not what this one gives.
    #[test]
    fn run_creation_refuses_the_profile_to_fork_code_only() {
        let placement = config(json!([
            { "name": "big" },
            { "name": "deployer", "k8s": { "spec": { "serviceAccountName": "prod-sa" } } },
        ]));
        let names = ["big".to_string(), "deployer".to_string()];
        let asks = StepAsks {
            fork_code: true,
            ..StepAsks::default()
        };
        assert_eq!(
            placement.profile_refusals("ship", &names, asks),
            vec![fork_code_refusal("ship", "deployer")]
        );
        assert!(placement
            .profile_refusals("ship", &names, StepAsks::default())
            .is_empty());
    }
}
