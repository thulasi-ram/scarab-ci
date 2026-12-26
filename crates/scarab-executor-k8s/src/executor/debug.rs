//! Debug Pods: a copy of a step's Pod a person can attach to.

use super::K8sExecutor;
use crate::admission::admission_policy_refusal;
use crate::executor::attach::AttachIo;
use crate::names::{sanitize_label, STEP_CONTAINER};
use crate::pod::pass_through_k8s_expansion;
use crate::pod::workspace::{
    workspace_fetch_container, workspace_token_volume, FetchInputs, WORKSPACE_GID,
    WORKSPACE_MOUNT_PATH, WORKSPACE_VOLUME,
};
use crate::resources::step_container_resources;
use async_trait::async_trait;
use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, Pod, PodSpec, ResourceRequirements, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, PostParams};
use scarab_engine::{ExecError, StepRun};

/// A created debug pod — an ephemeral shell reproduction of a finished step.
pub struct DebugPod {
    pub name: String,
}

/// Reproduces a *finished* step in a fresh ephemeral Pod — its image, its output
/// workspace snapshot re-materialized at `/workspace` — running `sleep` so an
/// operator can shell in. The debug Pod carries no hardened baseline (it runs as
/// the image's own user, so any image can boot) and is not governed; it's a
/// throwaway. `resources` is the step's own `resources`; the shell gets them
/// the way the step container does, falling back per axis to the operator's
/// `default_resources` (git-bug e8b5967). Placement layers (baseline, profiles,
/// `k8s_overlay`) are not applied, so resources a layer set on the step Pod
/// are not carried over. Backends that can't reproduce return
/// [`ExecError::Unavailable`].
#[async_trait]
pub trait DebugLauncher: Send + Sync {
    async fn launch_debug(
        &self,
        step: &StepRun,
        image: &str,
        resources: &scarab_pipeline::Resources,
        snapshot_root: Option<&str>,
        ttl_secs: u64,
        org: Option<&str>,
    ) -> Result<DebugPod, ExecError>;
    async fn attach_debug(&self, pod: &str) -> Result<AttachIo, ExecError>;
    async fn teardown_debug(&self, pod: &str) -> Result<(), ExecError>;
}

#[async_trait]
impl DebugLauncher for K8sExecutor {
    async fn launch_debug(
        &self,
        step: &StepRun,
        image: &str,
        resources: &scarab_pipeline::Resources,
        snapshot_root: Option<&str>,
        ttl_secs: u64,
        org: Option<&str>,
    ) -> Result<DebugPod, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client, &self.namespace);
        let name = Self::debug_pod_name(step);

        let ws_mount = VolumeMount {
            name: WORKSPACE_VOLUME.to_string(),
            mount_path: WORKSPACE_MOUNT_PATH.to_string(),
            ..Default::default()
        };
        // The debug Pod's feed goes through the SAME fetcher as a real Step's
        // (ADR-0061 s3-feed). It used to carry a copy-pasted control-plane feed —
        // its own `cas.materialize` into a tempdir, its own `pack_dir`, its own
        // `tar -xf -` over exec, its own `chmod -R g+rwX` — which is git-bug
        // 64897db: two implementations of one contract, only one of them tested,
        // free to drift on merge order and on the ownership fix-up. There is now
        // one.
        let mut init_containers: Vec<Container> = Vec::new();
        let mut volumes: Vec<Volume> = vec![Volume {
            name: WORKSPACE_VOLUME.to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        }];
        if let Some(root) = snapshot_root {
            // No workspace service ⇒ no way to re-materialise the snapshot, and
            // no fallback (see `workspace_feed_is_satisfiable`). Reporting
            // `Unavailable` is what the old code did when the CAS was unwired; the
            // reason has moved, the verdict has not.
            let fetch = self
                .workspace_fetch
                .as_ref()
                .ok_or(ExecError::Unavailable)?;
            let roots = vec![root.to_string()];
            init_containers.push(workspace_fetch_container(
                &name,
                fetch,
                FetchInputs {
                    roots: &roots,
                    ..Default::default()
                },
                &ws_mount,
                // A debug Pod has no per-step timeout; the operator default
                // sizes its fetch retry window like a timeout-less step's.
                self.default_step_timeout_secs,
            ));
            volumes.push(workspace_token_volume(&name));
        }
        let mut pod = build_debug_pod(
            &name,
            &self.namespace,
            step,
            image,
            step_container_resources(resources, &self.placement),
            ttl_secs,
            init_containers,
            volumes,
        );
        // The shell reaches what the step reached, no more.
        self.placement.mark_node_metadata(&mut pod, org);
        pods.create(&PostParams::default(), &pod)
            .await
            .map_err(|e| {
                admission_policy_refusal(&e)
                    .unwrap_or_else(|| ExecError::Other(format!("create debug pod: {e}")))
            })?;

        // The token Secret must exist before the kubelet mounts it, but the Pod
        // must exist before the Secret can be owner-referenced to it — the same
        // create-then-provision order every other per-Pod credential uses, and the
        // reason a FailedMount here resolves itself on the kubelet's retry rather
        // than wedging.
        if let (Some(root), Some(fetch)) = (snapshot_root, self.workspace_fetch.as_ref()) {
            let created = pods
                .get_opt(&name)
                .await
                .map_err(|e| ExecError::Other(e.to_string()))?;
            self.put_workspace_token_secret(
                &name,
                created.as_ref(),
                self.mint_debug_workspace_token(fetch, step, root, ttl_secs),
            )
            .await?;
        }

        // Wait for the shell container to be running before we let a client
        // attach. The fetcher is an ordinary init container, so the kubelet will
        // not start this until the workspace is provisioned — the wait that used
        // to be a marker file is now just the container ordering.
        self.wait_container(&pods, &name, STEP_CONTAINER, false, 90)
            .await?;
        Ok(DebugPod { name })
    }

    async fn attach_debug(&self, pod: &str) -> Result<AttachIo, ExecError> {
        self.attach_pod(pod).await
    }

    async fn teardown_debug(&self, pod: &str) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client, &self.namespace);
        pods.delete(pod, &DeleteParams::default().grace_period(0))
            .await
            .map_err(|e| ExecError::Other(format!("delete debug pod {pod}: {e}")))?;
        Ok(())
    }
}

/// The debug Pod (see [`DebugLauncher`]): `image` running `sleep ttl_secs` at
/// `/workspace` with `shell_resources` (see [`step_container_resources`]), fed
/// by `init_containers` (the workspace fetcher, when there is a snapshot to
/// re-materialise) over `volumes`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_debug_pod(
    name: &str,
    namespace: &str,
    step: &StepRun,
    image: &str,
    shell_resources: Option<ResourceRequirements>,
    ttl_secs: u64,
    init_containers: Vec<Container>,
    volumes: Vec<Volume>,
) -> Pod {
    let shell = Container {
        name: STEP_CONTAINER.to_string(),
        image: Some(image.to_string()),
        // Keep the Pod alive so it can be shelled into; TTL-bounded.
        command: Some(vec!["sleep".into(), ttl_secs.to_string()]),
        working_dir: Some(WORKSPACE_MOUNT_PATH.to_string()),
        volume_mounts: Some(vec![VolumeMount {
            name: WORKSPACE_VOLUME.to_string(),
            mount_path: WORKSPACE_MOUNT_PATH.to_string(),
            ..Default::default()
        }]),
        resources: shell_resources,
        ..Default::default()
    };
    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(namespace.to_string()),
            labels: Some(std::collections::BTreeMap::from([
                (
                    "app.kubernetes.io/managed-by".to_string(),
                    "scarab".to_string(),
                ),
                ("scarab.io/debug".to_string(), "true".to_string()),
                ("scarab.io/run".to_string(), sanitize_label(&step.run.0)),
                ("scarab.io/step".to_string(), sanitize_label(&step.step.0)),
            ])),
            ..Default::default()
        },
        spec: Some(PodSpec {
            restart_policy: Some("Never".to_string()),
            init_containers: (!init_containers.is_empty()).then_some(init_containers),
            containers: vec![shell],
            // No container here calls the Kubernetes API (see
            // [`build_pod`]), so the shell does not get the namespace
            // ServiceAccount's token (git-bug b29cb9b).
            automount_service_account_token: Some(false),
            // Same workspace-ownership contract as a real step Pod: the
            // re-materialized snapshot is owned by `WORKSPACE_GID` and only
            // group-writable, so the debug shell must be in that group or the
            // workspace it was opened to poke at is read-only (b04697f).
            security_context: Some(k8s_openapi::api::core::v1::PodSecurityContext {
                fs_group: Some(WORKSPACE_GID),
                supplemental_groups: Some(vec![WORKSPACE_GID]),
                ..Default::default()
            }),
            volumes: Some(volumes),
            ..Default::default()
        }),
        ..Default::default()
    };
    pass_through_k8s_expansion(&mut pod);
    pod
}
