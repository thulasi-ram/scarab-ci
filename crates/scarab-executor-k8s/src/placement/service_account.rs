//! The ServiceAccount of the operator's placement, and a Step that asks for
//! cloud identities (git-bug 5eeceea). A cluster can give a Pod the cloud
//! role of its ServiceAccount: an admission webhook adds a token of that
//! ServiceAccount and the variables that point a cloud's SDK at it, and an
//! SDK can read those before the credentials of a cloud identity. The Step
//! would then act as the role every Step shares, with nothing to say so.
//!
//! So a Step with `identities:` never gets the ServiceAccount of the
//! placement baseline or of a profile it did not name (the default one, or
//! the privileged-only one Scarab added), may not name a profile that sets one, and does not run in a Pod the cluster added such a token to
//! ([`crate::overlay::cluster_role`]). The
//! rule reads what the Step asks for, not what its launch admitted: a Step
//! whose identity was withheld does not get the shared role in its place.

use super::{GivenBy, PlacementConfig};
use scarab_engine::StepSpec;
use serde_json::Value;

/// The Pod spec fields that name the ServiceAccount, the one Kubernetes
/// reads first.
const NAME_FIELDS: [&str; 2] = ["serviceAccountName", "serviceAccount"];

/// The ServiceAccount a Pod that names none runs as. A layer that names it
/// gives the Pod what it has anyway.
pub(crate) const DEFAULT_ACCOUNT: &str = "default";

/// The `default: true` profile, as the Run page says it.
const DEFAULT_PROFILE: &str = "the operator's default placement profile";

/// The ServiceAccount Pod fragment `layer` gives a Pod, if it names one other
/// than `default`.
pub(super) fn named_by(layer: &Value) -> Option<&str> {
    let spec = layer.get("spec")?;
    NAME_FIELDS
        .into_iter()
        .filter_map(|field| spec.get(field)?.as_str())
        .find(|name| !name.is_empty() && *name != DEFAULT_ACCOUNT)
}

/// `layer` without its ServiceAccount fields: the name, and whether its
/// token is mounted. What a shared service's Pod gets of every operator
/// layer, and a Step with `identities:` of the layers it did not name.
pub(super) fn without_service_account(mut layer: Value) -> Value {
    if let Some(spec) = layer.get_mut("spec").and_then(Value::as_object_mut) {
        for field in NAME_FIELDS {
            spec.remove(field);
        }
        spec.remove("automountServiceAccountToken");
    }
    layer
}

/// `layer`, the baseline or a profile the Step did not name, as a Step with
/// `spec` gets it: without the ServiceAccount it names when the Step asks for cloud
/// identities.
pub(super) fn shared_layer_for(spec: &StepSpec, layer: &Value) -> Value {
    if !spec.identities.is_empty() && named_by(layer).is_some() {
        without_service_account(layer.clone())
    } else {
        layer.clone()
    }
}

/// A ServiceAccount the operator's placement sets for every Step it applies
/// to, which a Step with cloud identities does not get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedServiceAccount {
    pub name: String,
    /// The layer that sets it, as the Run page says it: "the placement
    /// baseline", "the operator's default placement profile" or "the
    /// privileged-only placement profile Scarab added".
    pub layer: &'static str,
}

impl PlacementConfig {
    /// The ServiceAccount a Step with `spec` does not get because it asks
    /// for cloud identities: the one the baseline sets, or the one of the
    /// profile the Step gets without naming it. `None` when it asks for no
    /// identity, or no such layer names a ServiceAccount.
    pub(super) fn service_account_left_out(&self, spec: &StepSpec) -> Option<SharedServiceAccount> {
        if spec.identities.is_empty() {
            return None;
        }
        // The default profile or the one Scarab added, never both.
        let unnamed = self.profiles_for(spec).into_iter().find_map(|(p, by)| {
            let layer = match by {
                GivenBy::Step => return None,
                GivenBy::Default => DEFAULT_PROFILE,
                GivenBy::Scarab => "the privileged-only placement profile Scarab added",
            };
            Some((layer, p.k8s.as_ref()?))
        });
        self.shared_service_account(unnamed)
    }

    /// Whether the baseline or the default profile names a ServiceAccount, so
    /// that a Step loses it by asking for a cloud identity.
    pub fn sets_shared_service_account(&self) -> bool {
        let default = self
            .default_profile()
            .and_then(|p| Some((DEFAULT_PROFILE, p.k8s.as_ref()?)));
        [None, default]
            .into_iter()
            .any(|unnamed| self.shared_service_account(unnamed).is_some())
    }

    /// The ServiceAccount the baseline gives a Pod, then `unnamed`, the
    /// fragment of a profile its Step did not name; the later layer wins.
    fn shared_service_account(
        &self,
        unnamed: Option<(&'static str, &Value)>,
    ) -> Option<SharedServiceAccount> {
        let baseline = self
            .baseline
            .as_ref()
            .map(|layer| ("the placement baseline", layer));
        let (layer, fragment) = baseline
            .into_iter()
            .chain(unnamed)
            .rfind(|(_, layer)| NAME_FIELDS.iter().any(|f| layer["spec"].get(*f).is_some()))?;
        named_by(fragment).map(|name| SharedServiceAccount {
            name: name.to_string(),
            layer,
        })
    }

    /// Whether the profile `name` names a ServiceAccount. `false` for a name
    /// the registry does not hold.
    pub(super) fn profile_names_service_account(&self, name: &str) -> bool {
        self.profile(name)
            .and_then(|p| p.k8s.as_ref())
            .is_some_and(|layer| named_by(layer).is_some())
    }

    /// The server's warnings for a ServiceAccount, or its mounted token, that
    /// a layer gives every Step it applies to, a fork pull request's Steps
    /// included. A shared service's Pod does not get these fields.
    pub(super) fn service_account_warnings(&self) -> Vec<String> {
        let baseline = self
            .baseline
            .as_ref()
            .map(|l| ("the baseline".to_string(), "every step", l));
        let default = self.default_profile().and_then(|p| {
            Some((
                format!("the default profile `{}`", p.name),
                "every step that names no placement profile",
                p.k8s.as_ref()?,
            ))
        });
        baseline
            .into_iter()
            .chain(default)
            .filter_map(|(source, steps, layer)| {
                let spec = layer.get("spec")?;
                let mut set: Vec<String> = NAME_FIELDS
                    .into_iter()
                    .filter(|f| spec.get(*f).is_some_and(|v| !v.is_null()))
                    .map(|f| format!("`{f}`"))
                    .collect();
                if spec.get("automountServiceAccountToken") == Some(&Value::Bool(true)) {
                    set.push("`automountServiceAccountToken: true`".to_string());
                }
                if set.is_empty() {
                    return None;
                }
                let identities = if named_by(layer).is_some() {
                    ". A step that asks for cloud identities (`identities:`) does not get this \
                     ServiceAccount: not its cloud role, its Kubernetes API rights or its \
                     imagePullSecrets"
                } else {
                    ""
                };
                Some(format!(
                    "placement config: {source} sets {}; it applies to {steps}, fork pull \
                     requests' steps included{identities}",
                    set.join(", ")
                ))
            })
            .collect()
    }

    /// The names of the volumes the operator's layers for `spec` add with a
    /// ServiceAccount token for an audience: the operator put those in every
    /// such Pod on purpose. A Step author's overlay cannot add one.
    pub(crate) fn operator_token_volumes(&self, spec: &StepSpec) -> Vec<String> {
        self.operator_layers(spec)
            .into_iter()
            .filter_map(|(_, layer)| layer.pointer("/spec/volumes")?.as_array())
            .flatten()
            .filter(|v| {
                v.pointer("/projected/sources")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .any(|s| s.pointer("/serviceAccountToken/audience").is_some())
            })
            .filter_map(|v| v["name"].as_str().map(str::to_string))
            .collect()
    }
}

/// The refusal for a profile that names a ServiceAccount, on a Step that asks
/// for cloud identities, at Run creation and at launch. It names what the
/// author wrote, and not the ServiceAccount.
pub(super) fn beside_identities_refusal(step: &str, profile: &str) -> String {
    format!(
        "step `{step}`: placement profile `{profile}` sets a ServiceAccount, and the step asks \
         for cloud identities; the cloud role of that ServiceAccount could be used in place of \
         the identity. Remove the profile or the `identities:` from the step"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::apply_placement;
    use crate::placement::StepAsks;
    use crate::test_support::{busybox, pod_for, profile};
    use serde_json::json;

    /// The baseline and the default profile each set a ServiceAccount;
    /// `gpu` sets none and `tofu` sets its own.
    fn placement() -> PlacementConfig {
        let mut shared = profile(
            "shared",
            json!({ "spec": {
                "serviceAccountName": "ci-default",
                "nodeSelector": { "pool": "ci" }
            } }),
        );
        shared.default = true;
        PlacementConfig {
            baseline: Some(json!({ "spec": {
                "serviceAccountName": "ci-base",
                "automountServiceAccountToken": true,
                "tolerations": [ { "key": "ci", "operator": "Exists" } ]
            } })),
            profiles: vec![
                shared,
                profile(
                    "gpu",
                    json!({ "spec": { "nodeSelector": { "gpu": "yes" } } }),
                ),
                profile("tofu", json!({ "spec": { "serviceAccountName": "tofu" } })),
            ],
            ..Default::default()
        }
    }

    fn asking(profiles: &[&str]) -> StepSpec {
        let mut spec = busybox();
        spec.identities = vec!["deploy".into()];
        spec.placement_profiles = profiles.iter().map(|p| p.to_string()).collect();
        spec
    }

    fn accounts(left: Option<SharedServiceAccount>) -> Option<(String, &'static str)> {
        left.map(|a| (a.name, a.layer))
    }

    /// A Step with `identities:` gets neither ServiceAccount, nor its mounted
    /// token, though its launch admitted no identity (withheld: `spec` holds
    /// none admitted). The rest of both layers applies, and a Step that asks
    /// for none keeps the ServiceAccount. What the Run page names is the one
    /// the Step would have had.
    #[test]
    fn a_step_with_identities_gets_no_service_account_from_the_placement() {
        let placement = placement();
        let placed = |spec: &StepSpec| {
            apply_placement(pod_for(spec), "deploy", spec, &placement)
                .unwrap()
                .spec
                .unwrap()
        };

        let spec = asking(&[]);
        assert!(spec.admitted_identities.is_empty());
        let pod = placed(&spec);
        assert_eq!(pod.service_account_name, None);
        assert_eq!(pod.automount_service_account_token, Some(false));
        assert_eq!(pod.node_selector.unwrap()["pool"], "ci");
        assert_eq!(pod.tolerations.unwrap().len(), 1);
        assert_eq!(
            accounts(placement.taken_from(&spec).service_account),
            Some((
                "ci-default".into(),
                "the operator's default placement profile"
            ))
        );

        // Naming a profile takes the default one away, not the baseline.
        let spec = asking(&["gpu"]);
        assert_eq!(placed(&spec).service_account_name, None);
        assert_eq!(
            accounts(placement.taken_from(&spec).service_account),
            Some(("ci-base".into(), "the placement baseline"))
        );

        let neighbour = busybox();
        assert_eq!(
            placed(&neighbour).service_account_name.as_deref(),
            Some("ci-default")
        );
        assert_eq!(
            accounts(placement.taken_from(&neighbour).service_account),
            None
        );
    }

    /// A profile the Step names is refused, at Run creation and at launch
    /// with one text, which does not name the ServiceAccount. `gpu` is not.
    #[test]
    fn a_named_profile_with_a_service_account_is_refused_beside_identities() {
        let placement = placement();
        let spec = asking(&["gpu", "tofu"]);
        let asks = StepAsks {
            identities: true,
            ..StepAsks::default()
        };
        let refused = placement.profile_refusals("deploy", &spec.placement_profiles, asks);
        assert_eq!(refused, [beside_identities_refusal("deploy", "tofu")]);
        let launch = apply_placement(pod_for(&spec), "deploy", &spec, &placement).unwrap_err();
        assert_eq!(launch.to_string(), refused[0]);
        assert!(
            matches!(
                launch.into_exec_error(),
                scarab_engine::ExecError::Refused(_)
            ),
            "no retry changes it"
        );
        assert!(placement
            .profile_refusals("deploy", &spec.placement_profiles, StepAsks::default())
            .is_empty());
    }

    /// The privileged-only profile Scarab adds to a Step with `privileged` is
    /// a layer the Step did not name: it applies without its ServiceAccount.
    /// Named by the Step, the same profile is refused.
    #[test]
    fn a_privileged_only_profile_scarab_added_loses_its_service_account_beside_identities() {
        let mut shed = profile(
            "shed",
            json!({ "spec": {
                "serviceAccountName": "shed-role",
                "nodeSelector": { "pool": "shed" }
            } }),
        );
        shed.privileged_only = true;
        let mut placement = placement();
        placement.profiles.push(shed);

        let mut spec = asking(&[]);
        spec.privileged = true;
        let pod = apply_placement(pod_for(&spec), "flash", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        assert_eq!(pod.service_account_name, None);
        assert_eq!(pod.node_selector.unwrap()["pool"], "shed");
        assert_eq!(
            accounts(placement.taken_from(&spec).service_account),
            Some((
                "shed-role".into(),
                "the privileged-only placement profile Scarab added"
            ))
        );

        spec.placement_profiles = vec!["shed".into()];
        let refused = apply_placement(pod_for(&spec), "flash", &spec, &placement).unwrap_err();
        assert_eq!(
            refused.to_string(),
            beside_identities_refusal("flash", "shed")
        );
    }

    /// With no ServiceAccount in the shared layers, or with `default` (what a
    /// Pod runs as anyway), a Step loses nothing, and nothing is said.
    #[test]
    fn no_shared_service_account_leaves_nothing_out() {
        for layer in [
            json!({ "spec": { "nodeSelector": { "pool": "ci" } } }),
            json!({ "spec": { "serviceAccountName": "default" } }),
        ] {
            let quiet = PlacementConfig {
                baseline: Some(layer),
                profiles: vec![profile(
                    "tofu",
                    json!({ "spec": { "serviceAccountName": "tofu" } }),
                )],
                ..Default::default()
            };
            assert_eq!(quiet.taken_from(&asking(&[])).service_account, None);
            assert!(!quiet.sets_shared_service_account());
        }
        assert!(placement().sets_shared_service_account());
    }

    /// The server's boot log covers the baseline, and says which Steps do not
    /// get its ServiceAccount.
    #[test]
    fn a_baseline_with_a_service_account_is_warned_about() {
        let warnings = PlacementConfig {
            baseline: Some(json!({ "spec": { "serviceAccountName": "ci-base" } })),
            ..Default::default()
        }
        .warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("the baseline sets `serviceAccountName`")
                && warnings[0].contains("fork pull requests' steps included")
                && warnings[0].contains("`identities:`"),
            "{}",
            warnings[0]
        );
    }
}
