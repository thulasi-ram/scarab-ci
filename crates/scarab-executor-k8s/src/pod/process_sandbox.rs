//! A `rootless-buildkit` Step's Pod for BuildKit's process sandbox (git-bug
//! dfa1b5f): what the launch adds to the Pod [`build_pod`] made (on unless
//! the operator turned it off), the checks that refuse a Pod made for it that
//! Kubernetes would run without it or refuses, and the words every such
//! refusal ends with ([`cannot_run`]).
//!
//! [`build_pod`]: super::build_pod

#[cfg(test)]
mod tests;

use super::{env_var, sandbox_security_context};
use crate::names::{made_for_process_sandbox, ANNOTATION_BUILDKIT_SUBID, STEP_CONTAINER};
use k8s_openapi::api::core::v1::{
    DownwardAPIVolumeFile, DownwardAPIVolumeSource, ObjectFieldSelector, Pod, Volume, VolumeMount,
};
use scarab_engine::StepSpec;

/// The volume holding a `rootless-buildkit` Step's subordinate id file
/// ([`with_buildkit_process_sandbox`]).
const BUILDKIT_SUBID_VOLUME: &str = "scarab-buildkit-subid";

/// The file in [`BUILDKIT_SUBID_VOLUME`].
const BUILDKIT_SUBID_FILE: &str = "subid";

/// The subordinate ids of the build user (uid 1000 in `moby/buildkit:rootless`)
/// in a Pod with `hostUsers: false`, for both `/etc/subuid` and `/etc/subgid`.
/// The kubelet maps 65536 ids into such a Pod, 0 to 65535. rootlesskit maps
/// uid 1000 to root in BuildKit's user namespace and these two ranges to the
/// rest, in order: Pod ids 1 to 999 become BuildKit's 1 to 999, and Pod ids
/// 1001 to 65535 become BuildKit's 1000 to 65534. So every id a base image
/// commonly uses, 65532 (`nonroot`) and 65534 (`nobody`) included, has a
/// mapping; only 65535 has none. Pod root (0) is not mapped.
///
/// Measured on EKS 1.35 (git-bug dfa1b5f): the image's own `user:100000:65536`
/// lies outside the Pod's ids and newuidmap refuses it; the one range
/// `user:1001:64535` left 64536 to 65535 unmapped, and a `COPY
/// --chown=65534` failed with `lchown: invalid argument`; these two ranges
/// build, and a chown to 65532 and 65534 works. The lines name the user by
/// uid, so an image whose uid 1000 has another name still matches. In a Pod
/// in the node's user namespace these ranges would be node ids, the system
/// accounts 1 to 999 included, which is why [`process_sandbox_refusal`]
/// refuses such a Pod before and after it is created.
///
/// Every line ends in a newline, the last one included: shadow 4.20
/// (`moby/buildkit:v0.35.2-rootless`) refuses a subid file whose last line
/// does not ("Non-text file."), and rootlesskit then cannot map the ids.
pub(crate) const BUILDKIT_SUBID: &str = "1000:1:999\n1000:1001:64535\n";

/// A `rootless-buildkit` Step's Pod with BuildKit's process sandbox when `on`
/// (the default), or as before it when the operator turned it off with
/// `SCARAB_BUILDKIT_PROCESS_SANDBOX=off` (git-bug dfa1b5f). Any other Pod is
/// returned as it is. Applied to the Pod [`build_pod`](super::build_pod) made, before the operator's placement
/// is merged.
///
/// With the process sandbox each Dockerfile `RUN` gets its own PID namespace
/// and `/proc`, so it cannot see buildctl, rootlesskit or buildkitd. BuildKit
/// mounts that `/proc` itself, which needs:
/// - `hostUsers: false` on the Pod: every container of the Pod runs in a user
///   namespace of its own, so its uid 0 is not the node's;
/// - `procMount: Unmasked` on the step container only. The helper containers
///   (the workspace fetcher and drain, the results sidecar, services) keep
///   their own security contexts;
/// - `/etc/subuid` and `/etc/subgid` inside the Pod's ids
///   ([`BUILDKIT_SUBID`]). The file comes from a Pod annotation through a
///   downward API volume, mounted read-only over both paths: no ConfigMap, so
///   no object to create, own or delete, and no RBAC beyond creating the Pod.
///   The build image runs as uid 1000 and cannot write `/etc`.
///
/// seccomp and AppArmor stay unconfined and `allowPrivilegeEscalation` stays
/// on, as [`sandbox_security_context`] sets them: rootlesskit cannot start
/// under the runtime's default seccomp profile, and newuidmap is setuid.
///
/// Either way the step container gets
/// [`scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV`], `true` or `false`, so
/// the build library knows which Pod it is in; a stored entry of that name is
/// replaced.
///
/// An author's `k8s_overlay` may still add an emptyDir mounted at `/etc`,
/// as it could before this change. The subid mounts are at deeper paths,
/// and the runtime mounts a deeper path after its parent, so they stay on
/// top. The emptyDir hides the image's own `/etc` (its `/etc/passwd`
/// included), which breaks the author's build and gains them nothing.
/// Left as it was.
pub(crate) fn with_buildkit_process_sandbox(mut pod: Pod, spec: &StepSpec, on: bool) -> Pod {
    // Each sandbox decides for itself: a second one must say whether its
    // Pod gets this.
    match spec.sandbox.as_ref().map(|s| s.sandbox) {
        Some(scarab_pipeline::Sandbox::RootlessBuildkit) => {}
        None => return pod,
    }
    if on {
        pod.metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(
                ANNOTATION_BUILDKIT_SUBID.to_string(),
                BUILDKIT_SUBID.to_string(),
            );
    }
    if let Some(ps) = pod.spec.as_mut() {
        if on {
            ps.host_users = Some(false);
            ps.volumes.get_or_insert_with(Vec::new).push(Volume {
                name: BUILDKIT_SUBID_VOLUME.to_string(),
                downward_api: Some(DownwardAPIVolumeSource {
                    items: Some(vec![DownwardAPIVolumeFile {
                        path: BUILDKIT_SUBID_FILE.to_string(),
                        field_ref: Some(ObjectFieldSelector {
                            field_path: format!(
                                "metadata.annotations['{ANNOTATION_BUILDKIT_SUBID}']"
                            ),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
        if let Some(step) = ps.containers.iter_mut().find(|c| c.name == STEP_CONTAINER) {
            let env = step.env.get_or_insert_with(Vec::new);
            env.retain(|e| e.name != scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV);
            env.push(env_var(
                scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV,
                if on { "true" } else { "false" },
            ));
            if on {
                step.security_context
                    .get_or_insert_with(sandbox_security_context)
                    .proc_mount = Some("Unmasked".to_string());
                let mounts = step.volume_mounts.get_or_insert_with(Vec::new);
                for path in ["/etc/subuid", "/etc/subgid"] {
                    mounts.push(VolumeMount {
                        name: BUILDKIT_SUBID_VOLUME.to_string(),
                        mount_path: path.to_string(),
                        sub_path: Some(BUILDKIT_SUBID_FILE.to_string()),
                        read_only: Some(true),
                        ..Default::default()
                    });
                }
            }
        }
    }
    pod
}

/// Where the launch checks a Pod it may refuse ([`process_sandbox_refusal`],
/// [`credentials_need_process_sandbox`], [`cluster_token_refusal`]).
///
/// [`cluster_token_refusal`]: crate::overlay::cluster_role::cluster_token_refusal
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxCheck {
    /// The Pod after the operator's placement, before anything is sent.
    Placed,
    /// The Pod a server-side dry-run create answered: what the API server
    /// would store. Nothing is stored yet.
    DryRun,
    /// The Pod the API server stored, by this launch or an earlier one.
    Stored,
}

/// Why `pod` may not run, when Scarab made it for BuildKit's process sandbox
/// (git-bug dfa1b5f) but it lacks what that needs or carries what Kubernetes
/// does not run with it. `None` for any other Pod.
///
/// A Pod is made for the sandbox when it carries the reserved
/// [`ANNOTATION_BUILDKIT_SUBID`] or the downward API volume that puts
/// [`BUILDKIT_SUBID`] over `/etc/subuid`. Neither an author's `k8s_overlay`
/// (it may add only emptyDir volumes, and no `scarab.io/` annotation) nor an
/// env value can make an ordinary step's Pod one. The hazard is that subid
/// mount in a Pod that is not in a user namespace of its own: the setuid
/// newuidmap would map node uids 1 to 999 and 1001 to 65535 (every id but
/// root and the build user) into BuildKit.
///
/// Refused:
/// - no `hostUsers: false` on the Pod, or no `procMount: Unmasked` on the
///   build container. With `UserNamespacesSupport` or `ProcMountType` off
///   the API server drops those fields and stores the Pod anyway; an
///   operator's placement can set `hostUsers: true` or another `procMount`;
/// - `hostNetwork`, `hostPID` or `hostIPC`, or `volumeDevices` (a raw block
///   volume) on any container, which Kubernetes does not allow with
///   `hostUsers: false`: from the placement, the create would fail with a
///   launch error the scheduler retries until the Run dead-letters.
///
/// `at` words the reason for where the launch found it: before the create
/// ([`SandboxCheck::Placed`], [`SandboxCheck::DryRun`]) no Pod was created;
/// after it ([`SandboxCheck::Stored`]) the caller deletes the Pod.
pub(crate) fn process_sandbox_refusal(pod: &Pod, at: SandboxCheck) -> Option<String> {
    if !made_for_process_sandbox(pod) && !has_subid_volume(pod) {
        return None;
    }
    let spec = pod.spec.as_ref()?;
    let mut faults = Vec::new();
    if spec.host_users != Some(false) {
        faults.push("without `hostUsers: false` on the Pod");
    }
    let proc_mount = spec
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .and_then(|c| c.security_context.as_ref())
        .and_then(|sc| sc.proc_mount.as_deref());
    if proc_mount != Some("Unmasked") {
        faults.push("without `procMount: Unmasked` on the build container");
    }
    for (set, field) in [
        (spec.host_network, "with `hostNetwork: true`"),
        (spec.host_pid, "with `hostPID: true`"),
        (spec.host_ipc, "with `hostIPC: true`"),
    ] {
        if set == Some(true) {
            faults.push(field);
        }
    }
    if spec
        .containers
        .iter()
        .chain(spec.init_containers.iter().flatten())
        .any(|c| c.volume_devices.as_ref().is_some_and(|d| !d.is_empty()))
        || spec
            .ephemeral_containers
            .iter()
            .flatten()
            .any(|c| c.volume_devices.as_ref().is_some_and(|d| !d.is_empty()))
    {
        faults.push("with `volumeDevices` on a container");
    }
    if faults.is_empty() {
        return None;
    }
    let faults = faults.join(" and ");
    Some(match at {
        SandboxCheck::Placed => format!(
            "the build step's Pod is made for BuildKit's process sandbox, but the operator's \
             placement (the baseline or a placement profile) leaves it {faults}. BuildKit's \
             process sandbox needs the Pod in a user namespace of its own, which Kubernetes \
             does not run with a host network, PID or IPC namespace or a raw block volume. \
             No Pod was created. Change the placement, or {SANDBOX_OFF}"
        ),
        SandboxCheck::DryRun => format!(
            "the build step's Pod is made for BuildKit's process sandbox, but Kubernetes \
             would store it {faults}: {FIELD_DROPPED}. No Pod was created. {}",
            cannot_run()
        ),
        SandboxCheck::Stored => format!(
            "the build step's Pod was made for BuildKit's process sandbox, but Kubernetes \
             stored it {faults}: {FIELD_DROPPED}. The Pod was deleted, as it would run \
             BuildKit in the node's user namespace. {}",
            cannot_run()
        ),
    })
}

/// Why the API server dropped a field of a Pod made for the sandbox.
const FIELD_DROPPED: &str = "the API server does not support user namespaces for Pods (the \
                             `UserNamespacesSupport` or `ProcMountType` feature gate is off), or \
                             an admission webhook changed the field";

/// What a cluster needs to run BuildKit's process sandbox.
pub(crate) const SANDBOX_NEEDS: &str = "it needs user namespaces for Pods: Kubernetes 1.33 or \
     later (1.30 to 1.32 with the `UserNamespacesSupport` and `ProcMountType` feature gates on), \
     containerd 2.0 or later with runc 1.2 or later, and Linux 6.3 or later on the nodes";

/// The setting that builds without the sandbox, as an operator sets it.
pub(crate) const SANDBOX_OFF: &str = "set the Scarab chart value \
     `scarab.build.processSandbox: \"off\"` (`SCARAB_BUILDKIT_PROCESS_SANDBOX=off` on the \
     server) to build without it";

/// The words a build step's failure ends with when the cluster cannot run
/// BuildKit's process sandbox (git-bug dfa1b5f): what it needs, and the
/// setting that builds without it.
pub(crate) fn cannot_run() -> String {
    format!("This cluster cannot run BuildKit's process sandbox ({SANDBOX_NEEDS}); {SANDBOX_OFF}")
}

/// Why the API server refused to create `pod`, a Pod made for BuildKit's
/// process sandbox, when its refusal names the sandbox's fields: a 4xx
/// `Status` (not a 409, which is a create race) whose message names
/// `hostUsers`, `procMount` or user namespaces. Kubernetes 1.30 to 1.32 with
/// `ProcMountType` on and `UserNamespacesSupport` off is one: it drops
/// `hostUsers: false` and then refuses `procMount: Unmasked`, which needs
/// it. The step fails without a retry, as the same Pod is refused again.
///
/// A Pod Security refusal (`violates PodSecurity`) is left to the launch's
/// other readings: it names `procMount` under `baseline` and `restricted`,
/// but it names seccomp too, which the setting does not change.
/// `None` for any other Pod or error.
pub(crate) fn api_refusal(pod: &Pod, err: &kube::Error) -> Option<String> {
    let kube::Error::Api(ae) = err else {
        return None;
    };
    if !made_for_process_sandbox(pod) || !(400..500).contains(&ae.code) || ae.code == 409 {
        return None;
    }
    let message = ae.message.to_ascii_lowercase();
    if message.contains("podsecurity") {
        return None;
    }
    ["hostusers", "procmount", "user namespace", "usernamespace"]
        .iter()
        .any(|k| message.contains(k))
        .then(|| {
            format!(
                "the API server refused the build step's Pod, made for BuildKit's process \
                 sandbox: {}. No Pod was created. {}",
                crate::admission::capped_admission_message(&ae.message),
                cannot_run()
            )
        })
}

/// Why `pod`, the Pod of a step with `spec`, may not be given the credentials
/// this launch holds for the step (git-bug 3cd6b6d): its secrets, its forge
/// token, its cloud identity credentials. It is a build step's Pod made
/// without BuildKit's process sandbox, so a Dockerfile `RUN` shares a PID
/// namespace with buildkitd, which can read every file of the step, and only
/// the kernel's capability rule keeps the `RUN` from reading them through
/// `/proc`. `None` when the launch holds none of them, as for the secrets of
/// a fork pull request's Run. The message names what the step was to get,
/// never a value.
///
/// Asked of the Pod, not of the server's setting: a re-drive can find a Pod
/// made under another setting. `sandbox_on`, the setting, only picks the
/// advice. A Pod made for the sandbox that lost what the sandbox needs is
/// [`process_sandbox_refusal`]'s to refuse.
///
/// The registry credential is not on the list, on purpose. Before the process
/// sandbox existed (0.11.1), a library an org trusts with it could build and
/// push in one step, and with the sandbox off such a library still works. So
/// with the sandbox off a Dockerfile `RUN` in that step can reach the
/// registry credential through `/proc`. Scarab's build library gives it only
/// to its push step, which runs no Dockerfile.
pub(crate) fn credentials_need_process_sandbox(
    pod: &Pod,
    spec: &StepSpec,
    sandbox_on: bool,
    at: SandboxCheck,
) -> Option<String> {
    let mut held: Vec<String> = Vec::new();
    held.extend(
        spec.resolved_secrets
            .0
            .iter()
            .map(|(name, _)| format!("the secret `{name}`")),
    );
    if spec
        .forge_token
        .as_ref()
        .is_some_and(|f| f.credential.is_some())
    {
        held.push("a forge token (`forge_token`)".to_string());
    }
    held.extend(
        spec.admitted_identities
            .iter()
            .map(|a| format!("a credential for the cloud identity `{}`", a.name)),
    );
    if held.is_empty() || !made_without_process_sandbox(pod, spec) {
        return None;
    }
    let (made, outcome) = match at {
        SandboxCheck::Stored => (
            "the Pod found for it was made without",
            "The Pod was deleted",
        ),
        SandboxCheck::Placed | SandboxCheck::DryRun => {
            ("its Pod would be made without", "No Pod was created")
        }
    };
    let advice = if sandbox_on {
        "The process sandbox is on now, so run the step again: Scarab makes its new Pod with it"
    } else {
        "BuildKit's process sandbox is off on this server: set the Scarab chart value \
         `scarab.build.processSandbox: \"on\"` (`SCARAB_BUILDKIT_PROCESS_SANDBOX=on` on the \
         server), or build without them"
    };
    Some(format!(
        "this build step asks for {}, and {made} BuildKit's process sandbox: a Dockerfile RUN in \
         it shares a process namespace with buildkitd, which can read every file of the step. \
         {outcome}. {advice}",
        held.join(", ")
    ))
}

/// Whether `pod`, the Pod of a step with `spec`, is a build step's Pod made
/// without BuildKit's process sandbox: neither the subid annotation nor the
/// subid volume. Such a Pod was made while the setting was off, or by a
/// replica of an earlier version during an upgrade; a launch with the
/// setting on finds it when it adopts.
pub(crate) fn made_without_process_sandbox(pod: &Pod, spec: &StepSpec) -> bool {
    let rootless_buildkit = matches!(
        spec.sandbox.as_ref().map(|s| s.sandbox),
        Some(scarab_pipeline::Sandbox::RootlessBuildkit)
    );
    rootless_buildkit && !made_for_process_sandbox(pod) && !has_subid_volume(pod)
}

/// Whether `pod` has the downward API volume [`with_buildkit_process_sandbox`]
/// adds. An author's overlay may add only emptyDir volumes, so one of the
/// same name it adds does not count.
fn has_subid_volume(pod: &Pod) -> bool {
    pod.spec
        .as_ref()
        .and_then(|s| s.volumes.as_ref())
        .into_iter()
        .flatten()
        .any(|v| v.name == BUILDKIT_SUBID_VOLUME && v.downward_api.is_some())
}
