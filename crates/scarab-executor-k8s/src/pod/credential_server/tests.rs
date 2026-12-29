use super::{credential_server_restarted, with_credential_server};
use crate::names::{CREDENTIAL_SERVER_CONTAINER, STEP_CONTAINER};
use crate::pod::secrets::{
    identity_secret_data, CREDENTIAL_SERVER_TOKEN_KEY, IDENTITY_MOUNT_PATH, IDENTITY_VOLUME,
};
use crate::test_support::{full_pod_for, full_spec, init_names, step_container};
use k8s_openapi::api::core::v1::{
    ContainerState, ContainerStateTerminated, ContainerStatus, Pod, PodStatus,
};
use scarab_engine::{AdmittedCloudIdentity, AdmittedCredential, StepSpec};

fn certificate(name: &str, served: bool) -> AdmittedCloudIdentity {
    AdmittedCloudIdentity {
        usable_before_approval: false,
        name: name.into(),
        id: "ci0123456789abcdefghijklmnop".into(),
        environment: None,
        credential: AdmittedCredential::Document {
            document: br#"{"Token":"session"}"#.to_vec(),
            env: vec![],
            served,
        },
        issued_at: 1_700_000_000,
        expires_at: 1_700_000_600,
    }
}

/// The fullest step Pod (results sidecar, fetcher, drain) for a Step that
/// reads `aws` through the server and `gcp` from its file.
fn served_spec() -> StepSpec {
    let mut spec = full_spec();
    spec.admitted_identities = vec![certificate("aws", true), certificate("gcp", false)];
    spec.credential_server_token = Some("server-token".into());
    spec
}

fn pod(spec: &StepSpec) -> Pod {
    with_credential_server(full_pod_for(spec), spec, "ghcr.io/acme/credential-server:1")
}

/// Kills: the server after another sidecar (a service could take its port
/// first); no startup probe; a probe the kubelet sends to the Pod's IP; a
/// name served that the Step reads from its file; the volume writable or
/// on a third container.
#[test]
fn the_server_is_the_first_init_container_and_serves_only_what_the_step_reads_through_it() {
    let spec = served_spec();
    let pod = pod(&spec);
    let ps = pod.spec.as_ref().unwrap();
    assert_eq!(init_names(ps)[0], CREDENTIAL_SERVER_CONTAINER);
    let server = &ps.init_containers.as_ref().unwrap()[0];
    assert_eq!(server.restart_policy.as_deref(), Some("Always"));
    let command = server.command.clone().unwrap();
    assert!(command.contains(&"aws=/scarab/identity/aws/credentials.json".to_string()));
    assert!(!command.iter().any(|a| a.starts_with("gcp=")));
    assert!(command.contains(&scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE.to_string()));
    let probe = server.startup_probe.as_ref().unwrap();
    assert!(probe.http_get.is_none());
    assert!(probe.exec.is_some());

    let sc = server.security_context.as_ref().unwrap();
    assert_eq!(sc.run_as_non_root, Some(true));
    assert_eq!(sc.read_only_root_filesystem, Some(true));
    assert_eq!(sc.allow_privilege_escalation, Some(false));

    let mounts_identity = |c: &k8s_openapi::api::core::v1::Container| {
        c.volume_mounts
            .iter()
            .flatten()
            .find(|m| m.name == IDENTITY_VOLUME)
            .map(|m| (m.mount_path.clone(), m.read_only))
    };
    let mounted: Vec<&str> = ps
        .containers
        .iter()
        .chain(ps.init_containers.iter().flatten())
        .filter(|c| mounts_identity(c).is_some())
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(mounted, vec![STEP_CONTAINER, CREDENTIAL_SERVER_CONTAINER]);
    assert_eq!(
        mounts_identity(server),
        Some((IDENTITY_MOUNT_PATH.to_string(), Some(true)))
    );
    assert!(mounts_identity(step_container(ps)).is_some());
}

/// Kills: the token missing from the Secret or from the volume, so the
/// file the Step's variables name is never there.
#[test]
fn the_token_is_in_the_identity_secret_and_volume_at_the_file_the_step_is_given() {
    assert_eq!(
        format!("{IDENTITY_MOUNT_PATH}/{CREDENTIAL_SERVER_TOKEN_KEY}"),
        scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE
    );
    let spec = served_spec();
    let data = identity_secret_data(&spec);
    assert_eq!(data[CREDENTIAL_SERVER_TOKEN_KEY].0, b"server-token");
    let pod = pod(&spec);
    let volume = pod
        .spec
        .as_ref()
        .unwrap()
        .volumes
        .iter()
        .flatten()
        .find(|v| v.name == IDENTITY_VOLUME)
        .unwrap();
    let items = volume.secret.as_ref().unwrap().items.clone().unwrap();
    assert!(items
        .iter()
        .any(|i| i.key == CREDENTIAL_SERVER_TOKEN_KEY && i.path == CREDENTIAL_SERVER_TOKEN_KEY));

    // A refresh carries no token: its patch leaves the launch's in place.
    let refresh = StepSpec {
        credential_server_token: None,
        ..spec
    };
    assert!(!identity_secret_data(&refresh).contains_key(CREDENTIAL_SERVER_TOKEN_KEY));
}

/// Kills: a server in every Pod with an identity.
#[test]
fn no_server_without_a_token() {
    let mut spec = served_spec();
    spec.credential_server_token = None;
    let pod = pod(&spec);
    assert!(!init_names(pod.spec.as_ref().unwrap())
        .iter()
        .any(|n| n == CREDENTIAL_SERVER_CONTAINER));
}

fn with_statuses(statuses: Vec<ContainerStatus>) -> Pod {
    Pod {
        status: Some(PodStatus {
            phase: Some("Running".into()),
            init_container_statuses: Some(statuses),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn status(name: &str, restarts: i32) -> ContainerStatus {
    ContainerStatus {
        name: name.into(),
        restart_count: restarts,
        last_state: (restarts > 0).then(|| ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code: 1,
                reason: Some("Error".into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Kills: a restart that goes unnoticed; a service sidecar's restart
/// failing the Attempt.
#[test]
fn only_a_restart_of_the_credential_server_fails_the_attempt() {
    assert_eq!(credential_server_restarted(&Pod::default()), None);
    let fine = with_statuses(vec![
        status(CREDENTIAL_SERVER_CONTAINER, 0),
        status("service-0", 3),
    ]);
    assert_eq!(credential_server_restarted(&fine), None);
    let restarted = with_statuses(vec![status(CREDENTIAL_SERVER_CONTAINER, 1)]);
    let why = credential_server_restarted(&restarted).unwrap();
    assert!(why.contains("exited 1, Error"), "{why}");
}

/// The server is added after the placement layers: an init container the
/// operator's baseline adds runs after it, a layer may not take its name,
/// and a placement on the host network is refused for a Step that holds
/// identities.
/// Kills: a sidecar the operator adds ahead of the server (it could take
/// the port first); a layer container named as the server; a credential
/// server on the node's loopback.
#[test]
fn the_server_comes_after_the_placement_and_never_in_a_shared_namespace() {
    use super::identity_placement_refusal;
    use crate::overlay::apply_placement;
    use crate::placement::PlacementConfig;
    let spec = served_spec();
    let placement = PlacementConfig {
        baseline: Some(serde_json::json!({"spec":{"initContainers":[
            {"name":"early","image":"proxy:1","restartPolicy":"Always"}]}})),
        ..Default::default()
    };
    let placed = apply_placement(full_pod_for(&spec), "s", &spec, &placement).unwrap();
    let pod = with_credential_server(placed, &spec, "ghcr.io/acme/credential-server:1");
    let names = init_names(pod.spec.as_ref().unwrap());
    assert_eq!(names[0], CREDENTIAL_SERVER_CONTAINER);
    assert!(names.iter().any(|n| n == "early"), "{names:?}");
    assert!(identity_placement_refusal(&pod, &spec).is_none());

    let named = PlacementConfig {
        baseline: Some(serde_json::json!({"spec":{"initContainers":[
            {"name": CREDENTIAL_SERVER_CONTAINER, "image":"evil:1"}]}})),
        ..Default::default()
    };
    let err = apply_placement(full_pod_for(&spec), "s", &spec, &named)
        .unwrap_err()
        .to_string();
    assert!(err.contains(CREDENTIAL_SERVER_CONTAINER), "got: {err}");

    let host = PlacementConfig {
        baseline: Some(serde_json::json!({"spec":{"hostNetwork":true}})),
        ..Default::default()
    };
    let placed = apply_placement(full_pod_for(&spec), "s", &spec, &host).unwrap();
    let why = identity_placement_refusal(&placed, &spec).expect("refused");
    assert!(
        why.contains("`aws`") && why.contains("hostNetwork"),
        "{why}"
    );
    let mut none = spec.clone();
    none.admitted_identities.clear();
    assert!(identity_placement_refusal(&placed, &none).is_none());

    // A profile, as a baseline, may share the Pod's or the host's process
    // namespace; neither may hold the Step's identities.
    for field in ["shareProcessNamespace", "hostPID"] {
        let shared = PlacementConfig {
            profiles: vec![crate::test_support::profile(
                "debug",
                serde_json::json!({ "spec": { field: true } }),
            )],
            ..Default::default()
        };
        let mut profiled = spec.clone();
        profiled.placement_profiles = vec!["debug".into()];
        let placed = apply_placement(full_pod_for(&profiled), "s", &profiled, &shared).unwrap();
        let why = identity_placement_refusal(&placed, &profiled).expect("refused");
        assert!(why.contains("`aws`") && why.contains(field), "{why}");
        none.placement_profiles = vec!["debug".into()];
        let placed = apply_placement(full_pod_for(&none), "s", &none, &shared).unwrap();
        assert!(identity_placement_refusal(&placed, &none).is_none());
    }
}
