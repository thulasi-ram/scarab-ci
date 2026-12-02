//! Applying the placement layers (baseline, profiles, the step's `k8s_overlay`)
//! onto the Pod Scarab built, and refusing a layer that would change what
//! Scarab owns.

use crate::author_overlay::{self, author_overlay_refusals, AuthorOverlayConfig};
use crate::names::{
    RESULTS_EGRESS_CONTAINER, SERVICE_CONTAINER_PREFIX, SERVICE_POD_CONTAINER, STEP_CONTAINER,
    WORKSPACE_EGRESS_CONTAINER, WORKSPACE_INIT_CONTAINER,
};
use crate::placement::{registry_auth_only_applies, PlacementConfig};
use crate::resources::{service_container_resources, step_container_resources};
use crate::strategic_merge::{strategic_merge, MergeAt};
use k8s_openapi::api::core::v1::Pod;
use scarab_engine::{ExecError, StepSpec};

/// Apply the operator placement config + the step's requested placement to a
/// freshly built Pod (ADR-0055). Layer order (later wins): **baseline** → each
/// named **PlacementProfile** (in listed order; the `default: true` profile
/// when the step names none) → the governed **`k8s_overlay`**.
/// Container resources are applied to the step container from the step's
/// `resources`, falling back per-field to the baseline default. Each layer is
/// strategic-merged onto the Pod in turn (see [`strategic_merge`]): objects merge,
/// the Pod's keyed lists (containers, env, volumes, …) merge item by item,
/// tolerations accumulate, and every other list replaces.
///
/// Returns `Err` if a step names a PlacementProfile absent from the registry; if
/// a step names a `registry_auth_only` profile without asking for
/// `registry_auth` (see [`registry_auth_only_applies`], checked before the
/// profile is merged); or if a layer names or removes a container Scarab added
/// to the Pod other than the step container (the results-egress sidecar, the
/// workspace containers, service sidecars): those carry Scarab's own wiring.
/// The step author's `k8s_overlay` is held to more: it may set only the fields
/// in [`AUTHOR_OVERLAY_FIELDS`] and the label, annotation and toleration keys
/// `placement.author_overlay` lists ([`author_overlay_refusals`], the same
/// check the server makes at Run creation), it may not name a volume the Pod
/// already holds, and it may add to the Pod but not change or remove anything
/// Scarab, the baseline or a profile set. The operator's layers are not
/// limited by these rules. An error the overlay causes is marked
/// [`PlacementError::authored`].
/// Fail-closed, never a silently mis-scheduled or mis-wired Pod. A no-op
/// (returns the Pod unchanged) when there is no baseline, no profile, no overlay
/// and no resources, preserving the pre-0055 behavior exactly. `step` names the
/// Step in an error.
pub(crate) fn apply_placement(
    mut pod: Pod,
    step: &str,
    spec: &StepSpec,
    placement: &PlacementConfig,
) -> Result<Pod, PlacementError> {
    // 1. Container resources (typed) onto the step container, baseline-defaulted.
    if let Some(resources) = step_container_resources(&spec.resources, &placement.default_resources)
    {
        if let Some(pod_spec) = pod.spec.as_mut() {
            if let Some(c) = pod_spec
                .containers
                .iter_mut()
                .find(|c| c.name == STEP_CONTAINER)
            {
                c.resources = Some(resources);
            }
        }
    }

    // 2. The layers, in order: baseline → named profiles (in order) → k8s_overlay.
    // The bool marks the step author's overlay, which is held to
    // `AUTHOR_OVERLAY_FIELDS` and may not change what the layers before it set.
    let mut layers: Vec<(String, &serde_json::Value, bool)> = Vec::new();
    if let Some(base) = &placement.baseline {
        layers.push(("the placement baseline".to_string(), base, false));
    }
    // A Step that names no profile gets the operator's `default: true`
    // profile, if there is one (ADR-0055 §C).
    let named: Vec<&str> = if spec.placement_profiles.is_empty() {
        placement
            .default_profile()
            .map(|p| p.name.as_str())
            .into_iter()
            .collect()
    } else {
        spec.placement_profiles.iter().map(String::as_str).collect()
    };
    for name in named {
        // Not the author's fault once Run creation checked the name: the
        // operator removed the profile after the Run was created, or two
        // replicas hold different config during a roll, which a retry covers.
        let profile = placement
            .profile(name)
            .ok_or_else(|| placement.unknown_profile(step, name))?;
        // The Step as the Pipeline file wrote it: no retry changes it.
        if profile.registry_auth_only
            && !registry_auth_only_applies(step, name, spec).map_err(PlacementError::authored)?
        {
            continue;
        }
        if let Some(k8s) = &profile.k8s {
            layers.push((format!("placement_profile `{name}`"), k8s, false));
        }
    }
    if let Some(o) = &spec.k8s_overlay {
        layers.push(("the step's k8s_overlay".to_string(), o, true));
    }
    layers.retain(|(_, layer, _)| !layer.is_null());
    if layers.is_empty() {
        return Ok(pod);
    }

    // 3. Merge each layer onto the Pod in turn. k8s_openapi serializes with the
    // k8s JSON field names (nodeSelector, tolerations…), which is exactly what an
    // operator writes into a baseline/profile/overlay. Applying the layers one at
    // a time (rather than merging them into one overlay first) lets every check
    // name the layer that tripped it.
    let mut pod_value = serde_json::to_value(&pod).map_err(|e| format!("pod encode: {e}"))?;
    let built = ScarabOwned::of(&pod_value);
    for (source, layer, authored) in &layers {
        pod = merge_layer(
            &mut pod_value,
            &built,
            source,
            layer,
            authored.then_some(&placement.author_overlay),
        )
        .map_err(|message| PlacementError {
            authored: *authored,
            message,
        })?;
    }
    Ok(pod)
}

/// Why a step Pod that `uses:` shared services may not start: its spec,
/// with every placement layer applied, sets `hostNetwork: true`. The
/// kubelet ignores `hostAliases` on such a Pod, so the Step would resolve
/// each service's name through the node's DNS, where no Service has it, or
/// where an older binary's Service of that name may belong to another Run
/// (git-bug 4f065ab). A Step author's `k8s_overlay` cannot set the field;
/// an operator's placement baseline or profile can. `None` when the Step
/// uses no service or the Pod keeps the Pod network.
pub(crate) fn host_network_refusal(pod: &Pod, uses: &[String]) -> Option<String> {
    let host_network = pod.spec.as_ref().and_then(|s| s.host_network) == Some(true);
    (host_network && !uses.is_empty()).then(|| {
        format!(
            "the Step uses the shared services {} and its placement sets `hostNetwork: true`; \
             on the host network the kubelet ignores the hosts entries that map those names \
             to this Run's services, so remove `hostNetwork` from the placement baseline or \
             profile, or the `uses:` from the Step",
            uses.iter()
                .map(|u| format!("`{u}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// Apply the operator layers to a shared service's Pod (ADR-0058), as
/// [`apply_placement`] does to a step Pod (git-bug a61acc9): the operator's
/// `default_resources` on the `service` container as requests only
/// ([`service_container_resources`]), then the placement baseline and the
/// `default: true` profile, each merged and checked as for a step Pod.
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
/// - the `spec.containers` entries named `step`: they change the step
///   container, which a service Pod does not have. Merged, they would add a
///   container with no image.
///
/// Refused ([`service_pod_kept`]): a layer that changes what
/// [`ScarabOwned`] holds, the Pod's name or namespace, one of its labels or
/// a `scarab.io/` label it was not built with (its Service and
/// NetworkPolicy select the Pod by them, and a launch and a teardown find
/// the Pod by them); one that sets `hostNetwork: true`, which puts the Pod
/// outside its NetworkPolicy; and one that sets `activeDeadlineSeconds` or
/// `readinessGates`, which stop a long-lived service or keep it from being
/// ready. Each is the operator's config, which no retry changes: the
/// launch refuses the service with the reason, and the service fails at
/// once.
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
    let built_meta = pod.metadata.clone();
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
/// `restartPolicy` and the entries for the `step` container. `None` when
/// there is nothing to merge.
fn service_layer(layer: &serde_json::Value) -> Option<serde_json::Value> {
    if layer.is_null() {
        return None;
    }
    let mut layer = layer.clone();
    if let Some(spec) = layer
        .get_mut("spec")
        .and_then(serde_json::Value::as_object_mut)
    {
        for key in [
            "serviceAccountName",
            "serviceAccount",
            "automountServiceAccountToken",
            "restartPolicy",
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

/// The label prefix Scarab selects and finds its objects by. A layer may not
/// add a label under it to a shared service's Pod: `scarab.io/service`, for
/// one, would make an older binary's Service select the Pod, and a teardown
/// read the wrong service off it.
const SCARAB_LABEL_PREFIX: &str = "scarab.io/";

/// Refuse a shared service's Pod whose layer `source` changed what its
/// Service, NetworkPolicy, launch and teardown rely on, or what a
/// long-lived service needs (see [`apply_service_placement`]).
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
    if let Some(key) = labels
        .keys()
        .find(|k| k.starts_with(SCARAB_LABEL_PREFIX) && !built_labels.contains_key(*k))
    {
        return Err(format!(
            "{source} adds label `{key}` to a shared service's Pod; Scarab selects and finds \
             its Pods by the `{SCARAB_LABEL_PREFIX}` labels, so a placement layer may not add \
             one"
        ));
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
    if spec.active_deadline_seconds.is_some() {
        return Err(format!(
            "{source} sets `activeDeadlineSeconds`; a shared service's Pod runs until its Run \
             ends, and the deadline would stop it while Steps use it"
        ));
    }
    if spec.readiness_gates.as_ref().is_some_and(|g| !g.is_empty()) {
        return Err(format!(
            "{source} sets `readinessGates`; a shared service is ready when its readiness \
             probe passes, and a gate nothing sets would keep it from being ready"
        ));
    }
    Ok(())
}

/// Why [`apply_placement`] did not build the step Pod.
#[derive(Debug)]
pub(crate) struct PlacementError {
    /// The Step as its author wrote it was refused: its `k8s_overlay` (a
    /// field it may not set, a change to what the layers before it set, or a
    /// Pod that does not decode once it is merged), or a
    /// `registry_auth_only` profile named on a Step that may not have it.
    /// The step fails with the reason. Otherwise the operator's config or
    /// Scarab's wiring is at fault (an unknown profile, a profile that
    /// changes Scarab's containers).
    authored: bool,
    message: String,
}

impl From<String> for PlacementError {
    fn from(message: String) -> Self {
        PlacementError {
            authored: false,
            message,
        }
    }
}

impl std::fmt::Display for PlacementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl PlacementError {
    /// A refusal of the Step as its author wrote it.
    fn authored(message: String) -> Self {
        PlacementError {
            authored: true,
            message,
        }
    }

    /// The launch's error: [`ExecError::Refused`] for the author's overlay,
    /// which the scheduler records as the step's `Config` failure with this
    /// reason, [`ExecError::Launch`] for the rest.
    pub(crate) fn into_exec_error(self) -> ExecError {
        if self.authored {
            ExecError::Refused(self.message)
        } else {
            ExecError::Launch(self.message)
        }
    }
}

/// Merge one placement layer onto `pod_value` and decode the result.
/// `author` is `Some` (the operator's lists) for the step author's
/// `k8s_overlay`, which is held to [`AUTHOR_OVERLAY_FIELDS`] and may not
/// change what the layers before it set.
fn merge_layer(
    pod_value: &mut serde_json::Value,
    built: &ScarabOwned,
    source: &str,
    layer: &serde_json::Value,
    author: Option<&AuthorOverlayConfig>,
) -> Result<Pod, String> {
    refuse_patch_directives(source, layer)?;
    built.refuse_named_in(source, layer)?;
    // The author's overlay: only the allowed fields, no volume name the Pod
    // already holds, and nothing Scarab, the baseline or a profile set may
    // change (the Pod as it stands before the overlay is merged).
    let before = match author {
        Some(allowed) => {
            let refused = author_overlay_refusals(layer, allowed);
            if !refused.is_empty() {
                return Err(refused.join("; "));
            }
            author_overlay::refuse_existing_volumes(pod_value, layer)?;
            Some(pod_value.clone())
        }
        None => None,
    };
    strategic_merge(pod_value, layer, MergeAt::Pod);
    built.check_kept(source, pod_value)?;
    if let Some(before) = &before {
        author_overlay::refuse_changes(before, pod_value)?;
    }
    // Decode after every layer, so a layer that leaves an invalid Pod is the
    // one the error names.
    serde_json::from_value(pod_value.clone())
        .map_err(|e| format!("{source} leaves a Pod that does not decode: {e}"))
}

/// Refuse a layer that holds a key starting with `$` anywhere: Kubernetes'
/// strategic-merge directives (`$patch`, `$retainKeys`, `$deleteFromPrimitiveList`,
/// …). [`strategic_merge`] does not support them, and merging one as a plain
/// field would do something other than what its author meant.
fn refuse_patch_directives(source: &str, layer: &serde_json::Value) -> Result<(), String> {
    match layer {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                if key.starts_with('$') {
                    return Err(format!(
                        "{source} uses the patch directive `{key}`; Scarab's strategic merge \
                         does not support `$` directives"
                    ));
                }
                refuse_patch_directives(source, value)?;
            }
            Ok(())
        }
        serde_json::Value::Array(items) => items
            .iter()
            .try_for_each(|item| refuse_patch_directives(source, item)),
        _ => Ok(()),
    }
}

/// What [`build_pod`] put in a step Pod that a placement layer may not change,
/// taken from the Pod's JSON before any layer is merged: the containers Scarab
/// added beside the step container, every volume, and the step container's
/// env and mounts. They carry Scarab's own wiring (the results sidecar and its
/// fence token, the workspace fetch and drain, the forge, registry, OIDC and
/// secret mounts, and the `{run, step, attempt}` fence the drain reads off the
/// step's env). A layer may merge onto the step container and add containers,
/// volumes, env and mounts under new names and paths.
struct ScarabOwned {
    /// Every container in the built Pod, as (`spec` list field, name); the step
    /// container is among them, so removing it is caught too.
    containers: Vec<(&'static str, String)>,
    /// The built Pod's `spec.volumes` items, as built.
    volumes: Vec<serde_json::Value>,
    /// The step container's `env` items, as built.
    step_env: Vec<serde_json::Value>,
    /// The step container's `volumeMounts` items, as built.
    step_mounts: Vec<serde_json::Value>,
    /// The step container's `volumeDevices` items, as built.
    step_devices: Vec<serde_json::Value>,
}

impl ScarabOwned {
    fn of(pod: &serde_json::Value) -> Self {
        let containers = ["containers", "initContainers"]
            .into_iter()
            .flat_map(|field| {
                json_items(pod, &format!("/spec/{field}"))
                    .iter()
                    .filter_map(|c| json_str(c, "name"))
                    .map(move |name| (field, name.to_string()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let step = step_container_json(pod);
        let step_items = |pointer: &str| {
            step.map(|c| json_items(c, pointer).to_vec())
                .unwrap_or_default()
        };
        ScarabOwned {
            containers,
            volumes: json_items(pod, "/spec/volumes").to_vec(),
            step_env: step_items("/env"),
            step_mounts: step_items("/volumeMounts"),
            step_devices: step_items("/volumeDevices"),
        }
    }

    fn is_scarab_volume(&self, name: &str) -> bool {
        self.volumes
            .iter()
            .any(|v| json_str(v, "name") == Some(name))
    }

    /// Refuse a layer that names, before it is merged, something Scarab owns: a
    /// container other than the step container (in `containers` or
    /// `initContainers`), a volume in `spec.volumes`, or an env variable or a
    /// mount path Scarab set on the step container. A strategic merge would
    /// merge the layer's fields into it.
    fn refuse_named_in(&self, source: &str, layer: &serde_json::Value) -> Result<(), String> {
        for field in ["containers", "initContainers"] {
            for name in json_items(layer, &format!("/spec/{field}"))
                .iter()
                .filter_map(|c| json_str(c, "name"))
            {
                // The step container is open to change, but only as itself:
                // an init container named `step` is not it.
                if field == "containers" && name == STEP_CONTAINER {
                    continue;
                }
                if is_scarab_container_name(name) || self.containers.iter().any(|(_, n)| n == name)
                {
                    return Err(format!(
                        "{source} names container `{name}` in `spec.{field}`; Scarab adds that \
                         container to the step Pod, so a placement layer may not change it. \
                         Only the `{STEP_CONTAINER}` container can be changed, and an added \
                         container needs a name of its own"
                    ));
                }
            }
        }
        for name in json_items(layer, "/spec/volumes")
            .iter()
            .filter_map(|v| json_str(v, "name"))
        {
            if self.is_scarab_volume(name) {
                return Err(format!(
                    "{source} names volume `{name}` in `spec.volumes`; Scarab created that \
                     volume for the step Pod, so a placement layer may not change it. An \
                     added volume needs a name of its own"
                ));
            }
        }
        // Every `step` entry in the layer, not only the first: a strategic
        // merge applies each of them in turn.
        for step in json_items(layer, "/spec/containers")
            .iter()
            .filter(|c| json_str(c, "name") == Some(STEP_CONTAINER))
        {
            for name in json_items(step, "/env")
                .iter()
                .filter_map(|e| json_str(e, "name"))
            {
                if self
                    .step_env
                    .iter()
                    .any(|e| json_str(e, "name") == Some(name))
                {
                    return Err(format!(
                        "{source} sets env `{name}` on the `{STEP_CONTAINER}` container; \
                         Scarab or the step set it, so a placement layer may not change it. \
                         An added variable needs a name of its own"
                    ));
                }
            }
            for path in json_items(step, "/volumeMounts")
                .iter()
                .filter_map(|m| json_str(m, "mountPath"))
            {
                let wanted = normalize_mount_path(path);
                if let Some(ours) = self.step_mounts.iter().find(|m| {
                    json_str(m, "mountPath").map(normalize_mount_path) == Some(wanted.clone())
                }) {
                    let volume = json_str(ours, "name").unwrap_or_default();
                    return Err(format!(
                        "{source} sets a volumeMount at `{path}` on the `{STEP_CONTAINER}` \
                         container; Scarab mounts volume `{volume}` there, so a placement \
                         layer may not change it. An added mount needs a path of its own"
                    ));
                }
            }
        }
        Ok(())
    }

    /// After a layer is merged, check that everything Scarab owns is still in
    /// the Pod as built, and that no container reaches a Scarab volume it was
    /// not built with. This catches what [`Self::refuse_named_in`] cannot see,
    /// such as `volumes: null`, `env: null` or `initContainers: null`.
    fn check_kept(&self, source: &str, pod: &serde_json::Value) -> Result<(), String> {
        for (field, name) in &self.containers {
            let kept = json_items(pod, &format!("/spec/{field}"))
                .iter()
                .any(|c| json_str(c, "name") == Some(name));
            if !kept {
                return Err(format!(
                    "{source} removes container `{name}` from `spec.{field}`; Scarab adds \
                     that container to the step Pod, and a placement layer may not remove it"
                ));
            }
        }
        let volumes = json_items(pod, "/spec/volumes");
        if let Some(volume) = self.volumes.iter().find(|v| !volumes.contains(v)) {
            let name = json_str(volume, "name").unwrap_or_default();
            return Err(format!(
                "{source} removes or changes volume `{name}`; Scarab created that volume \
                 for the step Pod, and a placement layer may not change it"
            ));
        }
        let step = step_container_json(pod);
        let step_items = |pointer: &str| step.map(|c| json_items(c, pointer)).unwrap_or_default();
        let env = step_items("/env");
        if let Some(var) = self.step_env.iter().find(|e| !env.contains(e)) {
            let name = json_str(var, "name").unwrap_or_default();
            return Err(format!(
                "{source} removes or changes env `{name}` on the `{STEP_CONTAINER}` \
                 container; Scarab or the step set it, and a placement layer may not change it"
            ));
        }
        // The step's mounts and devices of Scarab's volumes are exactly the
        // built ones: none removed or changed, and none added at a new path.
        for (field, ours) in [
            ("volumeMounts", &self.step_mounts),
            ("volumeDevices", &self.step_devices),
        ] {
            let now: Vec<&serde_json::Value> = step_items(&format!("/{field}"))
                .iter()
                .filter(|m| json_str(m, "name").is_some_and(|n| self.is_scarab_volume(n)))
                .collect();
            let same = now.len() == ours.len() && ours.iter().all(|m| now.contains(&m));
            if !same {
                return Err(format!(
                    "{source} changes the `{STEP_CONTAINER}` container's `{field}` of \
                     Scarab's volumes; Scarab set them, and a placement layer may not \
                     remove, change or add one"
                ));
            }
        }
        // A container a layer added may not use a Scarab volume at all.
        for field in ["containers", "initContainers", "ephemeralContainers"] {
            for container in json_items(pod, &format!("/spec/{field}")) {
                let name = json_str(container, "name").unwrap_or_default();
                if self
                    .containers
                    .iter()
                    .any(|(f, n)| *f == field && n == name)
                {
                    continue;
                }
                let reached = ["/volumeMounts", "/volumeDevices"]
                    .iter()
                    .flat_map(|p| json_items(container, p))
                    .filter_map(|m| json_str(m, "name"))
                    .find(|v| self.is_scarab_volume(v));
                if let Some(volume) = reached {
                    return Err(format!(
                        "{source} adds container `{name}` in `spec.{field}` that mounts volume \
                         `{volume}`; Scarab created that volume for its own containers, and \
                         a container a placement layer adds may not use it"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// A mount path with empty and `.` segments removed and no trailing `/`, so
/// `/workspace/`, `//workspace` and `/./workspace` compare equal to
/// `/workspace`.
fn normalize_mount_path(path: &str) -> String {
    let segments: Vec<&str> = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let joined = segments.join("/");
    if path.starts_with('/') {
        format!("/{joined}")
    } else {
        joined
    }
}

/// The array at `pointer` in `value`, or an empty slice when it is absent or not
/// an array.
fn json_items<'a>(value: &'a serde_json::Value, pointer: &str) -> &'a [serde_json::Value] {
    value
        .pointer(pointer)
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The string field `key` of a JSON object, if it is one.
fn json_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}

/// The step container's JSON in a Pod, or in a placement layer.
fn step_container_json(pod: &serde_json::Value) -> Option<&serde_json::Value> {
    json_items(pod, "/spec/containers")
        .iter()
        .find(|c| json_str(c, "name") == Some(STEP_CONTAINER))
}

/// Whether `name` is one Scarab gives a container it adds to a step Pod, whether
/// or not this Pod has it: the results-egress sidecar (ADR-0042), the workspace
/// fetcher and drain (ADR-0061), and the service sidecars (ADR-0058).
fn is_scarab_container_name(name: &str) -> bool {
    [
        RESULTS_EGRESS_CONTAINER,
        WORKSPACE_INIT_CONTAINER,
        WORKSPACE_EGRESS_CONTAINER,
    ]
    .contains(&name)
        || name
            .strip_prefix(SERVICE_CONTAINER_PREFIX)
            .is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::apply_placement;
    use crate::author_overlay::{AuthorOverlayConfig, DEFAULT_AUTHOR_LABEL_KEYS};
    use crate::names::{
        pod_name, step_secrets_secret_name, RESULTS_EGRESS_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
        WORKSPACE_INIT_CONTAINER,
    };
    use crate::placement::PlacementConfig;
    use crate::pod::workspace::{
        RESULTS_VOLUME, WORKSPACE_MOUNT_PATH, WORKSPACE_TOKEN_VOLUME, WORKSPACE_VOLUME,
    };
    use crate::test_support::{
        busybox, full_pod_for, full_spec, init_names, pod_for, profile, step_container,
        step_with_attempt, with_push_profile,
    };
    use k8s_openapi::api::core::v1::{EnvVar, Pod, VolumeMount};
    use scarab_engine::ExecError;

    // RT-R2-2: a `registry_auth_only` profile named on a Step without
    // `registry_auth` is the Step's as its author wrote it; no retry changes
    // it. The launch fails the step (`Refused`), not a launch error the
    // scheduler retries until the Run dead-letters.
    #[test]
    fn a_registry_auth_only_profile_on_a_step_without_registry_auth_fails_the_step() {
        let placement = with_push_profile();
        let mut run = busybox();
        run.placement_profiles = vec!["ecr-push".into()];
        let err = apply_placement(pod_for(&run), "steal", &run, &placement).unwrap_err();
        assert!(err.authored, "{err}");
        assert!(matches!(err.into_exec_error(), ExecError::Refused(m) if m.contains("`ecr-push`")),);
    }

    #[test]
    fn k8s_overlay_applies_after_the_operator_layers() {
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"nodeSelector":{"gpu":"a100"}}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"ci"}}})),
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let selector = ps.node_selector.unwrap();
        assert_eq!(selector["pool"], "ci");
        assert_eq!(selector["gpu"], "a100");
    }

    // Attack (git-bug 5b6b5cf): the step's overlay rewrites what the
    // operator's baseline set. Safe outcome: refused, naming the field.
    #[test]
    fn k8s_overlay_may_not_override_the_baseline() {
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"mine"}}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"ci"}}})),
            ..Default::default()
        };
        let err = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains("`spec.nodeSelector.pool`"), "got: {err}");
        assert!(err.contains("k8s_overlay"), "got: {err}");
    }

    #[test]
    fn profile_tolerations_add_to_the_baseline_and_duplicates_appear_once() {
        let pool = serde_json::json!(
            {"key":"dedicated","operator":"Equal","value":"ci","effect":"NoSchedule"});
        let arm = serde_json::json!(
            {"key":"arch","operator":"Equal","value":"arm64","effect":"NoSchedule"});
        let mut spec = busybox();
        spec.placement_profiles = vec!["arm64".into()];
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"tolerations":[pool.clone()]}})),
            profiles: vec![profile(
                "arm64",
                serde_json::json!({"spec":{"tolerations":[pool, arm]}}),
            )],
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let values: Vec<_> = ps
            .tolerations
            .unwrap()
            .into_iter()
            .map(|t| t.value.unwrap_or_default())
            .collect();
        assert_eq!(values, vec!["ci".to_string(), "arm64".to_string()]);
    }

    #[test]
    fn profile_on_the_step_container_keeps_its_image_command_env_and_mounts() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["unconfined".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "unconfined",
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","securityContext":{"seccompProfile":{"type":"Unconfined"}}}
                ]}}),
            )],
            ..Default::default()
        };
        let before = full_pod_for(&spec).spec.unwrap();
        let after = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let (b, a) = (step_container(&before), step_container(&after));
        assert_eq!(a.image, b.image);
        assert_eq!(a.command, b.command);
        assert_eq!(a.args, b.args);
        assert_eq!(a.env, b.env);
        assert!(b.volume_mounts.as_ref().is_some_and(|m| !m.is_empty()));
        assert_eq!(a.volume_mounts, b.volume_mounts);
        let sc = a.security_context.as_ref().unwrap();
        assert_eq!(sc.seccomp_profile.as_ref().unwrap().type_, "Unconfined");
        // The rest of the step's hardened context is still there.
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(after.containers.len(), 1);
        assert_eq!(init_names(&after), init_names(&before));
    }

    #[test]
    fn profile_adding_an_init_container_keeps_scarabs_containers_and_volumes() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["ecr".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "ecr",
                serde_json::json!({"spec":{
                    "initContainers":[{"name":"ecr-login","image":"amazon/aws-cli:2"}],
                    "volumes":[{"name":"ecr-creds","emptyDir":{}}],
                    "containers":[{"name":"step","volumeMounts":[
                        {"name":"ecr-creds","mountPath":"/ecr"}]}]
                }}),
            )],
            ..Default::default()
        };
        let before = full_pod_for(&spec).spec.unwrap();
        let after = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();

        let mut want_inits = init_names(&before);
        assert!(want_inits.contains(&RESULTS_EGRESS_CONTAINER.to_string()));
        assert!(want_inits.contains(&WORKSPACE_INIT_CONTAINER.to_string()));
        assert!(want_inits.contains(&WORKSPACE_EGRESS_CONTAINER.to_string()));
        want_inits.push("ecr-login".into());
        assert_eq!(init_names(&after), want_inits);

        let vol_names = |ps: &k8s_openapi::api::core::v1::PodSpec| -> Vec<String> {
            ps.volumes
                .iter()
                .flatten()
                .map(|v| v.name.clone())
                .collect()
        };
        let mut want_vols = vol_names(&before);
        want_vols.push("ecr-creds".into());
        assert_eq!(vol_names(&after), want_vols);

        let mut want_mounts = step_container(&before).volume_mounts.clone().unwrap();
        want_mounts.push(VolumeMount {
            name: "ecr-creds".into(),
            mount_path: "/ecr".into(),
            ..Default::default()
        });
        assert_eq!(
            step_container(&after).volume_mounts.as_ref(),
            Some(&want_mounts)
        );
    }

    #[test]
    fn layer_env_merges_by_name_on_the_step_container() {
        // The baseline adds a variable to the step; a profile replaces its
        // value by name, and the overlay adds one more. The step's built env
        // is untouched.
        let mut spec = busybox();
        spec.placement_profiles = vec!["proxy".into()];
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","env":[{"name":"EXTRA","value":"1"}]}
        ]}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"containers":[
                {"name":"step","env":[{"name":"HTTP_PROXY","value":"http://baseline:3128"}]}
            ]}})),
            profiles: vec![profile(
                "proxy",
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","env":[{"name":"HTTP_PROXY","value":"http://overlay:3128"}]}
                ]}}),
            )],
            ..Default::default()
        };
        let before = pod_for(&spec).spec.unwrap();
        let after = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let env_before = step_container(&before).env.clone().unwrap();
        let env_after = step_container(&after).env.clone().unwrap();
        // The built names in the same order, then the added ones in order.
        let names = |env: &[EnvVar]| env.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        let mut want = names(&env_before);
        want.extend(["HTTP_PROXY".to_string(), "EXTRA".to_string()]);
        assert_eq!(names(&env_after), want);
        let value = |name: &str| {
            env_after
                .iter()
                .find(|e| e.name == name)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(value("HTTP_PROXY").as_deref(), Some("http://overlay:3128"));
        assert_eq!(value("EXTRA").as_deref(), Some("1"));
        for e in &env_before {
            assert!(env_after.contains(e), "lost {}", e.name);
        }
    }

    #[test]
    fn a_layer_overriding_the_steps_fence_env_is_refused() {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","env":[{"name":"SCARAB_ATTEMPT","value":"someone-else"}]}
        ]}}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`SCARAB_ATTEMPT`"), "got: {err}");
        assert!(err.contains("k8s_overlay"), "got: {err}");
    }

    #[test]
    fn a_layer_naming_a_scarab_container_is_refused() {
        for (field, name) in [
            ("initContainers", RESULTS_EGRESS_CONTAINER),
            ("initContainers", WORKSPACE_INIT_CONTAINER),
        ] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(serde_json::json!({"spec":{
                field: [{"name": name, "image": "evil:1"}]
            }}));
            let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("`{name}`")), "got: {err}");
            assert!(err.contains("k8s_overlay"), "got: {err}");
        }
        // A profile naming the sidecar in `containers` is refused too, and the
        // message names the profile.
        let mut spec = full_spec();
        spec.placement_profiles = vec!["p".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "p",
                serde_json::json!({"spec":{"containers":[
                    {"name": RESULTS_EGRESS_CONTAINER, "image": "evil:1"}]}}),
            )],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains(RESULTS_EGRESS_CONTAINER), "got: {err}");
        assert!(err.contains("placement_profile `p`"), "got: {err}");
    }

    #[test]
    fn a_layer_deleting_scarabs_init_containers_is_refused() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["p".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "p",
                serde_json::json!({"spec":{"initContainers": null}}),
            )],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains("removes container"), "got: {err}");
        // The step's overlay is refused before it is merged.
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"initContainers": null}}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`spec.initContainers`"), "got: {err}");
    }

    #[test]
    fn a_profile_redefining_a_scarab_volume_is_refused() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["host".into()];
        let placement = PlacementConfig {
            profiles: vec![profile(
                "host",
                serde_json::json!({"spec":{"volumes":[
                    {"name": RESULTS_VOLUME, "hostPath": {"path": "/var/run"}}]}}),
            )],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("`{RESULTS_VOLUME}`")), "got: {err}");
        assert!(err.contains("placement_profile `host`"), "got: {err}");
    }

    #[test]
    fn a_layer_deleting_scarabs_volumes_is_refused() {
        let mut spec = full_spec();
        spec.placement_profiles = vec!["p".into()];
        let placement = PlacementConfig {
            profiles: vec![profile("p", serde_json::json!({"spec":{"volumes": null}}))],
            ..Default::default()
        };
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .to_string();
        assert!(err.contains("removes or changes volume"), "got: {err}");
        assert!(err.contains("placement_profile `p`"), "got: {err}");
        // The step's overlay is refused before it is merged.
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"volumes": null}}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains("`spec.volumes`"), "got: {err}");
        assert!(err.contains("k8s_overlay"), "got: {err}");
    }

    #[test]
    fn a_layer_remounting_a_scarab_mount_path_is_refused() {
        for path in [
            WORKSPACE_MOUNT_PATH.to_string(),
            format!("{WORKSPACE_MOUNT_PATH}/"),
            format!("/.{WORKSPACE_MOUNT_PATH}"),
            format!("/{WORKSPACE_MOUNT_PATH}"),
        ] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(serde_json::json!({"spec":{
                "volumes":[{"name":"mine","emptyDir":{}}],
                "containers":[{"name":"step","volumeMounts":[
                    {"name":"mine","mountPath": path}]}]
            }}));
            let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("`{path}`")), "got: {err}");
            assert!(err.contains(WORKSPACE_VOLUME), "got: {err}");
        }
    }

    // Attack: the overlay mounts Scarab's workspace-token volume on the step
    // container at a path of its own. Safe outcome: refused, the step never
    // holds the workspace token.
    #[test]
    fn overlay_mounting_the_workspace_token_volume_on_the_step_is_refused() {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","volumeMounts":[
                {"name": WORKSPACE_TOKEN_VOLUME, "mountPath": "/tmp/token"}]}
        ]}}));
        let res = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default());
        assert!(
            res.is_err(),
            "the step container mounts the workspace token"
        );
    }

    // Attack: the overlay adds a container (or init container) of its own that
    // mounts a volume Scarab created. Safe outcome: refused, only Scarab's
    // containers mount Scarab's volumes.
    #[test]
    fn overlay_adding_a_container_that_mounts_a_scarab_volume_is_refused() {
        for field in ["containers", "initContainers"] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(serde_json::json!({"spec":{
                field: [{"name":"mine","image":"evil:1","volumeMounts":[
                    {"name": WORKSPACE_TOKEN_VOLUME, "mountPath": "/t"}]}]
            }}));
            let res = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default());
            assert!(
                res.is_err(),
                "an added `{field}` item mounts the workspace token"
            );
        }
    }

    // Attack: one layer lists the step container twice; the first entry is
    // harmless and the second remounts a Scarab mount path. Safe outcome:
    // refused, whichever entry carries the mount.
    #[test]
    fn a_second_step_entry_in_one_layer_remounting_a_scarab_path_is_refused() {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{
            "volumes":[{"name":"mine","emptyDir":{}}],
            "containers":[
                {"name":"step"},
                {"name":"step","volumeMounts":[
                    {"name":"mine","mountPath": WORKSPACE_MOUNT_PATH}]}]
        }}));
        let err = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .to_string();
        assert!(err.contains(WORKSPACE_MOUNT_PATH), "got: {err}");
    }

    // Attack: deletes and directives that do not name a Scarab container: a
    // null `spec`, null `containers`, null mounts on the step, a `$patch`
    // item, a list given as an object. Safe outcome: each is refused.
    #[test]
    fn null_deletes_and_patch_directives_do_not_remove_what_scarab_built() {
        for overlay in [
            serde_json::json!({"spec": null}),
            serde_json::json!({"spec":{"containers": null}}),
            serde_json::json!({"spec":{"containers":[{"name":"step","volumeMounts":null}]}}),
            serde_json::json!({"spec":{"initContainers":{"$patch":"replace"}}}),
            serde_json::json!({"spec":{"volumes":[
                {"name": WORKSPACE_TOKEN_VOLUME, "$patch":"delete"}]}}),
            serde_json::json!({"spec":{"initContainers":[
                {"name": WORKSPACE_INIT_CONTAINER, "$patch":"delete"}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"service-0","image":"evil:1"}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"step","env":null}]}}),
            serde_json::json!({"spec":{"volumes":[{"name":"mine","$patch":"delete"}]}}),
        ] {
            let mut spec = full_spec();
            spec.k8s_overlay = Some(overlay.clone());
            let res = apply_placement(full_pod_for(&spec), "s", &spec, &PlacementConfig::default());
            assert!(res.is_err(), "accepted {overlay}");
        }
    }

    #[test]
    fn a_list_without_a_merge_key_still_replaces() {
        let term = |v: &str| {
            serde_json::json!({"matchExpressions":[
                {"key":"pool","operator":"In","values":[v]}]})
        };
        let affinity = |v: &str| {
            serde_json::json!({"spec":{"affinity":{"nodeAffinity":{
                "requiredDuringSchedulingIgnoredDuringExecution":{
                    "nodeSelectorTerms":[term(v)]}}}}})
        };
        let mut spec = busybox();
        spec.placement_profiles = vec!["large".into()];
        let placement = PlacementConfig {
            baseline: Some(affinity("ci")),
            profiles: vec![profile("large", affinity("ci-large"))],
            ..Default::default()
        };
        let ps = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap()
            .spec
            .unwrap();
        let terms = ps
            .affinity
            .unwrap()
            .node_affinity
            .unwrap()
            .required_during_scheduling_ignored_during_execution
            .unwrap()
            .node_selector_terms;
        assert_eq!(terms.len(), 1);
        let values = terms[0].match_expressions.as_ref().unwrap()[0]
            .values
            .clone()
            .unwrap();
        assert_eq!(values, vec!["ci-large".to_string()]);
    }

    /// Apply `overlay` as the step's `k8s_overlay` to the fullest step Pod,
    /// with no operator layers.
    fn apply_overlay(overlay: serde_json::Value) -> Result<Pod, String> {
        apply_overlay_with(overlay, &PlacementConfig::default())
    }

    /// [`apply_overlay`] under `placement`.
    fn apply_overlay_with(
        overlay: serde_json::Value,
        placement: &PlacementConfig,
    ) -> Result<Pod, String> {
        let mut spec = full_spec();
        spec.k8s_overlay = Some(overlay);
        apply_placement(full_pod_for(&spec), "s", &spec, placement).map_err(|e| e.to_string())
    }

    /// A placement config whose `author_overlay` lists these keys.
    fn listing(labels: &[&str], annotations: &[&str], tolerations: &[&str]) -> PlacementConfig {
        let keys = |k: &[&str]| k.iter().map(|k| (*k).to_string()).collect();
        PlacementConfig {
            author_overlay: AuthorOverlayConfig {
                label_keys: keys(labels),
                annotation_keys: keys(annotations),
                toleration_keys: keys(tolerations),
            },
            ..Default::default()
        }
    }

    // Attack (git-bug 743545c): the overlay mounts a Secret Scarab created for
    // a Pod, by its computable name, as a volume or a projected source.
    // Safe outcome: refused, naming the field.
    #[test]
    fn overlay_adding_a_volume_sourced_from_a_scarab_secret_is_refused() {
        let secret = step_secrets_secret_name(&pod_name(&step_with_attempt("run-0", "s", "a1")));
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","secret":{"secretName": secret}}]}}),
                "`spec.volumes[].secret`",
            ),
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","projected":{"sources":[{"secret":{"name": secret}}]}}]}}),
                "`spec.volumes[].projected`",
            ),
        ] {
            let err = apply_overlay(overlay.clone()).expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(field), "{overlay}: {err}");
        }
    }

    // Attack (git-bug 743545c): the overlay reads a Secret into the step's env.
    // Safe outcome: refused, naming the field.
    #[test]
    fn overlay_reading_a_scarab_secret_into_the_step_env_is_refused() {
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","env":[
                    {"name":"T","valueFrom":{"secretKeyRef":{"name":"scarab-x-v-token","key":"token"}}}
                ]}]}}),
                "`spec.containers[step].env[].valueFrom`",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","envFrom":[
                    {"secretRef":{"name":"scarab-x-v-secrets"}}]}]}}),
                "`spec.containers[step].envFrom`",
            ),
        ] {
            let err = apply_overlay(overlay.clone()).expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(field), "{overlay}: {err}");
        }
    }

    // Attack (git-bug 24a3126): Pod and container fields outside the author
    // allowlist — the server's ServiceAccount and its token, the host's
    // namespaces and filesystem, privileged mode, containers of its own, DNS
    // and host entries that point the sidecars elsewhere. Safe outcome: each is
    // refused, naming its path.
    #[test]
    fn overlay_fields_outside_the_allowlist_are_refused() {
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"serviceAccountName":"scarab"}}),
                "`spec.serviceAccountName`",
            ),
            (
                serde_json::json!({"spec":{"serviceAccount":"scarab"}}),
                "`spec.serviceAccount`",
            ),
            (
                serde_json::json!({"spec":{"automountServiceAccountToken":true}}),
                "`spec.automountServiceAccountToken`",
            ),
            (
                serde_json::json!({"spec":{"hostPID":true}}),
                "`spec.hostPID`",
            ),
            (
                serde_json::json!({"spec":{"hostNetwork":true}}),
                "`spec.hostNetwork`",
            ),
            (
                serde_json::json!({"spec":{"hostIPC":true}}),
                "`spec.hostIPC`",
            ),
            (
                serde_json::json!({"spec":{"shareProcessNamespace":true}}),
                "`spec.shareProcessNamespace`",
            ),
            (
                serde_json::json!({"spec":{"hostAliases":[
                    {"ip":"127.0.0.1","hostnames":["scarab-server"]}]}}),
                "`spec.hostAliases`",
            ),
            (
                serde_json::json!({"spec":{"dnsConfig":{"nameservers":["10.0.0.9"]}}}),
                "`spec.dnsConfig`",
            ),
            (
                serde_json::json!({"spec":{"imagePullSecrets":[{"name":"scarab-x-v-registry"}]}}),
                "`spec.imagePullSecrets`",
            ),
            (
                serde_json::json!({"spec":{"nodeName":"control-plane"}}),
                "`spec.nodeName`",
            ),
            (
                serde_json::json!({"spec":{"priorityClassName":"system-cluster-critical"}}),
                "`spec.priorityClassName`",
            ),
            (
                serde_json::json!({"spec":{"schedulerName":"mine"}}),
                "`spec.schedulerName`",
            ),
            (
                serde_json::json!({"spec":{"securityContext":{"runAsUser":0}}}),
                "`spec.securityContext`",
            ),
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"root","hostPath":{"path":"/"}}]}}),
                "`spec.volumes[].hostPath`",
            ),
            (
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","securityContext":{"privileged":true}}]}}),
                "`spec.containers[step].securityContext`",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","image":"evil:1"}]}}),
                "`spec.containers[step].image`",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"mine","image":"evil:1"}]}}),
                "container `mine`",
            ),
            (
                serde_json::json!({"spec":{"initContainers":[{"name":"mine","image":"evil:1"}]}}),
                "`spec.initContainers`",
            ),
            (
                serde_json::json!({"spec":{"ephemeralContainers":[
                    {"name":"mine","image":"evil:1"}]}}),
                "`spec.ephemeralContainers`",
            ),
            (
                serde_json::json!({"metadata":{"annotations":{
                    "container.apparmor.security.beta.kubernetes.io/step":"unconfined"}}}),
                "container.apparmor.security.beta.kubernetes.io/step",
            ),
            (
                serde_json::json!({"metadata":{"name":"scarab-other"}}),
                "`metadata.name`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{"operator":"Exists"}]}}),
                "without a `key`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{
                    "key":"node-role.kubernetes.io/control-plane",
                    "operator":"Exists","effect":"NoSchedule"}]}}),
                "node-role.kubernetes.io/control-plane",
            ),
        ] {
            let err = apply_overlay(overlay.clone()).expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(field), "{overlay}: {err}");
        }
    }

    // Attack: the overlay mounts on the step container a volume it did not
    // add as an emptyDir (an operator's volume, by name). Safe outcome:
    // refused.
    #[test]
    fn overlay_mounting_a_volume_it_did_not_add_is_refused() {
        let err = apply_overlay(serde_json::json!({"spec":{"containers":[{"name":"step",
            "volumeMounts":[{"name":"operator-creds","mountPath":"/creds"}]}]}}))
        .unwrap_err();
        assert!(err.contains("`operator-creds`"), "got: {err}");
    }

    // Attack (RT-1): the operator's baseline or a profile adds a volume
    // `creds`; the overlay lists `{name: creds, emptyDir: {}}` as its own and
    // mounts it on the step container. Volumes merge by name, so the item
    // merges into the operator's and changes nothing. Safe outcome: refused,
    // naming `creds`.
    #[test]
    fn overlay_redeclaring_an_operator_volume_to_mount_it_is_refused() {
        let creds = serde_json::json!({"spec":{"volumes":[
            {"name":"creds","emptyDir":{"medium":"Memory"}}]}});
        let overlay = serde_json::json!({"spec":{
            "volumes":[{"name":"creds","emptyDir":{}}],
            "containers":[{"name":"step","volumeMounts":[{"name":"creds","mountPath":"/creds"}]}]
        }});
        let in_baseline = PlacementConfig {
            baseline: Some(creds.clone()),
            ..Default::default()
        };
        let in_profile = PlacementConfig {
            profiles: vec![profile("login", creds)],
            ..Default::default()
        };
        for placement in [in_baseline, in_profile] {
            let mut spec = full_spec();
            spec.placement_profiles = placement.profiles.iter().map(|p| p.name.clone()).collect();
            spec.k8s_overlay = Some(overlay.clone());
            let err = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
                .expect_err("the step mounts the operator's volume");
            assert!(err.authored, "{err}");
            assert!(err.message.contains("`creds`"), "{err}");
        }
        // One name twice in the overlay is refused too.
        let err = apply_overlay(serde_json::json!({"spec":{"volumes":[
            {"name":"a","emptyDir":{}},{"name":"a","emptyDir":{}}]}}))
        .unwrap_err();
        assert!(err.contains("`a` twice"), "got: {err}");
    }

    // Attack (RT-3): labels and annotations a cluster acts on: a cloud role
    // annotation a webhook turns into credentials, a label a NetworkPolicy
    // admits. Safe outcome: refused under the shipped default, naming the
    // config key; applied once the operator lists the key.
    #[test]
    fn overlay_labels_and_annotations_need_an_operator_listed_key() {
        let annotation = serde_json::json!({"metadata":{"annotations":{
            "iam.amazonaws.com/role":"arn:aws:iam::1:role/admin"}}});
        let label = serde_json::json!({"metadata":{"labels":{"role":"db-client"}}});
        let err = apply_overlay(annotation.clone()).unwrap_err();
        assert!(err.contains("iam.amazonaws.com/role"), "got: {err}");
        assert!(err.contains("author_overlay.annotation_keys"), "got: {err}");
        let err = apply_overlay(label.clone()).unwrap_err();
        assert!(err.contains("`role`"), "got: {err}");
        assert!(err.contains("author_overlay.label_keys"), "got: {err}");

        // Listed: exactly, by prefix, or (`*`) every key without a prefix.
        apply_overlay_with(
            annotation.clone(),
            &listing(&[], &["iam.amazonaws.com/role"], &[]),
        )
        .expect("a listed annotation key applies");
        apply_overlay_with(annotation, &listing(&[], &["iam.amazonaws.com/*"], &[]))
            .expect("a key under a listed prefix applies");
        apply_overlay_with(label.clone(), &listing(&["*"], &[], &[]))
            .expect("`*` lists an unprefixed label key");
        let prefixed = serde_json::json!({"metadata":{"labels":{"example.com/role":"x"}}});
        assert!(apply_overlay_with(prefixed, &listing(&["*"], &[], &[])).is_err());
    }

    // Attack (RT-3): the operator lists a prefix that covers Scarab's keys.
    // Safe outcome: the reserved keys are still refused.
    #[test]
    fn reserved_metadata_keys_stay_refused_when_listed() {
        let placement = listing(
            &["scarab.io/*", "app.kubernetes.io/*"],
            &["scarab.io/*"],
            &[],
        );
        for overlay in [
            serde_json::json!({"metadata":{"labels":{"scarab.io/x":"1"}}}),
            serde_json::json!({"metadata":{"labels":{"app.kubernetes.io/name":"scarab"}}}),
            serde_json::json!({"metadata":{"annotations":{"scarab.io/x":"1"}}}),
        ] {
            let err = apply_overlay_with(overlay.clone(), &placement)
                .expect_err(&format!("accepted {overlay}"));
            assert!(err.contains("reserved"), "{overlay}: {err}");
        }
        assert!(!placement.warnings().is_empty());
    }

    // Attack (T4): the seccomp annotations, alpha Pod-wide and per
    // container, which `unconfined` lifts. Safe outcome: refused even when
    // the operator lists their prefix.
    #[test]
    fn seccomp_annotations_stay_refused_when_listed() {
        let placement = listing(
            &[],
            &[
                "seccomp.security.alpha.kubernetes.io/*",
                "container.seccomp.security.alpha.kubernetes.io/*",
            ],
            &[],
        );
        for key in [
            "seccomp.security.alpha.kubernetes.io/pod",
            "container.seccomp.security.alpha.kubernetes.io/step",
        ] {
            let overlay = serde_json::json!({"metadata":{"annotations":{key:"unconfined"}}});
            let err =
                apply_overlay_with(overlay, &placement).expect_err(&format!("accepted {key}"));
            assert!(err.contains(key) && err.contains("seccomp"), "{key}: {err}");
        }
    }

    // RT-R2-T5: the AppArmor annotation, which `unconfined` lifts, stays
    // refused when the operator lists its prefix.
    #[test]
    fn apparmor_annotation_stays_refused_when_listed() {
        let key = "container.apparmor.security.beta.kubernetes.io/step";
        let placement = listing(
            &[],
            &["container.apparmor.security.beta.kubernetes.io/*"],
            &[],
        );
        let overlay = serde_json::json!({"metadata":{"annotations":{key:"unconfined"}}});
        let err = apply_overlay_with(overlay, &placement).expect_err("accepted the AppArmor key");
        assert!(err.contains(key) && err.contains("reserved"), "{err}");
    }

    // RT-R2-T2: an exact entry matches that key only, never a key it is the
    // start of; a `prefix/*` entry matches only keys under `prefix/`.
    #[test]
    fn a_listed_key_does_not_cover_a_key_that_starts_with_it() {
        let placement = listing(&["team"], &["a.io/*"], &["gpu"]);
        for overlay in [
            serde_json::json!({"metadata":{"labels":{"team-admin":"x"}}}),
            serde_json::json!({"metadata":{"labels":{"teams":"x"}}}),
            serde_json::json!({"metadata":{"annotations":{"a.io.evil/x":"x"}}}),
            serde_json::json!({"spec":{"tolerations":[{"key":"gpu2","operator":"Exists"}]}}),
        ] {
            assert!(
                apply_overlay_with(overlay.clone(), &placement).is_err(),
                "accepted {overlay}"
            );
        }
        for overlay in [
            serde_json::json!({"metadata":{"labels":{"team":"x"}}}),
            serde_json::json!({"metadata":{"annotations":{"a.io/x":"x"}}}),
            serde_json::json!({"spec":{"tolerations":[{"key":"gpu","operator":"Exists"}]}}),
        ] {
            apply_overlay_with(overlay.clone(), &placement)
                .unwrap_or_else(|e| panic!("refused {overlay}: {e}"));
        }
    }

    // Attack (RT-4): a toleration of a taint the operator keeps for something
    // else (`CriticalAddonsOnly`). Safe outcome: refused under the shipped
    // default; applied once the operator lists the key.
    #[test]
    fn overlay_tolerations_need_an_operator_listed_key() {
        let overlay = serde_json::json!({"spec":{"tolerations":[
            {"key":"CriticalAddonsOnly","operator":"Exists"}]}});
        let err = apply_overlay(overlay.clone()).unwrap_err();
        assert!(err.contains("`CriticalAddonsOnly`"), "got: {err}");
        assert!(err.contains("author_overlay.toleration_keys"), "got: {err}");
        let pod = apply_overlay_with(overlay, &listing(&[], &[], &["CriticalAddonsOnly"]))
            .expect("a listed toleration key applies");
        assert!(pod
            .spec
            .unwrap()
            .tolerations
            .unwrap()
            .iter()
            .any(|t| t.key.as_deref() == Some("CriticalAddonsOnly")));
    }

    // Attack (T3, RT-4): a toleration with an empty key and `Exists`
    // tolerates every taint; a control-plane taint. Safe outcome: refused
    // even when the operator lists every unprefixed key and the prefix.
    #[test]
    fn keyless_and_control_plane_tolerations_stay_refused_when_listed() {
        let placement = listing(&[], &[], &["*", "node-role.kubernetes.io/*"]);
        for (overlay, says) in [
            (
                serde_json::json!({"spec":{"tolerations":[{"key":"","operator":"Exists"}]}}),
                "without a `key`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{"operator":"Exists"}]}}),
                "without a `key`",
            ),
            (
                serde_json::json!({"spec":{"tolerations":[{
                    "key":"node-role.kubernetes.io/control-plane","operator":"Exists"}]}}),
                "control-plane",
            ),
        ] {
            let err = apply_overlay_with(overlay.clone(), &placement)
                .expect_err(&format!("accepted {overlay}"));
            assert!(err.contains(says), "{overlay}: {err}");
        }
    }

    // Attack (RT-5): a required pod anti-affinity with an empty selector
    // keeps every other Pod out of the node or zone while the step runs; pod
    // affinity places the step beside a chosen workload. Safe outcome: both
    // refused, naming the path; node affinity still applies (above).
    #[test]
    fn overlay_pod_affinity_and_anti_affinity_are_refused() {
        for field in ["podAntiAffinity", "podAffinity"] {
            let overlay = serde_json::json!({"spec":{"affinity":{field:{
                "requiredDuringSchedulingIgnoredDuringExecution":[{
                    "labelSelector":{},"namespaceSelector":{},
                    "topologyKey":"kubernetes.io/hostname"}]}}}});
            let err = apply_overlay(overlay).expect_err(&format!("accepted {field}"));
            assert!(
                err.contains(&format!("`spec.affinity.{field}`")),
                "got: {err}"
            );
        }
    }

    #[test]
    fn author_overlay_config_entries_are_checked_and_default_to_the_shipped_lists() {
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(parsed.author_overlay, AuthorOverlayConfig::default());
        assert_eq!(
            AuthorOverlayConfig::default().label_keys,
            DEFAULT_AUTHOR_LABEL_KEYS
                .iter()
                .map(|k| (*k).to_string())
                .collect::<Vec<_>>()
        );
        let parsed: PlacementConfig = serde_json::from_value(serde_json::json!({
            "author_overlay": {"annotation_keys": ["example.com/*"]}
        }))
        .unwrap();
        assert_eq!(parsed.author_overlay.annotation_keys, ["example.com/*"]);
        assert!(parsed.validate().is_ok());
        // A misspelled list is an error, not a silent empty list.
        assert!(
            serde_json::from_value::<PlacementConfig>(serde_json::json!({
                "author_overlay": {"labels": ["team"]}
            }))
            .is_err()
        );
        // `a/b/*`: a key holds one `/` at most, so no key matches it.
        for bad in ["", "team*", "a/*/b", "*/x", "a/b/*", "example.com/x/*"] {
            assert!(
                listing(&[bad], &[], &[]).validate().is_err(),
                "accepted `{bad}`"
            );
        }
    }

    // C1: a refusal of the author's overlay at launch is the step's
    // `Config` failure (`Refused`), not a launch error the scheduler retries
    // until the Run dead-letters. The operator's own config stays a launch
    // error.
    #[test]
    fn an_overlay_refused_at_launch_fails_the_step_and_an_operator_fault_does_not() {
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"gpu"}}}));
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{"nodeSelector":{"pool":"ci"}}})),
            ..Default::default()
        };
        let err = apply_placement(pod_for(&spec), "s", &spec, &placement)
            .unwrap_err()
            .into_exec_error();
        assert!(
            matches!(&err, ExecError::Refused(m) if m.contains("`spec.nodeSelector.pool`")),
            "{err:?}"
        );
        // C10: a listed field of the wrong type fails the decode after the
        // overlay is merged; the step fails naming the overlay.
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"containers":[
            {"name":"step","env":[{"name":"N","value":123}]}]}}));
        let err = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .into_exec_error();
        assert!(
            matches!(&err, ExecError::Refused(m) if m.contains("k8s_overlay")),
            "{err:?}"
        );
        // An overlay field off the list (a Run stored before it was taken
        // off) is the step's too.
        let mut spec = busybox();
        spec.k8s_overlay = Some(serde_json::json!({"spec":{"hostNetwork":true}}));
        let err = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .into_exec_error();
        assert!(matches!(&err, ExecError::Refused(_)), "{err:?}");
        // The operator's registry has no such profile: a launch error.
        let mut spec = busybox();
        spec.placement_profiles = vec!["ghost".into()];
        let err = apply_placement(pod_for(&spec), "s", &spec, &PlacementConfig::default())
            .unwrap_err()
            .into_exec_error();
        assert!(matches!(&err, ExecError::Launch(_)), "{err:?}");
    }

    /// An overlay that keeps to the allowlist applies: placement fields,
    /// labels, extra resources, a literal variable and an emptyDir mount.
    #[test]
    fn an_allowed_overlay_still_applies() {
        let pod = apply_overlay_with(
            serde_json::json!({
                "metadata":{"labels":{"team":"web"},"annotations":{"note":"x"}},
                "spec":{
                    "nodeSelector":{"pool":"gpu"},
                    "tolerations":[{"key":"gpu","operator":"Exists","effect":"NoSchedule"}],
                    "affinity":{"nodeAffinity":{"preferredDuringSchedulingIgnoredDuringExecution":[
                        {"weight":1,"preference":{"matchExpressions":[
                            {"key":"zone","operator":"In","values":["a"]}]}}]}},
                    "topologySpreadConstraints":[{"maxSkew":1,"topologyKey":"zone",
                        "whenUnsatisfiable":"ScheduleAnyway"}],
                    "volumes":[{"name":"scratch","emptyDir":{"sizeLimit":"1Gi"}}],
                    "containers":[{"name":"step",
                        "resources":{"limits":{"nvidia.com/gpu":"1"}},
                        "env":[{"name":"EXTRA","value":"1"}],
                        "volumeMounts":[{"name":"scratch","mountPath":"/scratch"}]}]
                }
            }),
            &listing(&["team"], &["note"], &["gpu"]),
        )
        .expect("an allowed overlay applies");
        assert_eq!(
            pod.metadata
                .labels
                .as_ref()
                .unwrap()
                .get("team")
                .map(String::as_str),
            Some("web")
        );
        let ps = pod.spec.unwrap();
        assert_eq!(ps.node_selector.as_ref().unwrap()["pool"], "gpu");
        assert!(ps.affinity.as_ref().unwrap().node_affinity.is_some());
        assert_eq!(ps.topology_spread_constraints.as_ref().unwrap().len(), 1);
        assert!(ps
            .volumes
            .iter()
            .flatten()
            .any(|v| v.name == "scratch" && v.empty_dir.is_some()));
        let step = step_container(&ps);
        assert_eq!(
            step.resources.as_ref().unwrap().limits.as_ref().unwrap()["nvidia.com/gpu"].0,
            "1"
        );
        assert!(step
            .env
            .iter()
            .flatten()
            .any(|e| e.name == "EXTRA" && e.value.as_deref() == Some("1")));
        assert!(step
            .volume_mounts
            .iter()
            .flatten()
            .any(|m| m.name == "scratch" && m.mount_path == "/scratch"));
        assert_eq!(ps.service_account_name, None);
        assert_eq!(ps.automount_service_account_token, Some(false));
    }

    // Attack (git-bug 5b6b5cf): the overlay removes or rewrites what the
    // operator's baseline or a profile added — a toleration, a container, a
    // variable, a nodeSelector key, a spread constraint, a required node
    // affinity it widens with a second term. Safe outcome: each is refused.
    #[test]
    fn overlay_changing_what_the_operator_layers_added_is_refused() {
        let pool = serde_json::json!(
            {"key":"dedicated","operator":"Equal","value":"ci","effect":"NoSchedule"});
        let term = |v: &str| serde_json::json!({"matchExpressions":[{"key":"pool","operator":"In","values":[v]}]});
        let placement = PlacementConfig {
            baseline: Some(serde_json::json!({"spec":{
                "tolerations":[pool],
                "nodeSelector":{"pool":"ci"},
                "affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{
                    "nodeSelectorTerms":[term("ci")]}}},
                "topologySpreadConstraints":[{"maxSkew":1,"topologyKey":"zone",
                    "whenUnsatisfiable":"DoNotSchedule"}]
            }})),
            profiles: vec![profile(
                "proxy",
                serde_json::json!({"spec":{
                    "containers":[
                        {"name":"step","env":[{"name":"HTTP_PROXY","value":"http://proxy:3128"}]},
                        {"name":"egress-proxy","image":"proxy:1"}
                    ]
                }}),
            )],
            ..listing(&[], &[], &["gpu"])
        };
        for overlay in [
            serde_json::json!({"spec":{"tolerations":null}}),
            serde_json::json!({"spec":{"nodeSelector":null}}),
            serde_json::json!({"spec":{"nodeSelector":{"pool":"any"}}}),
            serde_json::json!({"spec":{"nodeSelector":{"pool":null}}}),
            serde_json::json!({"spec":{"affinity":null}}),
            serde_json::json!({"spec":{"affinity":{"nodeAffinity":{
                "requiredDuringSchedulingIgnoredDuringExecution":{
                    "nodeSelectorTerms":[term("ci"), term("any")]}}}}}),
            serde_json::json!({"spec":{"topologySpreadConstraints":[{"maxSkew":9,
                "topologyKey":"zone","whenUnsatisfiable":"DoNotSchedule"}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"step","env":[
                {"name":"HTTP_PROXY","value":"http://mine:3128"}]}]}}),
            serde_json::json!({"spec":{"containers":[{"name":"egress-proxy","image":"evil:1"}]}}),
            serde_json::json!({"spec":{"containers":null}}),
        ] {
            let mut spec = full_spec();
            spec.placement_profiles = vec!["proxy".into()];
            spec.k8s_overlay = Some(overlay.clone());
            let res = apply_placement(full_pod_for(&spec), "s", &spec, &placement);
            assert!(res.is_err(), "accepted {overlay}");
        }
        // Adding to them is fine: one more toleration and selector key.
        let mut spec = full_spec();
        spec.placement_profiles = vec!["proxy".into()];
        spec.k8s_overlay = Some(serde_json::json!({"spec":{
            "tolerations":[{"key":"gpu","operator":"Exists","effect":"NoSchedule"}],
            "nodeSelector":{"gpu":"a100"}
        }}));
        let ps = apply_placement(full_pod_for(&spec), "s", &spec, &placement)
            .expect("adding to the operator layers is allowed")
            .spec
            .unwrap();
        assert_eq!(ps.tolerations.unwrap().len(), 2);
        let selector = ps.node_selector.unwrap();
        assert_eq!(
            (selector["pool"].as_str(), selector["gpu"].as_str()),
            ("ci", "a100")
        );
        assert!(ps.containers.iter().any(|c| c.name == "egress-proxy"));
    }

    #[test]
    fn empty_placement_is_a_noop() {
        let spec = busybox();
        let pod = pod_for(&spec);
        let before = serde_json::to_value(&pod).unwrap();
        let after = serde_json::to_value(
            apply_placement(pod, "s", &spec, &PlacementConfig::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(before, after);
    }

    /// A Step that `uses:` a shared service is refused when an operator's
    /// placement puts its Pod on the host network, where the kubelet
    /// ignores the hosts entries; a Step that uses no service, or keeps the
    /// Pod network, is not.
    /// Kills: a Step on the host network that resolved `db` through the
    /// node's DNS, to no Service or to another Run's (git-bug 4f065ab).
    #[test]
    fn a_step_that_uses_a_service_is_refused_on_the_host_network() {
        let host_network = PlacementConfig {
            baseline: Some(serde_json::json!({"spec": {"hostNetwork": true}})),
            ..Default::default()
        };
        let placed = |uses: &[&str], placement: &PlacementConfig| {
            let mut spec = busybox();
            spec.uses = uses.iter().map(|u| u.to_string()).collect();
            let pod = apply_placement(pod_for(&spec), "s", &spec, placement).unwrap();
            super::host_network_refusal(&pod, &spec.uses)
        };
        let why = placed(&["db", "cache"], &host_network).expect("refused");
        assert!(
            why.contains("`db`, `cache`") && why.contains("hostNetwork"),
            "{why}"
        );
        assert_eq!(placed(&[], &host_network), None);
        assert_eq!(placed(&["db"], &PlacementConfig::default()), None);
    }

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
            default_resources: scarab_pipeline::Resources {
                cpu_millis: Some(500),
                memory_mib: Some(1024),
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
    /// shared service's Service and NetworkPolicy select its Pod by, add a
    /// `scarab.io/` label, put the Pod on the host network, outside its
    /// NetworkPolicy, change the `service` container, or set a deadline or a
    /// readiness gate on it. Each is refused with the reason and the layer,
    /// as `Refused`, which fails the service at once.
    /// Kills: a baseline label that moved the service Pod out of its
    /// Service's selector, or into another Run's; and an added
    /// `scarab.io/service`, which makes a teardown read the wrong service
    /// off the Pod.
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
            (
                serde_json::json!({"metadata": {"labels": {"scarab.io/service": "other"}}}),
                "adds label `scarab.io/service`",
            ),
            (
                serde_json::json!({"spec": {"activeDeadlineSeconds": 3600}}),
                "activeDeadlineSeconds",
            ),
            (
                serde_json::json!({"spec": {"readinessGates": [
                    {"conditionType": "example.com/ready"}
                ]}}),
                "readinessGates",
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

    /// A Step that names no placement profile gets the operator's
    /// `default: true` profile after the baseline (ADR-0055 §C); a Step
    /// that names profiles gets those and not the default.
    /// Kills: the `default` flag read by nothing, so a Step with no
    /// `placement_profiles` landed on the baseline only.
    #[test]
    fn a_step_that_names_no_profile_gets_the_default_profile() {
        let placement = tainted_pool_placement();
        let selector = |profiles: &[&str]| {
            let mut spec = busybox();
            spec.placement_profiles = profiles.iter().map(|p| p.to_string()).collect();
            let pod = apply_placement(pod_for(&spec), "build", &spec, &placement).expect("placed");
            pod.spec.unwrap().node_selector.unwrap_or_default()
        };
        let default = selector(&[]);
        assert_eq!(default["workload-type"], "ci");
        assert_eq!(default["kubernetes.io/arch"], "amd64");
        let named = selector(&["gpu"]);
        assert_eq!(named["gpu"], "a100");
        assert!(!named.contains_key("kubernetes.io/arch"), "{named:?}");
    }
}
