//! The operator's placement config (ADR-0055): the baseline every step Pod gets
//! and the named PlacementProfiles a step may ask for.

use crate::author_overlay::AuthorOverlayConfig;
use fork_code::fork_code_refusal;
use only_for::{is_open_to, only_for_refusal};
use privileged_only::GivenBy;
use scarab_engine::StepSpec;
use service_account::{beside_identities_refusal, shared_layer_for, without_service_account};

mod fork_code;
pub(crate) mod fragment;
mod node_metadata;
mod only_for;
mod privileged_only;
pub(crate) mod service_account;
mod upstream_node;
pub use only_for::RunProject;
pub use privileged_only::PrivilegedPlacement;
pub use service_account::SharedServiceAccount;
pub(crate) use upstream_node::UpstreamNodes;

/// Operator-owned placement config (ADR-0055): the cluster **baseline** stamped
/// onto every step Pod plus the named **PlacementProfile** registry a step selects
/// from. Owned by the operator (server/executor config), never by a pipeline.
/// Default (empty) = no placement mutation, preserving the pre-0055 behavior.
/// Deserializable so an operator supplies it as one gitops-managed file
/// (`SCARAB_PLACEMENT_CONFIG_FILE`), never in a pipeline.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlacementConfig {
    /// A raw **Pod** fragment (`{"spec": {"tolerations": …}}`, not a bare
    /// pod-spec) merge-patched onto **every** step Pod first — the pain-killer
    /// for tainted clusters (default tolerations/nodeSelector). A key other than
    /// `metadata`/`spec` is dropped silently when the merged Pod is decoded.
    /// `None` = no baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<serde_json::Value>,
    /// Default step container resources. Each axis (CPU, memory) a step's own
    /// `resources` does not mention is taken from here, request and limit
    /// together (GH 286). A limit must have its request and be at least it
    /// ([`PlacementConfig::validate`]).
    #[serde(default)]
    pub default_resources: scarab_pipeline::Resources,
    /// Set no CPU limit on any step container (a step Pod's or a debug Pod's
    /// shell), whatever the step or `default_resources` says; the CPU request
    /// stays. Operator-only: a pipeline cannot ask for it. Operators turn it
    /// on where a CPU limit costs more than it protects: the kernel throttles
    /// a container at its limit even when the node has idle CPU, which slows
    /// compiles and test runs and can time out what waits on them. Memory
    /// limits are kept, and a require-resource-limits admission policy that
    /// checks `requests.cpu`, `requests.memory` and `limits.memory` still
    /// admits the Pods.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omit_step_cpu_limit: bool,
    /// Prefer the node the upstream ran on (GH 287). A step with exactly one
    /// upstream step gets a soft node affinity (`preferredDuringScheduling`,
    /// weight 50) for the node its upstream's latest successful Pod ran on,
    /// so the images the upstream pulled may already be in that node's cache.
    /// The workspace is not node-local: Pods fetch it from the Depot. A gate
    /// as the sole upstream has no Pod, so the step gets no preference. Added
    /// to whatever affinity the baseline or a profile sets, never in place of
    /// it. On by default; an operator turns it off with `false`.
    #[serde(default = "default_prefer_upstream_node")]
    pub prefer_upstream_node: bool,
    /// The named profile registry. A step's `placement_profiles` are resolved
    /// against this by name; an unknown name fails the launch (fail-closed).
    #[serde(default)]
    pub profiles: Vec<scarab_pipeline::PlacementProfile>,
    /// The label, annotation and toleration keys a step author's
    /// `k8s_overlay` may set. Unset: the shipped default, which lists no
    /// annotation or toleration key and the label keys in
    /// [`DEFAULT_AUTHOR_LABEL_KEYS`].
    #[serde(default)]
    pub author_overlay: AuthorOverlayConfig,
    /// A Step with a privileged grant (`privileged`, or a capability beyond
    /// Docker's default set) runs on the nodes of other Pods, where it may
    /// be able to read their Secrets, while no profile is `privileged_only`. For an
    /// install that cannot set nodes apart. With such a profile it changes
    /// nothing. Off by default: the Step is refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_privileged_on_shared_nodes: bool,
    /// The orgs whose Pods may reach the cloud's node metadata service
    /// (`placement/node_metadata.rs`). Not a key of the placement file, the
    /// server fills it in: the chart renders its NetworkPolicy from the same
    /// value (`scarab.nodeMetadata.allowedOrgs`).
    #[serde(skip)]
    pub node_metadata_orgs: Vec<String>,
}

fn default_prefer_upstream_node() -> bool {
    true
}

impl Default for PlacementConfig {
    fn default() -> Self {
        Self {
            baseline: None,
            default_resources: Default::default(),
            omit_step_cpu_limit: false,
            prefer_upstream_node: true,
            profiles: Vec::new(),
            author_overlay: Default::default(),
            allow_privileged_on_shared_nodes: false,
            node_metadata_orgs: Vec::new(),
        }
    }
}

impl PlacementConfig {
    /// The checks the server makes when it loads the config:
    /// `default_resources` has no limit without its request, below it, or
    /// zero; a profile that carries a registry credential
    /// (`registry_auth_only`) cannot be the `default`, which a Step gets
    /// without naming any; each `author_overlay` entry is a key,
    /// `prefix/*` or `*`; a `privileged_only` profile says where its Pods
    /// run and is not another kind of profile too; the `default` profile
    /// is not kept from fork code; and an `only_for` names Orgs and Projects
    /// and is not on the `default` profile.
    pub fn validate(&self) -> Result<(), String> {
        let problems = self.default_resources.problems();
        if !problems.is_empty() {
            return Err(format!(
                "placement config: default_resources: {}",
                problems.join("; ")
            ));
        }
        self.author_overlay.validate()?;
        for p in &self.profiles {
            if p.default && p.registry_auth_only {
                return Err(format!(
                    "placement profile `{}` sets both `default` and `registry_auth_only`; a \
                     profile that carries a registry credential cannot be the default",
                    p.name
                ));
            }
        }
        self.validate_privileged_only()?;
        self.validate_fork_code()?;
        self.validate_only_for()
    }

    /// What the server warns about when it loads the config: an
    /// `author_overlay` entry that covers reserved keys (it has no effect),
    /// `default_resources` that sets one axis only, more than one
    /// `default: true` profile (only the first is applied), a baseline or
    /// default profile that sets a ServiceAccount or mounts its token (every
    /// Step it applies to gets it, a fork pull request's included, except a
    /// Step that asks for cloud identities), the same two layers when they
    /// give a container a Secret, and Steps with a privileged
    /// grant beside other Pods (`placement/privileged_only.rs`).
    pub fn warnings(&self) -> Vec<String> {
        let mut out = self.author_overlay.warnings();
        out.extend(self.resource_warnings());
        let defaults: Vec<&str> = self
            .profiles
            .iter()
            .filter(|p| p.default)
            .map(|p| p.name.as_str())
            .collect();
        if defaults.len() > 1 {
            out.push(format!(
                "placement config: profiles {} are all marked `default: true`; a Step that \
                 names no profile, and a shared service's Pod, get only the first, `{}`",
                defaults
                    .iter()
                    .map(|n| format!("`{n}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                defaults[0]
            ));
        }
        out.extend(self.service_account_warnings());
        out.extend(self.secret_warnings());
        out.extend(self.privileged_only_warnings());
        out
    }

    /// An axis's request is its limit too when no limit is set, so the
    /// fields a step container can miss are `requests.memory` +
    /// `limits.memory` (cpu set alone) or `requests.cpu` (memory set alone).
    /// Both set, or neither, is no warning.
    fn resource_warnings(&self) -> Vec<String> {
        let d = &self.default_resources;
        let (set, unset, fields) = match (d.cpu_millis, d.memory_mib) {
            (Some(_), None) => (
                "cpu_millis",
                "memory_mib",
                "requests.memory and limits.memory",
            ),
            (None, Some(_)) => ("memory_mib", "cpu_millis", "requests.cpu"),
            _ => return Vec::new(),
        };
        vec![format!(
            "placement config: default_resources sets {set} but not {unset}, so a step \
             container whose step sets no {unset} has no {fields}; a cluster that requires \
             resource limits (e.g. a Kyverno require-resource-limits policy) will refuse \
             its step Pods"
        )]
    }

    /// The Pod fragments a Step gets without naming them, the baseline and
    /// the default profile, each with its name and the Steps it applies to,
    /// as a warning says them.
    fn layers_no_step_names(&self) -> Vec<(String, &'static str, &serde_json::Value)> {
        let baseline = self
            .baseline
            .as_ref()
            .map(|layer| ("the baseline".to_string(), "every step", layer));
        let default = self.default_profile().and_then(|p| {
            Some((
                format!("the default profile `{}`", p.name),
                "every step that names no placement profile",
                p.k8s.as_ref()?,
            ))
        });
        baseline.into_iter().chain(default).collect()
    }

    /// The warnings for a Secret that a layer gives every Step it applies to.
    /// A fork may not name a profile with one, but it gets these two layers
    /// without naming them.
    fn secret_warnings(&self) -> Vec<String> {
        self.layers_no_step_names()
            .into_iter()
            .filter_map(|(source, steps, layer)| {
                let given = fragment::secrets_given(layer);
                (!given.is_empty()).then(|| {
                    format!(
                        "placement config: {source} sets {}, from which a container can read a \
                         Secret; it applies to {steps}, fork pull requests' steps included",
                        given.join(", ")
                    )
                })
            })
            .collect()
    }

    /// What Run creation refuses in a Step's `placement_profiles`, one
    /// message per name, each naming the Step: a name the registry does not
    /// hold, a profile the operator did not open to the Run's Project
    /// (`placement/only_for.rs`), a `registry_auth_only` profile on a Step without
    /// `registry_auth`, a profile that sets a ServiceAccount on a Step
    /// with `identities:`, and in a Run that builds fork code a profile a fork
    /// may not have (`placement/fork_code.rs`). With none of these, one
    /// message when the Step's
    /// privileged grants and its profiles do not go together
    /// ([`Self::privileged_only_refusal`]). They come from the Pipeline file
    /// or, for a privileged grant, from an operator config that has no profile
    /// for it. The scheduler's retries of a launch change neither, so the
    /// author learns of them when the Run is created. The launch checks them
    /// again ([`apply_placement`]).
    ///
    /// [`apply_placement`]: crate::overlay::apply_placement
    pub fn profile_refusals(&self, step: &str, names: &[String], asks: StepAsks) -> Vec<String> {
        let mut refused: Vec<String> = names
            .iter()
            .filter_map(|name| match self.profile(name) {
                None => Some(self.unknown_profile(step, name)),
                Some(p) if !is_open_to(p, asks.project) => Some(only_for_refusal(step, name)),
                Some(p) if p.registry_auth_only && !asks.registry_auth => {
                    Some(registry_auth_only_refusal(step, name))
                }
                Some(_) if asks.identities && self.profile_names_service_account(name) => {
                    Some(beside_identities_refusal(step, name))
                }
                Some(p) if asks.fork_code && !self.allows_fork_code(p) => {
                    Some(fork_code_refusal(step, name))
                }
                Some(_) => None,
            })
            .collect();
        if refused.is_empty() {
            refused.extend(self.privileged_only_refusal(
                step,
                names,
                asks.privileged,
                asks.add_capabilities,
                asks.project,
            ));
        }
        refused
    }

    /// Whether the profile `name` carries a registry credential
    /// (`registry_auth_only`). `false` for a name the registry does not hold.
    pub fn carries_registry_credential(&self, name: &str) -> bool {
        self.profile(name).is_some_and(|p| p.registry_auth_only)
    }

    /// The refusal for a profile name the registry does not hold. It names
    /// the step and the name the author wrote, and no other profile: the
    /// repo author reads it, and naming a bogus profile must not list the
    /// operator's profiles (git-bug 387f0a3).
    fn unknown_profile(&self, step: &str, name: &str) -> String {
        format!(
            "step `{step}` names placement profile `{name}`, which is not in the operator's \
             placement config"
        )
    }

    /// The profile a Step that names none gets (ADR-0055 §B), and a shared
    /// service's Pod (git-bug a61acc9, [`apply_service_placement`]): the
    /// first profile marked `default: true`. `validate` keeps a
    /// `registry_auth_only` profile from being it.
    ///
    /// [`apply_service_placement`]: crate::overlay::apply_service_placement
    fn default_profile(&self) -> Option<&scarab_pipeline::PlacementProfile> {
        scarab_pipeline::default_profile(&self.profiles)
    }

    /// Why no launch of `step` can have its profiles: one it names is not
    /// open to its Run's Project, or its privileged grants do not go with
    /// them, the profile Scarab would add included
    /// ([`Self::privileged_only_refusal`]). [`Self::step_layers`] refuses the
    /// Step with it, and the forge layer asks here before it asks for a
    /// credential. `None` too for a name the registry does not hold: that
    /// launch is tried again, and `step_layers` says so.
    pub fn launch_refusal(&self, step: &str, spec: &StepSpec) -> Option<String> {
        let names = &spec.placement_profiles;
        let named = names
            .iter()
            .map(|name| self.profile(name))
            .collect::<Option<Vec<_>>>()?;
        let project = RunProject::of(spec);
        match named.into_iter().find(|p| !is_open_to(p, project)) {
            Some(closed) => Some(only_for_refusal(step, &closed.name)),
            None => self.privileged_only_refusal(
                step,
                names,
                spec.privileged,
                &spec.add_capabilities,
                project,
            ),
        }
    }

    /// The operator's Pod fragments the Pod of `step` gets, in the order they
    /// are merged, each with its name for an error: the baseline, then the
    /// profiles of [`Self::profiles_for`]. The caller merges them and decides
    /// nothing: what this Step may not have is left out here, or refused.
    ///
    /// - Left out: the ServiceAccount of the baseline and of a profile the
    ///   Step did not name, for a Step that asks for cloud identities
    ///   (git-bug 5eeceea), and a `registry_auth_only` profile on a Step that
    ///   gets no registry credential ([`registry_auth_only_applies`]).
    /// - Refused: a profile the registry does not hold, one not open to the
    ///   Run's Project, privileged grants
    ///   that do not go with the profiles
    ///   ([`Self::privileged_only_refusal`]), a `registry_auth_only` profile
    ///   on a Step without `registry_auth`, and a named one that sets a
    ///   ServiceAccount beside `identities:`. Run creation refuses the same
    ///   first ([`Self::profile_refusals`]); a launch sees it when the config
    ///   changed since, or in a Run from before the check.
    pub(crate) fn step_layers(
        &self,
        step: &str,
        spec: &StepSpec,
    ) -> Result<Vec<(String, serde_json::Value)>, LayerRefusal> {
        let names = &spec.placement_profiles;
        if let Some(name) = names.iter().find(|name| self.profile(name).is_none()) {
            return Err(LayerRefusal::Config(self.unknown_profile(step, name)));
        }
        if let Some(refusal) = self.launch_refusal(step, spec) {
            return Err(LayerRefusal::Step(refusal));
        }
        let mut layers = Vec::new();
        if let Some(baseline) = &self.baseline {
            layers.push((
                "the placement baseline".to_string(),
                shared_layer_for(spec, baseline),
            ));
        }
        for (profile, by) in self.profiles_for(spec) {
            let name = &profile.name;
            let chosen = by == GivenBy::Step;
            if profile.registry_auth_only
                && !registry_auth_only_applies(step, name, spec).map_err(LayerRefusal::Step)?
            {
                continue;
            }
            // The Step named the profile: refused, not left out in part.
            if chosen && !spec.identities.is_empty() && self.profile_names_service_account(name) {
                return Err(LayerRefusal::Step(beside_identities_refusal(step, name)));
            }
            if let Some(k8s) = &profile.k8s {
                let layer = if chosen {
                    k8s.clone()
                } else {
                    shared_layer_for(spec, k8s)
                };
                layers.push((format!("placement_profile `{name}`"), layer));
            }
        }
        layers.retain(|(_, layer)| !layer.is_null());
        Ok(layers)
    }

    /// The operator's Pod fragments a shared service's Pod gets, as
    /// [`step_layers`](Self::step_layers) gives a step Pod's: the baseline
    /// and the default profile, both without their ServiceAccount. A service
    /// runs an image the Pipeline names and has no use for a cloud role.
    pub(crate) fn service_layers(&self) -> Vec<(String, serde_json::Value)> {
        let baseline = self
            .baseline
            .as_ref()
            .map(|layer| ("the placement baseline".to_string(), layer));
        let default = self
            .default_profile()
            .and_then(|p| Some((format!("placement_profile `{}`", p.name), p.k8s.as_ref()?)));
        baseline
            .into_iter()
            .chain(default)
            .filter(|(_, layer)| !layer.is_null())
            .map(|(source, layer)| (source, without_service_account(layer.clone())))
            .collect()
    }

    /// What this config takes away from a Step with `spec`: what the Step
    /// declares and an operator layer replaces, and what a layer gives every
    /// Step and this one does not get. The launch logs it and the Run page
    /// says it.
    pub fn taken_from(&self, spec: &StepSpec) -> TakenFromStep {
        TakenFromStep {
            resources_replaced_by: self.layers_replacing_resources(spec),
            service_account: self.service_account_left_out(spec),
        }
    }

    /// The baseline and each profile the Step gets whose Pod fragment sets the step container's
    /// `resources`. They are merged after the Step's own values, and nothing
    /// limits what an operator layer sets, so the layer's values win.
    fn layers_replacing_resources(&self, spec: &StepSpec) -> Vec<String> {
        if !spec.resources.is_declared() {
            return Vec::new();
        }
        self.operator_layers(spec)
            .into_iter()
            .filter(|(_, layer)| sets_step_resources(layer))
            .map(|(name, _)| name)
            .collect()
    }

    /// The operator's Pod fragments for a Step with `spec`, in the order they
    /// are merged: the baseline, then the profiles of
    /// [`Self::profiles_for`]. Each is named as the Run page says it.
    fn operator_layers(&self, spec: &StepSpec) -> Vec<(String, &serde_json::Value)> {
        let mut out = Vec::new();
        if let Some(baseline) = &self.baseline {
            out.push(("the placement baseline".to_string(), baseline));
        }
        for (profile, by) in self.profiles_for(spec) {
            let Some(k8s) = &profile.k8s else { continue };
            let name = match by {
                GivenBy::Default => "the operator's default placement profile".to_string(),
                GivenBy::Step | GivenBy::Scarab => format!("placement profile `{}`", profile.name),
            };
            out.push((name, k8s));
        }
        out
    }

    fn profile(&self, name: &str) -> Option<&scarab_pipeline::PlacementProfile> {
        // The shared named-registry lookup (ADR-0065 consequence): two
        // operator profile types exist now, so the machinery lives in
        // scarab-pipeline instead of being copy-pasted per kind. Same
        // behavior as the local `find` it replaces.
        scarab_pipeline::profile_named(&self.profiles, name)
    }
}

/// What the operator's placement takes away from a Step
/// ([`PlacementConfig::taken_from`]). Each layer is named as the Run page
/// says it, quoting only what the Pipeline names or the Run page shows: "the
/// placement baseline", "the operator's default placement profile",
/// "placement profile `gpu`".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakenFromStep {
    /// The layers that replace the `resources:` the Step declares (git-bug
    /// 869e9e3, P3). Empty when it declares none, or no layer sets them.
    pub resources_replaced_by: Vec<String>,
    /// The ServiceAccount the Step does not get because it asks for cloud
    /// identities (git-bug 5eeceea).
    pub service_account: Option<SharedServiceAccount>,
}

/// Why [`PlacementConfig::step_layers`] gives a Step no layers.
#[derive(Debug)]
pub(crate) enum LayerRefusal {
    /// The Step as the Pipeline file wrote it, or a privileged grant or a
    /// Project the operator's config has no profile for. The Step fails once.
    /// In the last two cases a person's Retry works after the operator adds or
    /// opens one.
    Step(String),
    /// The operator's config. The operator removed the profile after the Run
    /// was created, or two replicas hold different config during a roll,
    /// which a retry covers.
    Config(String),
}

/// What a Step asks for that decides which profiles it may name
/// ([`PlacementConfig::profile_refusals`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct StepAsks<'a> {
    /// `registry_auth`.
    pub registry_auth: bool,
    /// At least one cloud identity (`identities:`).
    pub identities: bool,
    /// `privileged`, as admitted: a grant the Step only asked for is refused
    /// before this.
    pub privileged: bool,
    /// The capabilities admitted.
    pub add_capabilities: &'a [String],
    /// Its Run builds fork code.
    pub fork_code: bool,
    /// The Project of its Run. `None`, the default, may name no profile that
    /// has `only_for`.
    pub project: Option<RunProject<'a>>,
}

/// Whether Pod fragment `layer` sets the step container's `resources`.
fn sets_step_resources(layer: &serde_json::Value) -> bool {
    layer
        .get("spec")
        .and_then(|s| s.get("containers"))
        .and_then(|c| c.as_array())
        .into_iter()
        .flatten()
        .any(|c| {
            c.get("name").and_then(|n| n.as_str()) == Some(crate::names::STEP_CONTAINER)
                && c.get("resources").is_some_and(|r| !r.is_null())
        })
}

/// Whether a `registry_auth_only` profile (one that carries a registry
/// credential, such as a ServiceAccount with a push role) applies to `spec`.
/// An author names profiles, so the operator's marker is what keeps such a
/// profile off a Step that runs repository code:
///
/// - a Step without `registry_auth` (a run Step, the build library's
///   sandboxed build Step) may not name it: `Err`, which fails the Step
///   (Run creation refuses the Run first, [`PlacementConfig::profile_refusals`]);
/// - a library Step whose `registry_auth` Run creation decided `false` from
///   an input asked for no credential: `Ok(false)`, the profile left out
///   (Run creation drops it from the stored list when the server holds the
///   placement config, so this is the launch whose config Run creation did
///   not see);
/// - a `registry_auth` Step the launch did not find eligible for a
///   credential (a fork pull request, a Run locked out of its Environment, a
///   Step from the Pipeline file or an untrusted library) runs without it:
///   `Ok(false)`, so a fork's push Step still succeeds and pushes nothing;
/// - a `registry_auth` Step the launch found eligible for a credential gets
///   it, whether or not a credential resolved: `Ok(true)`.
fn registry_auth_only_applies(step: &str, name: &str, spec: &StepSpec) -> Result<bool, String> {
    match &spec.registry_auth {
        None if spec.registry_auth_decided_off => Ok(false),
        None => Err(registry_auth_only_refusal(step, name)),
        // The launch warns of it, naming the Run (`port.rs`).
        Some(auth) if !auth.credential_eligible => Ok(false),
        // A sidecar service would run under the profile's ServiceAccount as
        // `service-N`, which an IRSA skip list does not name (git-bug
        // d2a8efc). The compiler refuses `services:` beside `registry_auth`;
        // this covers a spec that reached the executor another way.
        Some(_) if !spec.services.is_empty() => Err(format!(
            "placement profile `{name}` carries a registry credential; step `{step}` has \
             sidecar `services`, which would run with it"
        )),
        Some(_) => Ok(true),
    }
}

/// The refusal for a `registry_auth_only` profile named on a Step without
/// `registry_auth`, at Run creation and at launch.
fn registry_auth_only_refusal(step: &str, name: &str) -> String {
    format!(
        "placement profile `{name}` carries a registry credential and applies only to a step \
         with `registry_auth`; step `{step}` has none. Name it only for the step that pushes \
         (for an invoke, `placement_profiles: {{ push: [{name}] }}`)"
    )
}

#[cfg(test)]
mod tests {
    use super::{
        fork_code_refusal, only_for_refusal, registry_auth_only_refusal, PlacementConfig,
        RunProject, StepAsks,
    };
    use crate::names::{
        RESULTS_EGRESS_CONTAINER, STEP_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
        WORKSPACE_INIT_CONTAINER,
    };
    use crate::overlay::apply_placement;
    use crate::pod::secrets::REGISTRY_AUTH_MOUNT_PATH;
    use crate::test_support::{
        busybox, full_pod_for, full_spec, init_names, pod_for, profile, sandbox_config,
        step_container, with_push_profile,
    };
    use k8s_openapi::api::core::v1::{Pod, VolumeMount};
    use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
    use scarab_engine::StepSpec;
    use std::collections::BTreeMap;

    fn service_account(pod: Pod) -> Option<String> {
        pod.spec.unwrap().service_account_name
    }

    // Attack: an author names the operator's push-credential profile on a Step that runs repository code: a plain run Step, or (through an invoke's list form, or a map aimed at `image`) the build library's sandboxed build Step, where a Dockerfile RUN shares buildkitd's PID namespace. Safe outcome: the launch fails naming the profile and the Step; the profile is never merged.
    #[test]
    fn a_registry_auth_only_profile_fails_a_step_without_registry_auth() {
        let placement = with_push_profile();
        let mut run = busybox();
        run.placement_profiles = vec!["ecr-push".into()];
        let mut sandboxed = run.clone();
        sandboxed.sandbox = Some(sandbox_config());
        for (id, spec) in [("steal", &run), ("image/image", &sandboxed)] {
            let err = apply_placement(pod_for(spec), id, spec, &placement)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("`ecr-push`")
                    && err.contains(&format!("step `{id}`"))
                    && err.contains("registry_auth"),
                "{err}"
            );
        }
    }

    /// A `registry_auth` Step gets the marked profile only when the launch
    /// found it eligible for a credential. A fork pull request's push Step (and a
    /// locked-out Run's, and one from an untrusted library) runs without the
    /// profile and does not fail, so its build stays green and pushes nothing;
    /// a trusted push Step gets it. A push Step from the Pipeline file never
    /// gets here: the Run is refused before launch.
    #[test]
    fn a_registry_auth_only_profile_applies_only_to_an_eligible_push_step() {
        let placement = with_push_profile();
        let mut push = busybox();
        push.placement_profiles = vec!["ecr-push".into()];
        push.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            locked_out: true,
            ..Default::default()
        });
        let pod = apply_placement(pod_for(&push), "image/push", &push, &placement)
            .expect("a fork's push Step launches");
        assert_eq!(service_account(pod), None, "the profile is left out");

        let auth = push.registry_auth.as_mut().unwrap();
        auth.locked_out = false;
        auth.library = Some("ab".repeat(32));
        auth.credential_eligible = true;
        let pod = apply_placement(pod_for(&push), "image/push", &push, &placement).unwrap();
        assert_eq!(service_account(pod).as_deref(), Some("ecr-pusher"));
    }

    // Attack: a `registry_auth` Step that reached the executor with sidecar services (the compiler refuses the pair) names the push-credential profile, so `service-N` would run under its ServiceAccount, and an IRSA skip list names no `service-N` (git-bug d2a8efc). Safe outcome: the launch fails naming the profile and the Step; the profile is never merged.
    #[test]
    fn a_registry_auth_only_profile_fails_a_push_step_with_services() {
        let placement = with_push_profile();
        let mut push = busybox();
        push.placement_profiles = vec!["ecr-push".into()];
        push.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            library: Some("ab".repeat(32)),
            credential_eligible: true,
            ..Default::default()
        });
        push.services = vec![scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        }];
        let err = apply_placement(pod_for(&push), "image/push", &push, &placement)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`ecr-push`")
                && err.contains("step `image/push`")
                && err.contains("services"),
            "{err}"
        );
    }

    // Attack: a fork pull request's Pipeline (read at the PR head) adds its own Step that names the push-credential profile, with and without `registry_auth: true`, as Run creation stores it. Safe outcome: without `registry_auth` the launch fails; with it, the launch decorator resolves no credential for a Pipeline-file Step, so the profile is left out and the Step never runs with the ServiceAccount.
    #[test]
    fn a_fork_authors_step_never_gets_a_registry_auth_only_profile() {
        let placement = with_push_profile();
        let ir = scarab_pipeline::compile_yaml(
            "steps:\n  - { id: steal, image: alpine, command: [cat, /var/run/secrets/eks.amazonaws.com/serviceaccount/token], placement_profiles: [ecr-push] }\n  - { id: steal2, image: alpine, command: [cat], registry_auth: true, placement_profiles: [ecr-push] }\n",
        )
        .unwrap();
        let stored = |id: &str| {
            let s = ir.steps.iter().find(|s| s.id == id).unwrap();
            let mut spec = busybox();
            spec.placement_profiles = s.placement_profiles.compiled().unwrap().to_vec();
            // As Run creation stores it for a fork, and the launch decorator
            // passes it on: locked out, no library, not eligible.
            spec.registry_auth =
                s.registry_auth
                    .asks()
                    .then(|| scarab_engine::RegistryAuthConfig {
                        owner: "acme".into(),
                        name: "web".into(),
                        locked_out: true,
                        ..Default::default()
                    });
            spec
        };
        let steal = stored("steal");
        assert!(apply_placement(pod_for(&steal), "steal", &steal, &placement).is_err());
        let steal2 = stored("steal2");
        let pod = apply_placement(pod_for(&steal2), "steal2", &steal2, &placement).unwrap();
        assert_eq!(service_account(pod), None);
    }

    /// `push: false` decided at Run creation by a server without the
    /// placement config (or with one that held no such profile then): the
    /// stored list still names `ecr-push`. The Step asked for no credential,
    /// so the profile is left out and the Step runs, where a Step that never
    /// asked fails its launch.
    #[test]
    fn a_step_whose_registry_auth_was_decided_off_runs_without_a_registry_auth_only_profile() {
        let placement = with_push_profile();
        let mut spec = busybox();
        spec.placement_profiles = vec!["ecr-push".into()];
        spec.registry_auth_decided_off = true;
        let pod = apply_placement(pod_for(&spec), "image/push", &spec, &placement).unwrap();
        assert_eq!(service_account(pod), None);
    }

    /// default_resources with one axis leaves a step container without a
    /// field a require-resource-limits policy checks (git-bug 9cfeac4).
    #[test]
    fn default_resources_with_one_axis_warns_and_names_the_missing_fields() {
        let with = |cpu_millis, memory_mib| PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis,
                memory_mib,
                ..Default::default()
            },
            ..Default::default()
        };
        let cpu_only = with(Some(500), None).warnings();
        assert_eq!(cpu_only.len(), 1);
        assert!(
            cpu_only[0].contains("not memory_mib")
                && cpu_only[0].contains("requests.memory and limits.memory")
                && cpu_only[0].contains("Kyverno"),
            "{}",
            cpu_only[0]
        );
        let memory_only = with(None, Some(1024)).warnings();
        assert_eq!(memory_only.len(), 1);
        assert!(
            memory_only[0].contains("not cpu_millis") && memory_only[0].contains("requests.cpu"),
            "{}",
            memory_only[0]
        );
        assert!(with(Some(500), Some(1024)).warnings().is_empty());
        assert!(with(None, None).warnings().is_empty());
    }

    /// Two `default: true` profiles: the first is applied, and the server
    /// says so when it loads the config.
    #[test]
    fn two_default_profiles_are_warned_about() {
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({
            "profiles": [
                { "name": "a", "default": true },
                { "name": "b", "default": true }
            ]
        }))
        .unwrap();
        assert_eq!(parsed.default_profile().map(|p| p.name.as_str()), Some("a"));
        let warnings = parsed.warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("only the first, `a`"),
            "{}",
            warnings[0]
        );
    }

    /// A Secret in the baseline or the default profile reaches a fork's Step
    /// that asks for nothing. Pull Secrets do not: no container reads them.
    #[test]
    fn a_secret_every_step_gets_is_warned_about() {
        let warnings = |config: serde_json::Value| {
            serde_json::from_value::<PlacementConfig>(config)
                .unwrap()
                .warnings()
        };
        let baseline =
            |spec: &serde_json::Value| serde_json::json!({ "baseline": { "spec": spec } });
        let profile = |default: bool, spec: &serde_json::Value| {
            serde_json::json!({ "profiles": [
                { "name": "base", "default": default, "k8s": { "spec": spec } }
            ] })
        };
        for (spec, what) in [
            (
                serde_json::json!({ "volumes": [{ "name": "v", "secret": { "secretName": "s" } }] }),
                "a `secret` volume",
            ),
            (
                serde_json::json!({ "volumes": [{ "name": "v", "projected": { "sources": [
                    { "secret": { "name": "s" } }
                ] } }] }),
                "a `secret` volume",
            ),
            (
                serde_json::json!({ "volumes": [{ "name": "v", "csi": { "driver": "d" } }] }),
                "a `csi` volume",
            ),
            (
                serde_json::json!({ "containers": [{ "name": "step", "env": [
                    { "name": "T", "valueFrom": { "secretKeyRef": { "name": "s", "key": "k" } } }
                ] }] }),
                "`secretKeyRef`",
            ),
            (
                serde_json::json!({ "containers": [{ "name": "step", "envFrom": [
                    { "secretRef": { "name": "s" } }
                ] }] }),
                "`secretRef`",
            ),
        ] {
            for (config, source) in [
                (baseline(&spec), "the baseline"),
                (profile(true, &spec), "the default profile `base`"),
            ] {
                let got = warnings(config);
                assert_eq!(got.len(), 1, "{spec}: {got:?}");
                assert!(
                    got[0].contains(&format!("{source} sets {what}"))
                        && got[0].contains("fork pull requests' steps included"),
                    "{got:?}"
                );
            }
            assert_eq!(warnings(profile(false, &spec)), Vec::<String>::new());
        }
        let ordinary = serde_json::json!({
            "imagePullSecrets": [{ "name": "registry" }],
            "volumes": [{ "name": "ca", "configMap": { "name": "ca" } }],
        });
        assert_eq!(warnings(baseline(&ordinary)), Vec::<String>::new());
    }

    /// A default profile that sets a ServiceAccount, or mounts its token,
    /// is warned about: every Step that names no profile gets it, a fork
    /// pull request's included. A profile that is not the default, and a
    /// default one that keeps the token unmounted, are not.
    /// Kills: an operator who gives the default profile a ServiceAccount
    /// with a cloud role and learns only from the docs that fork pull
    /// requests' steps run with it.
    #[test]
    fn a_default_profile_with_a_service_account_is_warned_about() {
        let with = |default: bool, spec: serde_json::Value| PlacementConfig {
            profiles: vec![scarab_pipeline::PlacementProfile {
                name: "base".into(),
                default,
                k8s: Some(serde_json::json!({ "spec": spec })),
                registry_auth_only: false,
                privileged_only: false,
                allow_fork_code: None,
                only_for: None,
            }],
            ..Default::default()
        };
        for (spec, names) in [
            (
                serde_json::json!({"serviceAccountName": "ci-runner"}),
                "`serviceAccountName`",
            ),
            (
                serde_json::json!({"serviceAccount": "ci-runner"}),
                "`serviceAccount`",
            ),
            (
                serde_json::json!({"automountServiceAccountToken": true}),
                "`automountServiceAccountToken: true`",
            ),
        ] {
            let warnings = with(true, spec.clone()).warnings();
            assert_eq!(warnings.len(), 1, "{spec}: {warnings:?}");
            assert!(
                warnings[0].contains("default profile `base`")
                    && warnings[0].contains(names)
                    && warnings[0].contains("fork pull requests' steps included"),
                "{}",
                warnings[0]
            );
            assert!(with(false, spec).warnings().is_empty());
        }
        let quiet = with(
            true,
            serde_json::json!({
                "automountServiceAccountToken": false,
                "nodeSelector": {"pool": "ci"}
            }),
        );
        assert!(quiet.warnings().is_empty(), "{:?}", quiet.warnings());
    }

    /// A profile that carries a registry credential cannot be the default:
    /// the server refuses the config when it loads it.
    #[test]
    fn a_default_registry_auth_only_profile_is_refused() {
        let mut placement = with_push_profile();
        assert_eq!(placement.validate(), Ok(()));
        placement.profiles[0].default = true;
        assert!(placement
            .validate()
            .unwrap_err()
            .contains("`ecr-push` sets both `default` and `registry_auth_only`"));
        // In the operator's file the marker is a plain key, `false` when absent.
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({
            "profiles": [
                { "name": "ecr-push", "registry_auth_only": true,
                  "k8s": { "spec": { "serviceAccountName": "x" } } },
                { "name": "big" }
            ]
        }))
        .unwrap();
        assert!(parsed.profiles[0].registry_auth_only);
        assert!(!parsed.profiles[1].registry_auth_only);
    }

    /// The "Pushing images to Amazon ECR" docs page, read whole: the tests
    /// below prove the page's own `ecr-push` profile (git-bug ace8135).
    const ECR_PAGE: &str =
        include_str!("../../../../ui/scarab-docs-ui/src/content/docs/usage/pushing-to-ecr.mdx");

    /// The page's chart values (the one `yaml` block whose top-level
    /// `scarab:` key holds the `ecr-push` profile), with `scarab.placement` parsed as the server parses
    /// `SCARAB_PLACEMENT_CONFIG_FILE`: the chart renders that key into the
    /// file verbatim.
    fn ecr_page_placement() -> PlacementConfig {
        let mut values = Vec::new();
        let mut block: Option<String> = None;
        for line in ECR_PAGE.lines() {
            match (&mut block, line.trim_start()) {
                (None, "```yaml") => block = Some(String::new()),
                (Some(_), "```") => values.push(block.take().unwrap()),
                (Some(b), _) => {
                    b.push_str(line);
                    b.push('\n');
                }
                (None, _) => {}
            }
        }
        let chart: Vec<serde_json::Value> = values
            .iter()
            .map(|b| scarab_yaml::from_str::<serde_json::Value>(b).unwrap())
            .filter(|v| {
                v["scarab"]["placement"]["profiles"]
                    .as_array()
                    .is_some_and(|ps| ps.iter().any(|p| p["name"] == "ecr-push"))
            })
            .collect();
        assert_eq!(
            chart.len(),
            1,
            "one chart-values block holds the ecr-push profile"
        );
        let placement: PlacementConfig =
            serde_json::from_value(chart[0]["scarab"]["placement"].clone())
                .expect("the page's placement values parse as the server's config");
        assert_eq!(placement.validate(), Ok(()));
        placement
    }

    /// The build library's push Step as the page sets it up: it needs the
    /// build Step's workspace, runs as uid 1000, asks for `registry_auth`, names
    /// `ecr-push`, and its launch found it eligible with no credential
    /// resolved (no `REGISTRY_AUTH` secret, no forge trust).
    fn ecr_push_step() -> StepSpec {
        let mut spec = full_spec();
        spec.run_as_user = Some(1000);
        spec.placement_profiles = vec!["ecr-push".into()];
        spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
            owner: "acme".into(),
            name: "web".into(),
            library: Some("ab".repeat(32)),
            credential_eligible: true,
            ..Default::default()
        });
        spec
    }

    /// git-bug ace8135: the page's `ecr-push` profile is marked
    /// `registry_auth_only`, passes the placement guards on an eligible push
    /// Step's Pod, and gives it the ServiceAccount, the login init container
    /// after Scarab's own (as uid 1000, the push Step's uid), the memory volume,
    /// the read-only mount and `DOCKER_CONFIG` on the step container, and an
    /// IRSA skip annotation naming every container Scarab built, while
    /// Scarab's containers, volumes and the step container's own wiring are
    /// as built.
    #[test]
    fn the_ecr_push_profile_from_the_docs_applies_to_an_eligible_push_step() {
        let placement = ecr_page_placement();
        let profile = placement.profile("ecr-push").expect("the page's profile");
        assert!(profile.registry_auth_only && !profile.default);

        let spec = ecr_push_step();
        let built = full_pod_for(&spec);
        let before = built.spec.clone().unwrap();
        let after_pod = apply_placement(built.clone(), "image/push", &spec, &placement)
            .expect("the docs page's profile passes the placement guards");
        let after = after_pod.spec.clone().unwrap();

        assert_eq!(
            after.service_account_name.as_deref(),
            Some("scarab-ecr-push")
        );
        assert_eq!(after.automount_service_account_token, Some(false));

        // `ecr-login` runs after every init container Scarab added, and
        // each of those is unchanged.
        let mut want_inits = init_names(&before);
        for ours in [
            RESULTS_EGRESS_CONTAINER,
            WORKSPACE_INIT_CONTAINER,
            WORKSPACE_EGRESS_CONTAINER,
        ] {
            assert!(want_inits.contains(&ours.to_string()), "{want_inits:?}");
        }
        want_inits.push("ecr-login".into());
        assert_eq!(init_names(&after), want_inits);
        let inits_after = after.init_containers.as_ref().unwrap();
        for c in before.init_containers.as_ref().unwrap() {
            assert_eq!(
                inits_after.iter().find(|a| a.name == c.name),
                Some(c),
                "Scarab's init container `{}` changed",
                c.name
            );
        }
        let login = inits_after.last().unwrap();
        assert_eq!(login.name, "ecr-login");
        let mounts = login.volume_mounts.as_ref().unwrap();
        assert_eq!(mounts.len(), 1, "the login mounts only its own volume");
        assert_eq!(mounts[0].mount_path, "/ecr-login");
        let login_sc = login.security_context.as_ref().unwrap();
        let (b, a) = (step_container(&before), step_container(&after));
        assert_eq!(
            login_sc.run_as_user,
            b.security_context.as_ref().unwrap().run_as_user,
            "the login writes its 0600 file as the push Step's uid"
        );
        assert_eq!(login_sc.run_as_user, Some(1000));
        assert_eq!(login_sc.run_as_non_root, Some(true));
        assert_eq!(
            login_sc.capabilities.as_ref().unwrap().drop,
            Some(vec!["ALL".to_string()])
        );

        // Scarab's volumes are as built; the memory-backed volume is added.
        let vols_after = after.volumes.as_ref().unwrap();
        for v in before.volumes.as_ref().unwrap() {
            assert!(
                vols_after.contains(v),
                "Scarab's volume `{}` changed",
                v.name
            );
        }
        let ecr = vols_after.iter().find(|v| v.name == "ecr-login").unwrap();
        assert_eq!(
            ecr.empty_dir.as_ref().unwrap().medium.as_deref(),
            Some("Memory")
        );

        // The step container keeps its image, command, security context and
        // every built env and mount; the profile adds the mount and
        // DOCKER_CONFIG, and Scarab mounted no registry credential.
        assert_eq!(a.image, b.image);
        assert_eq!(a.command, b.command);
        assert_eq!(a.security_context, b.security_context);
        let env_after = a.env.as_ref().unwrap();
        for e in b.env.as_ref().unwrap() {
            assert!(env_after.contains(e), "built env `{}` changed", e.name);
        }
        assert!(b
            .env
            .as_ref()
            .unwrap()
            .iter()
            .all(|e| e.name != "DOCKER_CONFIG"));
        assert_eq!(
            env_after
                .iter()
                .find(|e| e.name == "DOCKER_CONFIG")
                .and_then(|e| e.value.as_deref()),
            Some("/ecr-login")
        );
        let mut want_mounts = b.volume_mounts.clone().unwrap();
        assert!(want_mounts
            .iter()
            .all(|m| m.mount_path != REGISTRY_AUTH_MOUNT_PATH));
        want_mounts.push(VolumeMount {
            name: "ecr-login".into(),
            mount_path: "/ecr-login".into(),
            read_only: Some(true),
            ..Default::default()
        });
        assert_eq!(a.volume_mounts.as_ref(), Some(&want_mounts));
        assert_eq!(after.containers.len(), 1);

        // The IRSA skip annotation names every container Scarab built, so
        // only `ecr-login` gets the role; Scarab's own annotations are kept.
        let ann_before = built.metadata.annotations.clone().unwrap_or_default();
        let ann_after = after_pod.metadata.annotations.clone().unwrap();
        for (k, v) in &ann_before {
            assert_eq!(ann_after.get(k), Some(v), "annotation `{k}` changed");
        }
        let skipped: Vec<&str> = ann_after
            .get("eks.amazonaws.com/skip-containers")
            .expect("the skip annotation")
            .split(',')
            .collect();
        let mut built_names = init_names(&before);
        built_names.extend(before.containers.iter().map(|c| c.name.clone()));
        for name in &built_names {
            assert!(skipped.contains(&name.as_str()), "`{name}` gets the role");
        }
        assert!(!skipped.contains(&"ecr-login"));
        // The page's table lists the same containers.
        for name in &built_names {
            assert!(ECR_PAGE.contains(&format!("| `{name}` |")), "{name}");
        }
    }

    /// The page's warning: where the launch resolved a registry credential
    /// for the push Step (a `REGISTRY_AUTH` secret, or the forge-derived
    /// one), Scarab sets `DOCKER_CONFIG` itself, and the `ecr-push` profile
    /// is refused at launch, naming the variable and the profile.
    #[test]
    fn the_ecr_push_profile_from_the_docs_is_refused_where_scarab_mounts_a_registry_credential() {
        let placement = ecr_page_placement();
        for derived in [false, true] {
            let mut spec = ecr_push_step();
            let auth = spec.registry_auth.as_mut().unwrap();
            if derived {
                auth.derived_auth = Some(scarab_engine::RegistryCredential {
                    registry: "ghcr.io".into(),
                    username: "x-access-token".into(),
                    token: "t".into(),
                });
            } else {
                auth.registry_auth_json = Some(r#"{"auths":{}}"#.into());
            }
            let err = apply_placement(full_pod_for(&spec), "image/push", &spec, &placement)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("placement_profile `ecr-push`") && err.contains("`DOCKER_CONFIG`"),
                "{derived}: {err}"
            );
        }
    }

    // Attack: an author names the page's `ecr-push` profile on the build library's sandboxed build Step (a Dockerfile RUN shares buildkitd's PID namespace), or on a fork's push Step. Safe outcome: the build Step's launch fails naming the profile; on the fork's push Step the profile is left out, so the Pod never runs as the push ServiceAccount.
    #[test]
    fn the_ecr_push_profile_from_the_docs_never_reaches_the_build_step_or_a_fork() {
        let placement = ecr_page_placement();
        let mut build = full_spec();
        build.sandbox = Some(sandbox_config());
        build.placement_profiles = vec!["ecr-push".into()];
        let err = apply_placement(full_pod_for(&build), "image/image", &build, &placement)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("`ecr-push`") && err.contains("step `image/image`"),
            "{err}"
        );

        let mut fork = ecr_push_step();
        let auth = fork.registry_auth.as_mut().unwrap();
        auth.locked_out = true;
        auth.credential_eligible = false;
        let pod = apply_placement(full_pod_for(&fork), "image/push", &fork, &placement).unwrap();
        let ps = pod.spec.unwrap();
        assert_eq!(ps.service_account_name, None);
        assert!(!init_names(&ps).contains(&"ecr-login".to_string()));
    }

    /// The marker holds when the marked profile is named after an unmarked
    /// one on a run Step, when it is named twice, and on a push Step whose
    /// library trust was revoked after Run creation (the stored library hash
    /// is still there; the launch found the Step not eligible).
    #[test]
    fn the_marker_holds_for_a_second_profile_and_a_revoked_trust() {
        let mut placement = ecr_page_placement();
        placement.profiles.push(profile(
            "plain",
            serde_json::json!({"spec": {"nodeSelector": {"pool": "x"}}}),
        ));
        for names in [vec!["plain", "ecr-push"], vec!["ecr-push", "ecr-push"]] {
            let mut run = full_spec();
            run.placement_profiles = names.iter().map(|n| n.to_string()).collect();
            assert!(apply_placement(full_pod_for(&run), "steal", &run, &placement).is_err());
        }
        let mut revoked = ecr_push_step();
        revoked.placement_profiles = vec!["plain".into(), "ecr-push".into()];
        revoked.registry_auth.as_mut().unwrap().credential_eligible = false;
        let pod =
            apply_placement(full_pod_for(&revoked), "image/push", &revoked, &placement).unwrap();
        let ps = pod.spec.unwrap();
        assert_eq!(ps.service_account_name, None);
        assert!(!init_names(&ps).contains(&"ecr-login".to_string()));
    }

    #[test]
    fn placement_baseline_is_stamped_on_every_pod() {
        let spec = busybox(); // no placement fields at all
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({
                "spec": { "tolerations": [
                    {"key":"workload-type","operator":"Equal","value":"application-sub-critical","effect":"NoSchedule"}
                ]}
            })),
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let tol = &ps.tolerations.unwrap()[0];
        assert_eq!(tol.key.as_deref(), Some("workload-type"));
        assert_eq!(tol.value.as_deref(), Some("application-sub-critical"));
    }

    #[test]
    fn placement_profiles_merge_in_listed_order() {
        let mut spec = busybox();
        spec.placement_profiles = vec!["arm64".into(), "critical".into()];
        let placement = PlacementConfig {
            profiles: vec![
                profile(
                    "arm64",
                    serde_json::json!({"spec":{"nodeSelector":{"kubernetes.io/arch":"arm64"}}}),
                ),
                profile(
                    "critical",
                    serde_json::json!({"spec":{"tolerations":[
                    {"key":"workload-type","operator":"Equal","value":"application-critical","effect":"NoSchedule"}]}}),
                ),
            ],
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        assert_eq!(
            ps.node_selector
                .unwrap()
                .get("kubernetes.io/arch")
                .map(String::as_str),
            Some("arm64")
        );
        assert_eq!(
            ps.tolerations.unwrap()[0].value.as_deref(),
            Some("application-critical")
        );
    }

    /// A step that sets requests only gets each as its limit too.
    #[test]
    fn a_step_without_limits_gets_its_requests_as_its_limits() {
        let mut spec = busybox();
        spec.resources = scarab_pipeline::Resources {
            cpu_millis: Some(8000),
            memory_mib: Some(16384),
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap()
            .spec
            .unwrap();
        let c = ps
            .containers
            .into_iter()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap();
        let r = c.resources.unwrap();
        assert_eq!(r.requests.as_ref().unwrap()["cpu"].0, "8000m");
        assert_eq!(r.limits.as_ref().unwrap()["cpu"].0, "8000m");
        assert_eq!(r.requests.as_ref().unwrap()["memory"].0, "16384Mi");
        assert_eq!(r.limits.as_ref().unwrap()["memory"].0, "16384Mi");
    }

    /// The step container's (requests, limits) as "cpu"/"memory" strings,
    /// for `spec` under `placement`.
    fn step_quantities(
        spec: &StepSpec,
        placement: &PlacementConfig,
    ) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
        let c = apply_placement(pod_for(spec), "s", spec, placement)
            .unwrap()
            .spec
            .unwrap()
            .containers
            .into_iter()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap();
        let r = c.resources.unwrap();
        let strings = |m: Option<BTreeMap<String, Quantity>>| {
            m.unwrap_or_default()
                .into_iter()
                .map(|(k, v)| (k, v.0))
                .collect::<BTreeMap<_, _>>()
        };
        (strings(r.requests), strings(r.limits))
    }

    fn quantities(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// GH 286: a step's limit above its request lands as the limit.
    #[test]
    fn a_step_limit_above_its_request_is_rendered_as_the_limit() {
        let mut spec = busybox();
        spec.resources = scarab_pipeline::Resources {
            cpu_millis: Some(700),
            cpu_limit_millis: Some(2000),
            memory_mib: Some(512),
            memory_limit_mib: Some(1024),
        };
        let (requests, limits) = step_quantities(&spec, &PlacementConfig::default());
        assert_eq!(
            requests,
            quantities(&[("cpu", "700m"), ("memory", "512Mi")])
        );
        assert_eq!(
            limits,
            quantities(&[("cpu", "2000m"), ("memory", "1024Mi")])
        );
    }

    /// GH 286: a step's CPU request is never paired with the default's CPU
    /// limit. Taken field by field, `cpu_millis: 4000` would meet the
    /// default's 2000m limit: a limit below the request, which Kubernetes
    /// refuses.
    #[test]
    fn a_step_cpu_request_is_not_paired_with_the_default_cpu_limit() {
        let placement = PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(500),
                cpu_limit_millis: Some(2000),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut spec = busybox();
        spec.resources.cpu_millis = Some(4000);
        let (requests, limits) = step_quantities(&spec, &placement);
        assert_eq!(requests, quantities(&[("cpu", "4000m")]));
        assert_eq!(limits, quantities(&[("cpu", "4000m")]));
    }

    /// GH 286: each axis comes whole from the step when it mentions it, and
    /// whole from the defaults when it does not.
    #[test]
    fn each_axis_comes_whole_from_the_step_or_from_the_defaults() {
        let placement = PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(500),
                cpu_limit_millis: Some(2000),
                memory_mib: Some(256),
                memory_limit_mib: Some(4096),
            },
            ..Default::default()
        };
        let mut spec = busybox();
        spec.resources.memory_mib = Some(1024);
        spec.resources.memory_limit_mib = Some(2048);
        let (requests, limits) = step_quantities(&spec, &placement);
        assert_eq!(
            requests,
            quantities(&[("cpu", "500m"), ("memory", "1024Mi")])
        );
        assert_eq!(
            limits,
            quantities(&[("cpu", "2000m"), ("memory", "2048Mi")])
        );
    }

    /// GH 286: `omit_step_cpu_limit` drops the CPU limit the step and the
    /// defaults set and keeps the CPU request and the memory limit.
    #[test]
    fn omit_step_cpu_limit_keeps_the_cpu_request_and_sets_no_cpu_limit() {
        let placement = PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(500),
                cpu_limit_millis: Some(2000),
                memory_mib: Some(256),
                ..Default::default()
            },
            omit_step_cpu_limit: true,
            ..Default::default()
        };
        let (requests, limits) = step_quantities(&busybox(), &placement);
        assert_eq!(
            requests,
            quantities(&[("cpu", "500m"), ("memory", "256Mi")])
        );
        assert_eq!(limits, quantities(&[("memory", "256Mi")]));

        let mut spec = busybox();
        spec.resources.cpu_millis = Some(1000);
        spec.resources.cpu_limit_millis = Some(3000);
        let (requests, limits) = step_quantities(&spec, &placement);
        assert_eq!(
            requests,
            quantities(&[("cpu", "1000m"), ("memory", "256Mi")])
        );
        assert_eq!(limits, quantities(&[("memory", "256Mi")]));
    }

    /// GH 286: the server refuses to start on `default_resources` it could
    /// not apply.
    #[test]
    fn default_resources_with_a_bad_limit_are_refused() {
        let with = |r: scarab_pipeline::Resources| PlacementConfig {
            default_resources: r,
            ..Default::default()
        };
        for (r, needle) in [
            (
                scarab_pipeline::Resources {
                    cpu_millis: Some(500),
                    cpu_limit_millis: Some(200),
                    ..Default::default()
                },
                "`cpu_limit_millis` (200) is below `cpu_millis` (500)",
            ),
            (
                scarab_pipeline::Resources {
                    memory_limit_mib: Some(1024),
                    ..Default::default()
                },
                "`memory_limit_mib` is set without `memory_mib`",
            ),
            (
                scarab_pipeline::Resources {
                    cpu_millis: Some(500),
                    cpu_limit_millis: Some(0),
                    ..Default::default()
                },
                "`cpu_limit_millis` must be greater than zero",
            ),
        ] {
            let err = with(r).validate().unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
        with(scarab_pipeline::Resources {
            cpu_millis: Some(500),
            cpu_limit_millis: Some(500),
            ..Default::default()
        })
        .validate()
        .expect("a limit equal to its request is valid");
    }

    /// `omit_step_cpu_limit` is read from the operator's file and left out
    /// of the serialized form when off.
    #[test]
    fn omit_step_cpu_limit_is_read_from_the_placement_file() {
        let on: PlacementConfig =
            serde_json::from_value(serde_json::json!({ "omit_step_cpu_limit": true })).unwrap();
        assert!(on.omit_step_cpu_limit);
        let off: PlacementConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(!off.omit_step_cpu_limit);
        assert!(serde_json::to_value(&off)
            .unwrap()
            .get("omit_step_cpu_limit")
            .is_none());
    }

    #[test]
    fn placement_default_resources_used_when_step_requests_none() {
        let spec = busybox();
        let placement = PlacementConfig {
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(1000),
                memory_mib: Some(2048),
                ..Default::default()
            },
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let c = ps
            .containers
            .into_iter()
            .find(|c| c.name == STEP_CONTAINER)
            .unwrap();
        assert_eq!(c.resources.unwrap().requests.unwrap()["cpu"].0, "1000m");
    }

    #[test]
    fn unknown_placement_profile_is_fail_closed() {
        let mut spec = busybox();
        spec.placement_profiles = vec!["ghost".into()];
        // A registry that holds a profile, so a refusal that listed it would show.
        let err = apply_placement(pod_for(&spec), "s", &spec, &with_push_profile())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("placement profile `ghost`")
                && err.contains("not in the operator's placement config")
                && !err.contains("ecr-push"),
            "got: {err}"
        );
    }

    // RT-R2-2: the profile names a Step gives come from the Pipeline file,
    // so Run creation checks them against the registry the executor reads.
    // An unknown name is refused naming the step and the name, and no other
    // profile (git-bug 387f0a3: a repo author must not be able to list the
    // operator's profiles by naming a bogus one); a `registry_auth_only`
    // profile on a Step without `registry_auth` with the text the launch uses.
    #[test]
    fn profile_refusals_name_the_step_and_the_profile_and_no_other_profile() {
        let mut placement = with_push_profile();
        placement
            .profiles
            .push(profile("big", serde_json::json!({"spec":{}})));
        let refused = placement.profile_refusals("build", &["bgi".into()], StepAsks::default());
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(
            refused[0].contains("step `build`")
                && refused[0].contains("`bgi`")
                && !refused[0].contains("`big`")
                && !refused[0].contains("ecr-push"),
            "{refused:?}"
        );
        let refused =
            placement.profile_refusals("steal", &["ecr-push".into()], StepAsks::default());
        assert_eq!(
            refused,
            vec![registry_auth_only_refusal("steal", "ecr-push")]
        );
        let asks = StepAsks {
            registry_auth: true,
            ..StepAsks::default()
        };
        assert!(placement
            .profile_refusals("image/push", &["ecr-push".into(), "big".into()], asks)
            .is_empty());
    }

    /// The server's config with these profiles, as it parses the file.
    fn with_profiles(profiles: serde_json::Value) -> PlacementConfig {
        serde_json::from_value(serde_json::json!({ "profiles": profiles })).unwrap()
    }

    // Attack: the author of a Project the operator did not list names a
    // profile that has `only_for`, or a Run of no repository does. Safe
    // outcome: refused, and an unknown Project never counts as every Project.
    // Every other rule still holds for a Project that is listed.
    #[test]
    fn a_profile_with_only_for_takes_only_the_projects_it_lists() {
        let placement = with_profiles(serde_json::json!([
            { "name": "open" },
            { "name": "gpu", "only_for": { "orgs": ["Acme"], "projects": ["globex/Web"] } },
            { "name": "shared", "only_for": { "orgs": ["acme"] }, "allow_fork_code": true },
            { "name": "push", "only_for": { "orgs": ["acme"] }, "registry_auth_only": true },
        ]));
        let of = |org, project| StepAsks {
            project: Some(RunProject { org, project }),
            ..StepAsks::default()
        };
        let refused = |name: &str, asks| placement.profile_refusals("s", &[name.into()], asks);

        for (org, project) in [("acme", "api"), ("ACME", "web"), ("Globex", "web")] {
            assert!(
                refused("gpu", of(org, project)).is_empty(),
                "{org}/{project}"
            );
        }
        for asks in [
            of("globex", "api"),
            of("acme-labs", "web"),
            of("web", "acme"),
            StepAsks::default(),
        ] {
            assert_eq!(
                refused("gpu", asks),
                [only_for_refusal("s", "gpu")],
                "{asks:?}"
            );
            assert!(refused("open", asks).is_empty(), "{asks:?}");
        }

        let fork = StepAsks {
            fork_code: true,
            ..of("acme", "web")
        };
        assert_eq!(refused("gpu", fork), [fork_code_refusal("s", "gpu")]);
        assert!(refused("shared", fork).is_empty());
        assert_eq!(
            refused("push", of("acme", "web")),
            [registry_auth_only_refusal("s", "push")]
        );
    }

    /// Each mistake would leave the profile open to more Runs than the
    /// operator meant, or to none.
    #[test]
    fn a_mistake_in_only_for_is_refused_at_start() {
        let refusal = |only_for: serde_json::Value| {
            with_profiles(serde_json::json!([{ "name": "gpu", "only_for": only_for }])).validate()
        };
        for valid in [
            serde_json::json!({ "orgs": ["acme"] }),
            serde_json::json!({ "projects": ["acme/web.js", "a-b/c_d"] }),
        ] {
            assert_eq!(refusal(valid), Ok(()));
        }
        let in_orgs = |name: &str| serde_json::json!({ "orgs": ["acme", name] });
        let in_projects = |name: &str| serde_json::json!({ "orgs": ["acme"], "projects": [name] });
        for (only_for, says) in [
            (serde_json::json!({}), "an empty `only_for`"),
            (serde_json::json!({ "orgs": [] }), "an empty `only_for`"),
            (in_orgs("*"), "lists `*` in `only_for.orgs`"),
            (in_orgs("acme/web"), "lists `acme/web` in `only_for.orgs`"),
            (in_orgs(""), "lists `` in `only_for.orgs`"),
            (in_projects("web"), "write a Project as `org/name`"),
            (in_projects("acme/*"), "list the Org in `only_for.orgs`"),
            (in_projects("acme/"), "lists `acme/`"),
            (in_projects("acme/web/api"), "lists `acme/web/api`"),
            (in_projects("acme/web.git"), "without `.git`"),
            (in_projects("acme/ web"), "lists `acme/ web`"),
        ] {
            let refused = refusal(only_for).unwrap_err();
            assert!(
                refused.contains("placement profile `gpu`") && refused.contains(says),
                "{says}: {refused}"
            );
        }

        let only_for = serde_json::json!({ "orgs": ["acme"] });
        for (profiles, says) in [
            (
                serde_json::json!([{ "name": "gpu", "default": true, "only_for": only_for }]),
                "both `default` and `only_for`",
            ),
            (
                serde_json::json!([{ "name": "gpu" }, { "name": "gpu", "only_for": only_for }]),
                "another profile has the same name",
            ),
        ] {
            let refused = with_profiles(profiles).validate().unwrap_err();
            assert!(refused.contains(says), "{refused}");
        }
    }

    /// P3 (git-bug 869e9e3): an operator profile that sets the step
    /// container's resources replaces the ones the Step declares, because
    /// the operator's layers are merged after them and nothing limits what
    /// they set. `layers_replacing_resources` names that profile, so the
    /// launch and the Run page can say so; a Step that declares none, or a
    /// profile that sets none, is not named.
    #[test]
    fn an_operator_profile_replaces_the_resources_a_step_declares() {
        let placement = PlacementConfig {
            profiles: vec![
                profile(
                    "small",
                    serde_json::json!({ "spec": { "containers": [{
                        "name": STEP_CONTAINER,
                        "resources": { "limits": { "cpu": "100m" } }
                    }] } }),
                ),
                profile(
                    "gpu",
                    serde_json::json!({ "spec": { "nodeSelector": { "gpu": "yes" } } }),
                ),
            ],
            ..PlacementConfig::default()
        };
        let mut spec = busybox();
        spec.resources = scarab_pipeline::Resources {
            cpu_millis: Some(2000),
            memory_mib: None,
            ..Default::default()
        };
        spec.placement_profiles = vec!["gpu".into(), "small".into()];
        let pod = apply_placement(pod_for(&spec), "build", &spec, &placement).unwrap();
        let limits = step_container(pod.spec.as_ref().unwrap())
            .resources
            .as_ref()
            .and_then(|r| r.limits.clone())
            .unwrap_or_default();
        assert_eq!(
            limits.get("cpu").map(|q| q.0.as_str()),
            Some("100m"),
            "the profile's value won over the step's 2000m"
        );
        assert_eq!(
            placement.taken_from(&spec).resources_replaced_by,
            vec!["placement profile `small`".to_string()]
        );
        spec.resources = scarab_pipeline::Resources::default();
        assert!(placement.taken_from(&spec).resources_replaced_by.is_empty());
        spec.resources.memory_mib = Some(512);
        spec.placement_profiles = vec!["gpu".into()];
        assert!(placement.taken_from(&spec).resources_replaced_by.is_empty());
        // The default profile a Step gets without naming one is not quoted
        // by name: its name is the operator's, not the Pipeline's.
        let mut placement = placement;
        placement.profiles[0].default = true;
        spec.placement_profiles = Vec::new();
        assert_eq!(
            placement.taken_from(&spec).resources_replaced_by,
            vec!["the operator's default placement profile".to_string()]
        );
    }
}
