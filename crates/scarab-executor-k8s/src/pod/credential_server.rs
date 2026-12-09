//! The credential server in a Step Pod (ADR-0090): the native sidecar a
//! `certificate` identity's credential document is read through, on
//! `127.0.0.1`, by a process presenting the token in
//! [`scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE`]
//! (`crates/scarab-credential-server`).
//!
//! It is the Pod's FIRST init container, a native sidecar with a startup
//! probe: the kubelet starts no other container of the Pod (no service
//! sidecar, no fetcher, not the Step) until the server listens, so nothing
//! else in the Pod takes its port first. Should it restart, another process
//! could take the port while it is down and collect the token from the
//! Step's next request, so a restart fails the Attempt
//! ([`credential_server_restarted`]).

use k8s_openapi::api::core::v1::{
    Capabilities, Container, ContainerStatus, ExecAction, Pod, Probe, SeccompProfile,
    SecurityContext, VolumeMount,
};
use scarab_engine::StepSpec;

use crate::names::CREDENTIAL_SERVER_CONTAINER;
use crate::pod::secrets::{IDENTITY_MOUNT_PATH, IDENTITY_VOLUME};
use crate::resources::credential_server_resources;

/// The credential server image, when the operator names none
/// (`SCARAB_CREDENTIAL_SERVER_IMAGE`, chart `scarab.credentialServerImage`).
/// Pin a tag or digest in production: this one floats.
pub const DEFAULT_CREDENTIAL_SERVER_IMAGE: &str =
    "ghcr.io/thulasi-ram/scarab-credential-server:edge";

/// The binary in the image.
const BINARY: &str = "scarab-credential-server";

/// The image's non-root user, as in the other Scarab images.
const UID: i64 = 65532;

/// `pod` with the credential server as its first init container, when
/// `spec` admitted an identity the Step reads through it and the launch
/// drew the server's token; `pod` unchanged otherwise. Called after the
/// placement layers are applied, so no layer puts a container ahead of it
/// (a layer may not name it: [`crate::overlay`] refuses Scarab's container
/// names). The server mounts the identity volume read-only, as the Step
/// container does; no other container mounts it (a container a layer adds
/// may not mount a volume Scarab made).
pub(crate) fn with_credential_server(mut pod: Pod, spec: &StepSpec, image: &str) -> Pod {
    if spec.credential_server_token.is_none() {
        return pod;
    }
    let served: Vec<String> = spec
        .served_identities()
        .flat_map(|a| {
            [
                "--serve".to_string(),
                format!(
                    "{}={}",
                    a.name,
                    scarab_pipeline::cloud_identity_credentials_file(&a.name)
                ),
            ]
        })
        .collect();
    if served.is_empty() {
        return pod;
    }
    let port = scarab_pipeline::CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT.to_string();
    let mut command = vec![
        BINARY.to_string(),
        "--port".into(),
        port.clone(),
        "--token-file".into(),
        scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE.to_string(),
    ];
    command.extend(served);
    let container = Container {
        name: CREDENTIAL_SERVER_CONTAINER.to_string(),
        image: Some(image.to_string()),
        // A native sidecar: it runs beside the Step and the kubelet stops it
        // after the Step exits.
        restart_policy: Some("Always".to_string()),
        command: Some(command),
        // The server listens on 127.0.0.1 only, and an `httpGet` probe goes
        // to the Pod's IP: the binary probes itself from inside.
        startup_probe: Some(Probe {
            exec: Some(ExecAction {
                command: Some(vec![
                    BINARY.to_string(),
                    "probe".into(),
                    "--port".into(),
                    port,
                ]),
            }),
            period_seconds: Some(1),
            timeout_seconds: Some(3),
            failure_threshold: Some(60),
            ..Default::default()
        }),
        resources: Some(credential_server_resources()),
        security_context: Some(SecurityContext {
            run_as_non_root: Some(true),
            run_as_user: Some(UID),
            run_as_group: Some(UID),
            read_only_root_filesystem: Some(true),
            allow_privilege_escalation: Some(false),
            privileged: Some(false),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".to_string()]),
                add: None,
            }),
            seccomp_profile: Some(SeccompProfile {
                type_: "RuntimeDefault".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        volume_mounts: Some(vec![VolumeMount {
            name: IDENTITY_VOLUME.to_string(),
            mount_path: IDENTITY_MOUNT_PATH.to_string(),
            read_only: Some(true),
            ..Default::default()
        }]),
        ..Default::default()
    };
    pod.spec
        .get_or_insert_with(Default::default)
        .init_containers
        .get_or_insert_with(Vec::new)
        .insert(0, container);
    pod
}

/// Why a step Pod that holds cloud identities (`spec` admitted one) may
/// not start: its placement shares a namespace that exposes them.
///
/// - `hostNetwork: true`: the credential server would listen on the node's
///   loopback, where any Pod on the host network can call it, or take its
///   port first; and its tokens would sit in a Pod that shares the node's
///   network.
/// - `shareProcessNamespace: true`: every container of the Pod, service
///   sidecars included, sees the Step's processes and can read their files
///   and environment through `/proc`, the identity files and the credential
///   server's token among them.
/// - `hostPID: true`: the same, for every process on the node.
///
/// A Step author's `k8s_overlay` cannot set these fields; an operator's
/// baseline or profile can. `None` otherwise.
pub(crate) fn identity_placement_refusal(pod: &Pod, spec: &StepSpec) -> Option<String> {
    if spec.admitted_identities.is_empty() {
        return None;
    }
    let pod_spec = pod.spec.as_ref()?;
    let (field, why) = [
        (
            pod_spec.host_network,
            "hostNetwork",
            "on the host network the credential server and the identity files share the \
             node's network with every Pod on it",
        ),
        (
            pod_spec.share_process_namespace,
            "shareProcessNamespace",
            "with a shared process namespace every container of the Pod can read the step's \
             identity files through /proc",
        ),
        (
            pod_spec.host_pid,
            "hostPID",
            "in the host's process namespace processes on the node can read the step's \
             identity files through /proc",
        ),
    ]
    .into_iter()
    .find_map(|(set, field, why)| (set == Some(true)).then_some((field, why)))?;
    Some(format!(
        "the Step holds the cloud identities {} and its placement sets `{field}: true`; {why}, \
         so remove `{field}` from the placement baseline or profile, or the `identities:` from \
         the Step",
        spec.admitted_identities
            .iter()
            .map(|a| format!("`{}`", a.name))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Why `pod`'s credential server makes its Attempt fail, when it restarted
/// (or crashed and is waiting to restart): `None` for a Pod without one or
/// whose server never stopped. Its status is the credential server's, by
/// name, so a service sidecar's restarts never count.
pub(crate) fn credential_server_restarted(pod: &Pod) -> Option<String> {
    let status: &ContainerStatus = pod
        .status
        .as_ref()?
        .init_container_statuses
        .as_ref()?
        .iter()
        .find(|c| c.name == CREDENTIAL_SERVER_CONTAINER)?;
    if status.restart_count == 0 {
        return None;
    }
    let exit = status
        .last_state
        .as_ref()
        .and_then(|s| s.terminated.as_ref())
        .map(|t| match t.reason.as_deref() {
            Some(reason) => format!(" (it exited {}, {reason})", t.exit_code),
            None => format!(" (it exited {})", t.exit_code),
        })
        .unwrap_or_default();
    Some(format!(
        "the credential server `{CREDENTIAL_SERVER_CONTAINER}` in the step's Pod restarted{exit}, \
         so another process could have taken its port while it was down; the Pod is stopped \
         and the attempt fails as an infrastructure failure"
    ))
}

#[cfg(test)]
mod tests;
