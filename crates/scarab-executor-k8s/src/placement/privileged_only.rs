//! Which nodes a Step with a **privileged grant** runs on (git-bug 625c337).
//! `privileged`, or a capability beyond Docker's default set, can let a
//! container reach its node, and with it the Secrets of every Pod there. Such
//! a Step runs only on a placement profile the operator marked
//! `privileged_only`, and no other Step may name one. Two such Steps on one
//! node can still read each other's Secrets.
//!
//! The mark is the operator's word: Scarab does not look at the nodes. What
//! the config itself shows to be wrong is refused when the server starts
//! ([`PlacementConfig::validate_privileged_only`]) or warned about
//! ([`PlacementConfig::privileged_only_warnings`]).

use super::fragment::{container_grants, privileged_grants};
use super::only_for::is_open_to;
use super::{PlacementConfig, RunProject};
use crate::author_overlay::listed;
use scarab_engine::StepSpec;
use scarab_pipeline::PlacementProfile;
use serde_json::Value;
use std::path::Path;

/// Where the kubelet keeps the volumes of the Pods on its node, their Secrets
/// among them.
const KUBELET_DIR: &str = "/var/lib/kubelet";

/// A privileged grant, as every message here says it.
const A_GRANT: &str = "`privileged` or a capability beyond Docker's default set";

/// `` `a`, `b` and `c` ``.
fn quoted(items: &[String]) -> String {
    joined(&items.iter().map(|i| format!("`{i}`")).collect::<Vec<_>>())
}

/// `a, b and c`.
fn joined(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// Why a Step cannot be placed as it is written.
#[derive(Debug)]
pub(super) enum PrivilegedOnlyRefusal {
    /// It names a privileged-only profile and has no privileged grant.
    NotEntitled { profile: String },
    /// It has a privileged grant, and the config holds no such profile.
    NoProfile,
    /// It has a privileged grant, and no such profile is open to its Project.
    NoneOpen,
    /// It has a privileged grant and names none of several such profiles open
    /// to its Project.
    SeveralProfiles,
}

impl PrivilegedOnlyRefusal {
    /// The refusal of `step`, which holds `grants`, at Run creation and at
    /// launch. It names no profile the author did not write (git-bug
    /// 387f0a3).
    pub(super) fn message(&self, step: &str, grants: &[String]) -> String {
        let needs = || {
            format!(
                "step `{step}` uses {}. A step with {A_GRANT} runs only on a privileged-only \
                 placement profile, and this install has",
                quoted(grants),
            )
        };
        match self {
            PrivilegedOnlyRefusal::NotEntitled { profile } => format!(
                "placement profile `{profile}` is only for a step with {A_GRANT}; step `{step}` \
                 has neither. Name it only for a step that does (for an invoke, \
                 `placement_profiles: {{ <step id>: [{profile}] }}`)"
            ),
            PrivilegedOnlyRefusal::NoProfile => {
                format!("{} none. Ask the operator to add one", needs())
            }
            PrivilegedOnlyRefusal::NoneOpen => format!(
                "{} none open to this Project. Ask the operator to open one to it",
                needs()
            ),
            PrivilegedOnlyRefusal::SeveralProfiles => format!(
                "{} more than one. Name one in `placement_profiles`; the operator has the names",
                needs()
            ),
        }
    }
}

/// Who gave a Step a profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GivenBy {
    /// The Step names it.
    Step,
    /// It is the `default: true` one, and the Step names none.
    Default,
    /// Scarab added the privileged-only one to a Step with a privileged
    /// grant that names none.
    Scarab,
}

/// The privileged-only profile a Step with a privileged grant gets, as the
/// placement config says now: for the Run page and the launch log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivilegedPlacement {
    pub profile: String,
    /// Scarab added the profile; the Step does not name it.
    pub added: bool,
    /// The grants that need it: `privileged`, or a capability as the
    /// Pipeline spells it.
    pub because: Vec<String>,
}

impl PlacementConfig {
    fn privileged_only_profiles(&self) -> impl Iterator<Item = &PlacementProfile> {
        self.profiles.iter().filter(|p| p.privileged_only)
    }

    /// Checks the profiles `names` against the grants a Step of `project`
    /// holds, and returns the privileged-only profile Scarab adds to them.
    /// `Ok(None)`: nothing to add. Only the profiles open to `project` count.
    /// With none of them open, `allow_privileged_on_shared_nodes` does not
    /// apply: the operator closed the profile to this Project, and other
    /// Pods' nodes give it more, not less. The caller refuses a closed profile
    /// in `names`.
    fn privileged_only_to_add(
        &self,
        names: &[String],
        grants: &[String],
        project: Option<RunProject<'_>>,
    ) -> Result<Option<&PlacementProfile>, PrivilegedOnlyRefusal> {
        let named = names
            .iter()
            .find(|name| self.profile(name).is_some_and(|p| p.privileged_only));
        if grants.is_empty() {
            return match named {
                Some(name) => Err(PrivilegedOnlyRefusal::NotEntitled {
                    profile: name.clone(),
                }),
                None => Ok(None),
            };
        }
        if named.is_some() {
            return Ok(None);
        }
        let mut open = self
            .privileged_only_profiles()
            .filter(|p| is_open_to(p, project));
        match (open.next(), open.next()) {
            (Some(only), None) => Ok(Some(only)),
            (Some(_), Some(_)) => Err(PrivilegedOnlyRefusal::SeveralProfiles),
            (None, _) if self.privileged_only_profiles().next().is_some() => {
                Err(PrivilegedOnlyRefusal::NoneOpen)
            }
            (None, _) if self.allow_privileged_on_shared_nodes => Ok(None),
            (None, _) => Err(PrivilegedOnlyRefusal::NoProfile),
        }
    }

    /// Why `step` of `project`, which names the profiles `names` and was
    /// admitted with these grants, cannot be placed. Run creation and the
    /// launch both ask here.
    pub(super) fn privileged_only_refusal(
        &self,
        step: &str,
        names: &[String],
        privileged: bool,
        add_capabilities: &[String],
        project: Option<RunProject<'_>>,
    ) -> Option<String> {
        let grants = privileged_grants(privileged, add_capabilities);
        self.privileged_only_to_add(names, &grants, project)
            .err()
            .map(|refusal| refusal.message(step, &grants))
    }

    /// The profiles a Step with `spec` gets, in the order they are merged:
    /// the ones it names, or the default one, then the privileged-only one,
    /// whose choice of nodes no other profile may replace. The default one is
    /// left out when Scarab adds one: the two could choose nodes no node is
    /// both of. Names the registry does not hold or that are not open to the
    /// Run's Project are left out, and nothing is added to a Step that is
    /// refused; `step_layers` refuses all three first.
    pub(super) fn profiles_for(&self, spec: &StepSpec) -> Vec<(&PlacementProfile, GivenBy)> {
        let names = &spec.placement_profiles;
        let grants = privileged_grants(spec.privileged, &spec.add_capabilities);
        let project = RunProject::of(spec);
        let added = self
            .privileged_only_to_add(names, &grants, project)
            .ok()
            .flatten();
        let default = self
            .default_profile()
            .filter(|_| names.is_empty() && added.is_none());
        let (privileged_only, others): (Vec<_>, Vec<_>) = names
            .iter()
            .filter_map(|name| self.profile(name))
            .filter(|p| is_open_to(p, project))
            .map(|p| (p, GivenBy::Step))
            .partition(|(p, _)| p.privileged_only);
        others
            .into_iter()
            .chain(default.map(|p| (p, GivenBy::Default)))
            .chain(privileged_only)
            .chain(added.map(|p| (p, GivenBy::Scarab)))
            .collect()
    }

    /// Whether every profile the Step with `spec` names is in the registry
    /// and open to its Run's Project. The launch refuses it otherwise, so it
    /// runs nowhere.
    fn may_have_the_profiles_of(&self, spec: &StepSpec) -> bool {
        let project = RunProject::of(spec);
        spec.placement_profiles
            .iter()
            .all(|name| self.profile(name).is_some_and(|p| is_open_to(p, project)))
    }

    /// The privileged-only profile a Step with `spec` gets. Of two it names,
    /// the last, whose choice of nodes wins. `None`: the Step has no
    /// privileged grant, or no such profile can be given to it.
    pub fn privileged_placement(&self, spec: &StepSpec) -> Option<PrivilegedPlacement> {
        let because = privileged_grants(spec.privileged, &spec.add_capabilities);
        if because.is_empty() || !self.may_have_the_profiles_of(spec) {
            return None;
        }
        let (profile, by) = self
            .profiles_for(spec)
            .into_iter()
            .rfind(|(p, _)| p.privileged_only)?;
        Some(PrivilegedPlacement {
            profile: profile.name.clone(),
            added: by == GivenBy::Scarab,
            because,
        })
    }

    /// Whether a Step with `spec` has a privileged grant and is launched all
    /// the same with no privileged-only profile, on the nodes of other Pods
    /// (`allow_privileged_on_shared_nodes`).
    pub fn runs_privileged_on_shared_nodes(&self, spec: &StepSpec) -> bool {
        let grants = privileged_grants(spec.privileged, &spec.add_capabilities);
        !grants.is_empty()
            && self.may_have_the_profiles_of(spec)
            && self
                .privileged_only_to_add(&spec.placement_profiles, &grants, RunProject::of(spec))
                .is_ok()
            && self.privileged_placement(spec).is_none()
    }

    /// The mistakes in a privileged-only profile the server refuses to start
    /// with. The chart refuses the same (`templates/configmap-placement.yaml`),
    /// before an upgrade stops the old server.
    pub(super) fn validate_privileged_only(&self) -> Result<(), String> {
        for p in self.privileged_only_profiles() {
            let name = &p.name;
            let k8s = p.k8s.as_ref().unwrap_or(&Value::Null);
            if !chooses_nodes(k8s) && !names_runtime_class(k8s) {
                return Err(format!(
                    "placement profile `{name}` is marked `privileged_only` and does not say \
                     where its Pods run; set `spec.nodeSelector`, a required node affinity or \
                     `spec.runtimeClassName` in its `k8s`"
                ));
            }
            if p.default {
                return Err(format!(
                    "placement profile `{name}` sets both `privileged_only` and `default`; a \
                     step that names no profile would run on it"
                ));
            }
            if p.registry_auth_only {
                return Err(format!(
                    "placement profile `{name}` sets both `privileged_only` and \
                     `registry_auth_only`; use two profiles, and name both on a step that needs \
                     both"
                ));
            }
            // A Step names a profile and gets the first entry of that name.
            if self.profiles.iter().filter(|o| o.name == *name).count() > 1 {
                return Err(format!(
                    "placement profile `{name}` is marked `privileged_only` and another profile \
                     has the same name"
                ));
            }
        }
        Ok(())
    }

    /// What the server warns about when it loads the config: nodes of a
    /// privileged-only profile that another Pod can be scheduled on, as far
    /// as the config shows it, `allow_privileged_on_shared_nodes`, and a
    /// layer that opens the node to a Step by itself.
    pub(super) fn privileged_only_warnings(&self) -> Vec<String> {
        // With a runtimeClass the operator says that each Pod has its own VM.
        let mut out: Vec<String> = self
            .privileged_only_profiles()
            .filter(|p| !p.k8s.as_ref().is_some_and(names_runtime_class))
            .filter_map(|p| self.shared_nodes_warning(p))
            .collect();
        if self.allow_privileged_on_shared_nodes {
            out.push(match self.privileged_only_profiles().next() {
                None => format!(
                    "placement config: `allow_privileged_on_shared_nodes` is set and no \
                     placement profile is `privileged_only`, so a step with {A_GRANT} may be able \
                     to read the Secrets of every Pod on its node"
                ),
                Some(p) => format!(
                    "placement config: `allow_privileged_on_shared_nodes` has no effect while \
                     placement profile `{}` is `privileged_only`; it takes effect again if that \
                     profile is removed. Remove the key",
                    p.name
                ),
            });
        }
        out.extend(self.self_privileged_warnings());
        out
    }

    /// The warning for privileged-only profile `p`: it names no taint, or
    /// another layer tolerates one of its taints too.
    fn shared_nodes_warning(&self, p: &PlacementProfile) -> Option<String> {
        let name = &p.name;
        let own: Vec<&Value> = p
            .k8s
            .iter()
            .flat_map(tolerations)
            .filter(|t| !text(t, "key").is_empty())
            .collect();
        if own.is_empty() {
            return Some(format!(
                "placement config: the privileged-only placement profile `{name}` names no taint \
                 in its tolerations, so nothing shows that other Pods stay off its nodes. \
                 A step with {A_GRANT} may be able to read the Secrets of every Pod on its node. \
                 Taint the nodes and tolerate that taint in `{name}` only"
            ));
        }
        // The layers other Pods get, each with which of `own` it tolerates
        // too. A Step can get them all, so together they open a node.
        let tolerated = |layer: &Value| -> Vec<bool> {
            let theirs = tolerations(layer);
            own.iter()
                .map(|o| theirs.iter().any(|t| covers(t, o)))
                .collect()
        };
        let baseline = self
            .baseline
            .as_ref()
            .map(|layer| ("the baseline".to_string(), tolerated(layer)));
        let profiles = self
            .profiles
            .iter()
            .filter(|p| !p.privileged_only)
            .filter_map(|p| {
                let source = format!("placement profile `{}`", p.name);
                Some((source, tolerated(p.k8s.as_ref()?)))
            });
        let keys = &self.author_overlay.toleration_keys;
        let overlay = (
            "`author_overlay.toleration_keys`".to_string(),
            own.iter().map(|o| listed(keys, text(o, "key"))).collect(),
        );
        let (also, covered): (Vec<String>, Vec<Vec<bool>>) = baseline
            .into_iter()
            .chain(profiles)
            .chain([overlay])
            .filter(|(_, covered)| covered.contains(&true))
            .unzip();
        if also.is_empty() {
            return None;
        }
        let also = joined(&also);
        let every_taint = (0..own.len()).all(|taint| covered.iter().any(|layer| layer[taint]));
        let (nodes, taint, advice) = if every_taint {
            (
                format!("the nodes of the privileged-only placement profile `{name}`"),
                "every taint it tolerates is",
                format!("Use a taint that only `{name}` tolerates"),
            )
        } else {
            (
                format!(
                    "a node of the privileged-only placement profile `{name}` that has no other \
                     taint"
                ),
                "a taint it tolerates is",
                format!(
                    "Give each node a taint that only `{name}` tolerates, and leave out of \
                     `{name}` a toleration the baseline already has"
                ),
            )
        };
        Some(format!(
            "placement config: Pods of other steps can be scheduled on {nodes}, because {taint} \
             also tolerated by {also}. A step with {A_GRANT} may be able to read the Secrets of \
             every Pod on its node. {advice}"
        ))
    }

    /// The warning for each layer other than a privileged-only profile that
    /// by itself opens the way to other Pods' Secrets ([`opens_the_node`]): a
    /// Step gets that by naming the profile, or without naming any, and no
    /// privilege grant is asked for.
    fn self_privileged_warnings(&self) -> Vec<String> {
        let default = self.default_profile().map(|p| &p.name);
        let baseline = self.baseline.as_ref().map(|layer| {
            (
                "the baseline".to_string(),
                "every step, a fork pull request's included,",
                layer,
            )
        });
        let profiles = self
            .profiles
            .iter()
            .filter(|p| !p.privileged_only)
            .filter_map(|p| {
                // A fork never gets a `registry_auth_only` profile.
                let steps = if p.registry_auth_only {
                    "a step with `registry_auth` that names it"
                } else if default == Some(&p.name) {
                    "every step that names it or names no placement profile, a fork pull request's \
                     included,"
                } else if self.allows_fork_code(p) {
                    "any step that names it, a fork pull request's included,"
                } else {
                    "any step that names it, except a fork pull request's,"
                };
                Some((
                    format!("placement profile `{}`", p.name),
                    steps,
                    p.k8s.as_ref()?,
                ))
            });
        baseline
            .into_iter()
            .chain(profiles)
            .filter_map(|(source, steps, layer)| {
                let opens = opens_the_node(layer);
                (!opens.is_empty()).then(|| {
                    format!(
                        "placement config: {source} {}; {steps} gets that with no privilege \
                         grant, and may be able to read the Secrets of other Pods on its node. In \
                         a profile marked `privileged_only` it reaches only steps with such a \
                         grant",
                        joined(&opens)
                    )
                })
            })
            .collect()
    }
}

/// `field` of `value` as text, empty when it holds none.
fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

fn names_runtime_class(k8s: &Value) -> bool {
    k8s.get("spec")
        .is_some_and(|spec| !text(spec, "runtimeClassName").is_empty())
}

/// Whether Pod fragment `k8s` requires a kind of node. A preferred affinity
/// does not, and `nodeName` skips the scheduler and with it the taints.
fn chooses_nodes(k8s: &Value) -> bool {
    let selector = k8s
        .pointer("/spec/nodeSelector")
        .and_then(Value::as_object)
        .is_some_and(|labels| labels.values().any(|v| !v.is_null()));
    let affinity = k8s
        .pointer(
            "/spec/affinity/nodeAffinity/requiredDuringSchedulingIgnoredDuringExecution/\
             nodeSelectorTerms",
        )
        .and_then(Value::as_array)
        .is_some_and(|terms| !terms.is_empty());
    selector || affinity
}

fn tolerations(k8s: &Value) -> &[Value] {
    k8s.pointer("/spec/tolerations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// Whether toleration `other` tolerates a taint that `own` tolerates, as
/// Kubernetes matches a toleration to a taint: an empty effect is every
/// effect, a toleration without a key is every taint, and an operator that is
/// absent is `Equal`.
fn covers(other: &Value, own: &Value) -> bool {
    let effects = (text(other, "effect"), text(own, "effect"));
    let same_effect = effects.0 == effects.1 || effects.0.is_empty() || effects.1.is_empty();
    let equal = |t: &Value| matches!(text(t, "operator"), "" | "Equal");
    let same_taint = text(other, "key").is_empty()
        || (text(other, "key") == text(own, "key")
            && (text(other, "value") == text(own, "value") || !equal(other) || !equal(own)));
    same_effect && same_taint
}

/// What in Pod fragment `k8s` leads to the Secrets of other Pods on the node:
/// a privileged grant on a container, the node's process namespace, or a
/// `hostPath` volume that holds the kubelet's directory or part of it, where
/// the Secrets of every Pod are mounted. Not all that can: `hostNetwork`,
/// `hostIPC` and other `hostPath` volumes, which caches use, are not named.
fn opens_the_node(k8s: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let grants = container_grants(k8s);
    if !grants.is_empty() {
        out.push(format!("gives a container {}", quoted(&grants)));
    }
    if k8s.pointer("/spec/hostPID") == Some(&true.into()) {
        out.push("sets `hostPID: true`".to_string());
    }
    let paths: Vec<String> = k8s
        .pointer("/spec/volumes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|volume| volume.pointer("/hostPath/path")?.as_str())
        .filter(|path| {
            let (path, kubelet) = (Path::new(path), Path::new(KUBELET_DIR));
            path.is_absolute() && (kubelet.starts_with(path) || path.starts_with(kubelet))
        })
        .map(str::to_string)
        .collect();
    if !paths.is_empty() {
        out.push(format!("adds a hostPath volume of {}", quoted(&paths)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::apply_placement;
    use crate::test_support::{busybox, pod_for};
    use scarab_engine::ExecError;
    use serde_json::json;
    use std::collections::BTreeMap;

    /// The placement file, as the server parses it.
    fn config(value: Value) -> PlacementConfig {
        serde_json::from_value(value).unwrap()
    }

    fn with_profiles(profiles: Value) -> PlacementConfig {
        config(json!({ "profiles": profiles }))
    }

    /// `shed`, the privileged-only profile, on nodes of its own.
    fn shed() -> Value {
        json!({ "name": "shed", "privileged_only": true, "k8s": { "spec": {
            "nodeSelector": { "pool": "shed" },
            "tolerations": [{
                "key": "dedicated", "operator": "Equal",
                "value": "scarab-privileged", "effect": "NoSchedule",
            }],
        } } })
    }

    fn step(privileged: bool, add_capabilities: &[&str], profiles: &[&str]) -> StepSpec {
        let mut spec = busybox();
        spec.privileged = privileged;
        spec.add_capabilities = add_capabilities.iter().map(|c| c.to_string()).collect();
        spec.placement_profiles = profiles.iter().map(|p| p.to_string()).collect();
        spec
    }

    fn node_selector(spec: &StepSpec, placement: &PlacementConfig) -> BTreeMap<String, String> {
        apply_placement(pod_for(spec), "flash", spec, placement)
            .expect("placed")
            .spec
            .unwrap()
            .node_selector
            .unwrap_or_default()
    }

    /// The list says what is safe, so a spelling it does not know is a
    /// privileged grant.
    #[test]
    fn a_capability_outside_dockers_default_set_is_a_privileged_grant() {
        let grants = |capability: &str| privileged_grants(false, &[capability.to_string()]);
        for safe in ["CHOWN", "cap_net_raw"] {
            assert!(grants(safe).is_empty(), "{safe}");
        }
        for unsafe_one in [
            "SYS_ADMIN",
            "CAP_SYS_ADMIN",
            "sys_admin",
            "ALL",
            "",
            " CHOWN",
            "CAP_CAP_CHOWN",
            "ſETUID",
        ] {
            assert_eq!(grants(unsafe_one), [unsafe_one]);
        }
        assert_eq!(privileged_grants(true, &[]), ["privileged"]);
    }

    #[test]
    fn a_mistake_in_a_privileged_only_profile_is_refused_at_start() {
        let selector = json!({ "spec": { "nodeSelector": { "pool": "shed" } } });
        let entry = |k8s: Value| json!({ "name": "shed", "privileged_only": true, "k8s": k8s });
        let required = json!({ "requiredDuringSchedulingIgnoredDuringExecution": {
            "nodeSelectorTerms": [{ "matchExpressions": [{ "key": "pool", "operator": "Exists" }] }],
        } });
        let preferred = json!({ "preferredDuringSchedulingIgnoredDuringExecution": [{
            "weight": 100,
            "preference": { "matchExpressions": [{ "key": "pool", "operator": "Exists" }] },
        }] });
        for valid in [
            selector.clone(),
            json!({ "spec": { "affinity": { "nodeAffinity": required } } }),
            json!({ "spec": { "runtimeClassName": "kata" } }),
        ] {
            assert_eq!(with_profiles(json!([entry(valid)])).validate(), Ok(()));
        }

        let nowhere = "does not say where its Pods run";
        let mut also_default = entry(selector.clone());
        also_default["default"] = json!(true);
        let mut also_push = entry(selector.clone());
        also_push["registry_auth_only"] = json!(true);
        for (profiles, says) in [
            (
                json!([{ "name": "shed", "privileged_only": true }]),
                nowhere,
            ),
            (
                json!([entry(json!({ "spec": { "nodeSelector": { "a": null } } }))]),
                nowhere,
            ),
            (
                json!([entry(
                    json!({ "spec": { "affinity": { "nodeAffinity": preferred } } })
                )]),
                nowhere,
            ),
            (
                json!([also_default]),
                "both `privileged_only` and `default`",
            ),
            (json!([also_push]), "and `registry_auth_only`"),
            (
                json!([{ "name": "shed", "k8s": selector }, entry(selector.clone())]),
                "another profile has the same name",
            ),
        ] {
            let refused = with_profiles(profiles.clone()).validate().unwrap_err();
            assert!(
                refused.contains("placement profile `shed`") && refused.contains(says),
                "{profiles}: {refused}"
            );
        }
    }

    /// A Step with a privileged grant that names no profile runs on the one
    /// privileged-only profile, without the default one's choice of nodes.
    /// With none, or with more than one, its launch is refused.
    #[test]
    fn a_privileged_step_runs_only_on_the_privileged_only_profile() {
        let base = json!({ "name": "base", "default": true,
            "k8s": { "spec": { "nodeSelector": { "disk": "ssd" } } } });
        let one = with_profiles(json!([base, shed()]));
        let on_shed = BTreeMap::from([("pool".to_string(), "shed".to_string())]);
        let on_base = BTreeMap::from([("disk".to_string(), "ssd".to_string())]);

        let mut vault = shed();
        vault["name"] = json!("vault");
        let several = with_profiles(json!([base, shed(), vault]));
        let none = with_profiles(json!([base]));
        for (spec, uses) in [
            (step(true, &[], &[]), "step `flash` uses `privileged`."),
            (
                step(false, &["SYS_ADMIN"], &[]),
                "step `flash` uses `SYS_ADMIN`.",
            ),
        ] {
            assert_eq!(node_selector(&spec, &one), on_shed, "{uses}");
            for (placement, why) in [(&none, "has none."), (&several, "has more than one.")] {
                let refused = apply_placement(pod_for(&spec), "flash", &spec, placement)
                    .unwrap_err()
                    .into_exec_error();
                let ExecError::Refused(text) = refused else {
                    panic!("the scheduler would retry it: {refused:?}");
                };
                assert!(text.contains(uses) && text.contains(why), "{text}");
            }
        }
        assert_eq!(node_selector(&step(false, &["CHOWN"], &[]), &one), on_base);

        // `allow_privileged_on_shared_nodes` leaves the Step where it ran
        // before, and changes nothing once there is a privileged-only profile.
        for (mut placement, want) in [(none, on_base), (one, on_shed)] {
            placement.allow_privileged_on_shared_nodes = true;
            assert_eq!(node_selector(&step(true, &[], &[]), &placement), want);
            assert!(!placement.runs_privileged_on_shared_nodes(&step(true, &[], &["gone"])));
        }
    }

    // Attack: the operator opens a privileged-only profile to one Project, and
    // a Step with a privileged grant of another Project names none. Safe
    // outcome: Scarab adds only a profile open to that Project; with none it
    // refuses the Step, on an install that allows shared nodes too, and the
    // Run page names no closed profile.
    #[test]
    fn a_privileged_step_gets_only_a_privileged_only_profile_open_to_its_project() {
        let only_for = |name: &str, project: &str| {
            let mut profile = shed();
            profile["name"] = json!(name);
            profile["only_for"] = json!({ "projects": [project] });
            profile
        };
        let mut placement = with_profiles(json!([
            only_for("acme-shed", "acme/web"),
            only_for("globex-shed", "globex/web"),
        ]));
        placement.allow_privileged_on_shared_nodes = true;
        let of = |org: &str, profiles: &[&str]| StepSpec {
            org: Some(org.into()),
            project: Some("web".into()),
            ..step(true, &[], profiles)
        };

        let placed = placement.privileged_placement(&of("acme", &[])).unwrap();
        assert_eq!((placed.profile.as_str(), placed.added), ("acme-shed", true));
        assert_eq!(node_selector(&of("acme", &[]), &placement)["pool"], "shed");

        for (spec, says) in [
            (of("other", &[]), "has none open to this Project"),
            (step(true, &[], &[]), "has none open to this Project"),
            (of("acme", &["globex-shed"]), "`globex-shed`"),
        ] {
            assert_eq!(placement.privileged_placement(&spec), None);
            assert!(!placement.runs_privileged_on_shared_nodes(&spec));
            let refused = apply_placement(pod_for(&spec), "flash", &spec, &placement)
                .unwrap_err()
                .to_string();
            assert!(
                refused.contains(says) && !refused.contains("acme"),
                "{refused}"
            );
        }
    }

    // Attack: the author of a Step with a privileged grant names an ordinary profile after the privileged-only one, so that its node choice replaces the other's and the container runs beside other Steps' Secrets. Safe outcome: the privileged-only profile is merged last, whatever order the author writes.
    #[test]
    fn a_profile_named_after_the_privileged_only_one_does_not_move_the_step() {
        let placement = with_profiles(json!([
            { "name": "big", "k8s": { "spec": { "nodeSelector": { "pool": "big" } } } },
            shed(),
        ]));
        let spec = step(true, &[], &["shed", "big"]);
        assert_eq!(node_selector(&spec, &placement)["pool"], "shed");
    }

    /// The server's log names each layer of the config that lets another Pod
    /// onto the nodes of a privileged-only profile.
    #[test]
    fn a_layer_that_opens_the_privileged_nodes_is_warned_about() {
        let warnings = |baseline: Value, more: Value, keys: Value, shed: Value| {
            config(json!({
                "baseline": { "spec": { "tolerations": baseline } },
                "profiles": [
                    { "name": "big", "k8s": { "spec": { "tolerations": more } } },
                    shed,
                ],
                "author_overlay": { "toleration_keys": keys },
            }))
            .warnings()
        };
        let ci = json!([{ "key": "dedicated", "value": "ci", "effect": "NoSchedule" }]);
        let every_value = json!([{ "key": "dedicated", "operator": "Exists" }]);
        let every_taint = json!([{ "operator": "Exists" }]);
        let none = json!([]);

        let quiet = warnings(ci.clone(), ci.clone(), json!(["gpu"]), shed());
        assert!(quiet.is_empty(), "{quiet:?}");
        for (baseline, more, keys, by) in [
            (
                &every_value,
                &none,
                json!([]),
                "on the nodes of the privileged-only placement profile `shed`, because every \
                 taint it tolerates is also tolerated by the baseline.",
            ),
            (&every_taint, &none, json!([]), "tolerated by the baseline."),
            (
                &ci,
                &every_value,
                json!(["dedicated"]),
                "tolerated by placement profile `big` and `author_overlay.toleration_keys`.",
            ),
        ] {
            let got = warnings(baseline.clone(), more.clone(), keys, shed());
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].contains("`shed`") && got[0].contains(by), "{got:?}");
        }

        // A toleration of `NoExecute` alone does not pass a `NoSchedule` taint.
        let no_execute =
            json!([{ "key": "dedicated", "operator": "Exists", "effect": "NoExecute" }]);
        let quiet = warnings(no_execute, none.clone(), json!([]), shed());
        assert!(quiet.is_empty(), "{quiet:?}");

        // Nodes with two taints: one the baseline tolerates too, and then
        // both, the second through a profile.
        let mut two_taints = shed();
        let own = two_taints["k8s"]["spec"]["tolerations"].as_array_mut();
        own.unwrap().push(ci[0].clone());
        for (more, says) in [
            (&none, "`shed` that has no other taint, because a taint"),
            (&every_value, "because every taint"),
        ] {
            let got = warnings(ci.clone(), more.clone(), json!([]), two_taints.clone());
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].contains(says), "{got:?}");
        }

        for no_key in [none.clone(), every_taint.clone()] {
            let mut untainted = shed();
            untainted["k8s"]["spec"]["tolerations"] = no_key;
            let got = warnings(ci.clone(), none.clone(), json!([]), untainted);
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].contains("`shed` names no taint"), "{got:?}");
        }

        let mut own_vm = shed();
        own_vm["k8s"]["spec"]["runtimeClassName"] = json!("kata");
        let got = warnings(every_taint, none, json!([]), own_vm);
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn allowing_shared_nodes_is_warned_about() {
        for (profiles, says) in [
            (
                json!([]),
                "may be able to read the Secrets of every Pod on its node",
            ),
            (
                json!([shed()]),
                "has no effect while placement profile `shed`",
            ),
        ] {
            let got = config(json!({
                "allow_privileged_on_shared_nodes": true,
                "profiles": profiles,
            }))
            .warnings();
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].contains(says), "{got:?}");
        }
    }

    /// A profile that makes a container privileged by itself gives any author
    /// what a grant is asked for. It is no news on a privileged-only one.
    #[test]
    fn a_layer_that_opens_the_node_by_itself_is_warned_about() {
        let mut dind = shed();
        dind["name"] = json!("dind");
        dind["k8s"]["spec"]["containers"] =
            json!([{ "name": "dockerd", "securityContext": { "privileged": true } }]);
        assert!(with_profiles(json!([dind])).warnings().is_empty());
        dind["privileged_only"] = json!(false);
        let got = with_profiles(json!([dind])).warnings();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(
            got[0].contains("placement profile `dind` gives a container `privileged`")
                && got[0].contains("except a fork pull request's"),
            "{got:?}"
        );
        dind["allow_fork_code"] = json!(true);
        let got = with_profiles(json!([dind])).warnings();
        assert!(got[0].contains("fork pull request's included"), "{got:?}");

        // The same in the baseline, and the other ways to those Secrets. A
        // hostPath a cache uses is not one.
        let baseline = |spec: Value| config(json!({ "baseline": { "spec": spec } })).warnings();
        let host_path =
            |path: &str| json!({ "volumes": [{ "name": "v", "hostPath": { "path": path } }] });
        for (spec, says) in [
            (
                json!({ "initContainers": [{
                    "name": "sysctl",
                    "securityContext": { "capabilities": { "add": ["SYS_ADMIN"] } },
                }] }),
                "gives a container `SYS_ADMIN`",
            ),
            (json!({ "hostPID": true }), "sets `hostPID: true`"),
            (host_path("/"), "a hostPath volume of `/`"),
            (host_path("/var/lib/"), "a hostPath volume of `/var/lib/`"),
            (
                host_path("/var/lib/kubelet/pods"),
                "a hostPath volume of `/var/lib/kubelet/pods`",
            ),
        ] {
            let got = baseline(spec);
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(
                got[0].contains("the baseline") && got[0].contains(says),
                "{got:?}"
            );
        }
        for spec in [
            host_path("/var/lib/kubelet-cache"),
            host_path("/mnt/cache"),
            json!({ "hostNetwork": true, "hostIPC": true }),
        ] {
            assert_eq!(baseline(spec), Vec::<String>::new());
        }
    }
}
