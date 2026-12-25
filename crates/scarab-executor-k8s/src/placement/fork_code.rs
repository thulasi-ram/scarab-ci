//! Which placement profiles a Step of a Run that builds fork code may name
//! (git-bug 952b9d8).
//!
//! The author of a fork's pull request writes the Pipeline its Run reads, so
//! they choose the profiles too. Most only choose nodes. One that gives the
//! Pod a credential or a way to the node would give it to a stranger, so the
//! Step is refused, unless the operator says with `allow_fork_code` that a
//! fork may have the profile. The mark works the other way too: `false`
//! keeps a fork off nodes that only cost money.
//!
//! What a fork's Step gets without naming it, the baseline and the default
//! profile, is not decided here: the server warns of it when it loads the
//! config.

use super::privileged_only::container_grants;
use super::service_account::named_by;
use super::PlacementConfig;
use scarab_pipeline::PlacementProfile;
use serde_json::Value;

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
    /// marked it, else when it gives nothing beyond a choice of node and
    /// the like. Two unmarked profiles are allowed whatever they hold: the
    /// default one, which the Step gets when it names none, and a
    /// `registry_auth_only` one, which a fork's push Step runs without.
    pub(super) fn allows_fork_code(&self, profile: &PlacementProfile) -> bool {
        profile.allow_fork_code.unwrap_or_else(|| {
            profile.registry_auth_only
                || self
                    .default_profile()
                    .is_some_and(|default| default.name == profile.name)
                || !profile.k8s.as_ref().is_some_and(reaches_beyond_the_pod)
        })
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

/// Whether Pod fragment `k8s` gives a Pod a credential or a way to its node:
/// a ServiceAccount or its token, a Secret a container can read, a privileged
/// grant, a namespace of the node, or a `hostPath` volume. Wider than what
/// the server warns about for every author (`opens_the_node`): a cache in a
/// `hostPath` is no way to other Pods' Secrets, but a fork can put files in it
/// that a later Step runs.
///
/// Not seen here, because the fragment does not show it: what a
/// PersistentVolumeClaim holds and what the nodes themselves can reach.
fn reaches_beyond_the_pod(k8s: &Value) -> bool {
    let Some(spec) = k8s.get("spec") else {
        return false;
    };
    let items = |of: &Value, field: &str| -> Vec<Value> {
        of.get(field)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let set = |of: &Value, pointer: &str| of.pointer(pointer).is_some_and(|v| !v.is_null());

    let account = named_by(k8s).is_some()
        || [
            "automountServiceAccountToken",
            "hostPID",
            "hostIPC",
            "hostNetwork",
        ]
        .iter()
        .any(|field| spec.get(*field) == Some(&Value::Bool(true)));
    let volume = items(spec, "volumes").iter().any(|v| {
        ["/hostPath", "/secret", "/csi"].iter().any(|p| set(v, *p))
            || v.get("projected").is_some_and(|projected| {
                items(projected, "sources")
                    .iter()
                    .any(|s| set(s, "/secret") || set(s, "/serviceAccountToken"))
            })
    });
    let secret_env = ["containers", "initContainers"]
        .iter()
        .flat_map(|list| items(spec, *list))
        .any(|c| {
            items(&c, "env")
                .iter()
                .any(|e| set(e, "/valueFrom/secretKeyRef"))
                || items(&c, "envFrom").iter().any(|e| set(e, "/secretRef"))
        });
    account || volume || secret_env || !container_grants(k8s).is_empty()
}

#[cfg(test)]
mod tests {
    use super::super::StepAsks;
    use super::*;
    use serde_json::json;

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
    // credential or opens the node. Safe outcome: refused. The profiles most
    // Pipelines name, which choose nodes, stay open to forks: refusing those
    // would refuse every fork's Run of such a Pipeline.
    #[test]
    fn a_fork_may_name_only_a_profile_that_gives_no_credential_and_no_node() {
        let with = |spec: Value| json!({ "name": "p", "k8s": { "spec": spec } });
        let volume = |v: Value| with(json!({ "volumes": [v] }));
        let step = |c: Value| with(json!({ "containers": [c] }));
        for profile in [
            with(json!({ "serviceAccountName": "deployer" })),
            with(json!({ "automountServiceAccountToken": true })),
            with(json!({ "hostPID": true })),
            with(json!({ "hostNetwork": true })),
            volume(json!({ "name": "v", "hostPath": { "path": "/mnt/cache" } })),
            volume(json!({ "name": "v", "secret": { "secretName": "npmrc" } })),
            volume(json!({ "name": "v", "projected": { "sources": [
                { "serviceAccountToken": { "path": "t" } }
            ] } })),
            step(json!({ "name": "step", "envFrom": [{ "secretRef": { "name": "s" } }] })),
            step(json!({ "name": "step", "env": [
                { "name": "T", "valueFrom": { "secretKeyRef": { "name": "s", "key": "k" } } }
            ] })),
            step(json!({ "name": "dockerd", "securityContext": { "privileged": true } })),
        ] {
            assert!(refused(profile.clone()), "{profile}");
        }
        for profile in [
            json!({ "name": "p" }),
            with(json!({
                "nodeSelector": { "kubernetes.io/arch": "arm64" },
                "tolerations": [{ "key": "ci", "operator": "Exists" }],
                "imagePullSecrets": [{ "name": "registry" }],
                "volumes": [{ "name": "scratch", "emptyDir": {} }],
                "containers": [{ "name": "step", "env": [{ "name": "A", "value": "b" }] }],
            })),
            with(json!({ "serviceAccountName": "default" })),
        ] {
            assert!(!refused(profile.clone()), "{profile}");
        }
    }

    #[test]
    fn the_operators_mark_decides_before_what_the_profile_holds() {
        let account = json!({ "spec": { "serviceAccountName": "reader" } });
        let nodes = json!({ "spec": { "nodeSelector": { "gpu": "a100" } } });
        assert!(!refused(
            json!({ "name": "p", "allow_fork_code": true, "k8s": account })
        ));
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
