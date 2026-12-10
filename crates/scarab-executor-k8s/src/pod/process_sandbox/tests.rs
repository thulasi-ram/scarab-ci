//! The process sandbox's Pod and its refusal (git-bug dfa1b5f).

use super::{
    api_refusal, process_sandbox_refusal, with_buildkit_process_sandbox, SandboxCheck,
    BUILDKIT_SUBID,
};
use crate::names::{
    ANNOTATION_BUILDKIT_SUBID, RESULTS_EGRESS_CONTAINER, SERVICE_CONTAINER_PREFIX, STEP_CONTAINER,
    WORKSPACE_EGRESS_CONTAINER, WORKSPACE_INIT_CONTAINER,
};
use crate::pod::workspace::{DEFAULT_STEP_TIMEOUT_SECS, WORKSPACE_MOUNT_PATH};
use crate::pod::{build_pod, ResultsEgress};
use crate::test_support::{busybox, sample_fetch, sandbox_config, step_with_attempt};
use k8s_openapi::api::core::v1::{Container, EnvVar};
use scarab_engine::StepSpec;

/// A sandboxed build Step's Pod as [`build_pod`] makes it, with the
/// results sidecar, the workspace fetcher and drain, and a sidecar service,
/// so a test can check what [`with_buildkit_process_sandbox`] does to each
/// container.
fn sandboxed_build_pod(spec: &StepSpec) -> k8s_openapi::api::core::v1::Pod {
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    build_pod(
        "scarab-image-a1",
        "ns",
        &step_with_attempt("run-1", "image/build[arch=native]", "a1"),
        spec,
        Some(&egress),
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&sample_fetch()),
    )
}

/// A sandboxed Step with inputs and a sidecar service, as the build library's
/// build Step is (it has no service; the service is here to show a helper
/// container is left alone).
fn sandboxed_build_spec() -> StepSpec {
    let mut spec = busybox();
    spec.image = "moby/buildkit:rootless@sha256:abc".into();
    spec.command = vec!["/bin/sh".into(), "-c".into(), "exit 0".into()];
    spec.sandbox = Some(sandbox_config());
    spec.workspace_inputs = vec!["tree-a".into()];
    spec.services = vec![scarab_pipeline::ServiceSpec {
        image: "postgres:16".into(),
        ..Default::default()
    }];
    spec
}

/// The step container's value of `name`, when it has exactly one.
fn step_env(pod: &k8s_openapi::api::core::v1::Pod, name: &str) -> Option<String> {
    let c = pod
        .spec
        .as_ref()
        .unwrap()
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .unwrap();
    let found: Vec<_> = c.env.iter().flatten().filter(|e| e.name == name).collect();
    assert!(found.len() <= 1, "{name} set {} times", found.len());
    found.first().and_then(|e| e.value.clone())
}

/// git-bug dfa1b5f: with BuildKit's process sandbox, a sandboxed Step's Pod
/// runs in its own user namespace (`hostUsers: false`) and only the build
/// container gets an unmasked `/proc` and the subordinate ids inside the
/// Pod's 65536 ([`BUILDKIT_SUBID`], from an annotation through a downward
/// API volume, read-only over `/etc/subuid` and `/etc/subgid`). The rest of
/// the sandbox stays: uid 1000, not privileged, privilege escalation on for
/// newuidmap, seccomp and AppArmor unconfined. The Step is told `true`.
#[test]
fn the_process_sandbox_unmasks_proc_for_the_build_container_only() {
    let spec = sandboxed_build_spec();
    let pod = with_buildkit_process_sandbox(sandboxed_build_pod(&spec), &spec, true);
    let ps = pod.spec.as_ref().unwrap();
    assert_eq!(ps.host_users, Some(false));

    let step = ps
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .unwrap();
    let sc = step.security_context.as_ref().unwrap();
    assert_eq!(sc.proc_mount.as_deref(), Some("Unmasked"));
    assert_eq!(sc.privileged, Some(false));
    assert_eq!(sc.run_as_user, Some(1000));
    assert_eq!(sc.run_as_non_root, Some(true));
    assert_eq!(sc.allow_privilege_escalation, Some(true));
    assert_eq!(
        sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()),
        Some("Unconfined")
    );
    let annotations = pod.metadata.annotations.as_ref().unwrap();
    assert_eq!(
        annotations
            .get(&format!(
                "container.apparmor.security.beta.kubernetes.io/{STEP_CONTAINER}"
            ))
            .map(String::as_str),
        Some("unconfined")
    );
    assert_eq!(
        step_env(&pod, scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV).as_deref(),
        Some("true")
    );

    // Every other container keeps its own context: no unmasked /proc, no
    // subordinate id file.
    let helpers: Vec<&Container> = ps
        .containers
        .iter()
        .filter(|c| c.name != STEP_CONTAINER)
        .chain(ps.init_containers.iter().flatten())
        .collect();
    let names: Vec<&str> = helpers.iter().map(|c| c.name.as_str()).collect();
    for want in [
        RESULTS_EGRESS_CONTAINER,
        WORKSPACE_INIT_CONTAINER,
        WORKSPACE_EGRESS_CONTAINER,
    ] {
        assert!(names.contains(&want), "{want} not in {names:?}");
    }
    assert!(
        names
            .iter()
            .any(|n| n.starts_with(SERVICE_CONTAINER_PREFIX)),
        "{names:?}"
    );
    for c in &helpers {
        assert_eq!(
            c.security_context
                .as_ref()
                .and_then(|s| s.proc_mount.clone()),
            None,
            "{}",
            c.name
        );
        assert!(
            c.volume_mounts
                .iter()
                .flatten()
                .all(|m| m.name != "scarab-buildkit-subid"),
            "{}",
            c.name
        );
        assert!(
            c.env
                .iter()
                .flatten()
                .all(|e| e.name != scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV),
            "{}",
            c.name
        );
    }

    // The subordinate ids: one file, from the Pod's own annotation, over
    // both paths, read-only.
    assert_eq!(
        annotations
            .get(ANNOTATION_BUILDKIT_SUBID)
            .map(String::as_str),
        Some(BUILDKIT_SUBID)
    );
    let volume = ps
        .volumes
        .iter()
        .flatten()
        .find(|v| v.name == "scarab-buildkit-subid")
        .unwrap();
    let items = volume.downward_api.as_ref().unwrap().items.clone().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path, "subid");
    assert_eq!(
        items[0].field_ref.as_ref().unwrap().field_path,
        "metadata.annotations['scarab.io/buildkit-subid']"
    );
    let mut subid: Vec<(&str, Option<&str>, Option<bool>)> = step
        .volume_mounts
        .iter()
        .flatten()
        .filter(|m| m.name == "scarab-buildkit-subid")
        .map(|m| (m.mount_path.as_str(), m.sub_path.as_deref(), m.read_only))
        .collect();
    subid.sort();
    assert_eq!(
        subid,
        [
            ("/etc/subgid", Some("subid"), Some(true)),
            ("/etc/subuid", Some("subid"), Some(true)),
        ]
    );
    // The Step's workspace mounts are still there.
    assert!(step
        .volume_mounts
        .iter()
        .flatten()
        .any(|m| m.mount_path == WORKSPACE_MOUNT_PATH));
    // Scarab sets the env itself, so the Pipeline check refuses it.
    assert!(scarab_pipeline::scarab_sets_env(
        scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV
    ));
}

/// git-bug dfa1b5f: with the sandbox off (`SCARAB_BUILDKIT_PROCESS_SANDBOX`
/// unset or `false`, the default) a build Step keeps the Pod of 0.11.1:
/// the same Pod in every field but the one env the build library
/// reads, `false`. A value a stored spec carries under that name is
/// replaced, in either mode.
#[test]
fn the_process_sandbox_fallback_keeps_the_earlier_pod() {
    let spec = sandboxed_build_spec();
    let before = sandboxed_build_pod(&spec);
    let mut off = with_buildkit_process_sandbox(before.clone(), &spec, false);
    assert_eq!(
        step_env(&off, scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV).as_deref(),
        Some("false")
    );
    for c in &mut off.spec.as_mut().unwrap().containers {
        if let Some(env) = c.env.as_mut() {
            env.retain(|e| e.name != scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV);
        }
    }
    assert_eq!(off, before);

    let mut stored = spec.clone();
    stored.env.push((
        scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV.into(),
        "true".into(),
    ));
    for (on, want) in [(false, "false"), (true, "true")] {
        let pod = with_buildkit_process_sandbox(sandboxed_build_pod(&stored), &stored, on);
        assert_eq!(
            step_env(&pod, scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV).as_deref(),
            Some(want)
        );
    }
}

/// git-bug dfa1b5f: only a sandboxed Step's Pod changes. Any other Pod is
/// returned as it is, whichever mode the operator chose.
#[test]
fn the_process_sandbox_leaves_other_pods_alone() {
    let mut spec = sandboxed_build_spec();
    spec.sandbox = None;
    let before = sandboxed_build_pod(&spec);
    for on in [true, false] {
        assert_eq!(
            with_buildkit_process_sandbox(before.clone(), &spec, on),
            before
        );
    }
    assert_eq!(before.spec.as_ref().unwrap().host_users, None);
}

/// git-bug dfa1b5f: a Pod made for BuildKit's process sandbox that
/// Kubernetes stored without `hostUsers: false` or without the build
/// container's `procMount: Unmasked` (a feature gate off drops the field),
/// or with a host namespace, may not run: it would run BuildKit in the
/// node's user namespace with node ids in `/etc/subuid`. The reason names
/// the chart value that turns the sandbox off, and says what happened to
/// the Pod where the launch found it. The Pod as made, the fallback's Pod
/// and any other Pod pass.
#[test]
fn a_stored_pod_without_the_process_sandbox_fields_is_refused() {
    let spec = sandboxed_build_spec();
    let made = with_buildkit_process_sandbox(sandboxed_build_pod(&spec), &spec, true);
    for at in [
        SandboxCheck::Placed,
        SandboxCheck::DryRun,
        SandboxCheck::Stored,
    ] {
        assert_eq!(process_sandbox_refusal(&made, at), None);
    }

    let mut no_host_users = made.clone();
    no_host_users.spec.as_mut().unwrap().host_users = None;
    let mut no_proc_mount = made.clone();
    for c in &mut no_proc_mount.spec.as_mut().unwrap().containers {
        if let Some(sc) = c.security_context.as_mut() {
            sc.proc_mount = None;
        }
    }
    let mut neither = no_host_users.clone();
    neither.spec.as_mut().unwrap().containers = no_proc_mount.spec.clone().unwrap().containers;
    let mut host_users_true = made.clone();
    host_users_true.spec.as_mut().unwrap().host_users = Some(true);
    // An API server may reset the field to its default instead of dropping it.
    let mut proc_mount_default = made.clone();
    for c in &mut proc_mount_default.spec.as_mut().unwrap().containers {
        if let Some(sc) = c.security_context.as_mut() {
            if sc.proc_mount.is_some() {
                sc.proc_mount = Some("Default".into());
            }
        }
    }
    // Only the subid volume says what the Pod is (its annotation removed):
    // the mount is the hazard.
    let mut volume_only = no_host_users.clone();
    volume_only
        .metadata
        .annotations
        .as_mut()
        .unwrap()
        .remove(ANNOTATION_BUILDKIT_SUBID);
    for (pod, names) in [
        (&no_host_users, vec!["`hostUsers: false`"]),
        (&no_proc_mount, vec!["`procMount: Unmasked`"]),
        (
            &neither,
            vec!["`hostUsers: false`", "`procMount: Unmasked`"],
        ),
        (&host_users_true, vec!["`hostUsers: false`"]),
        (&proc_mount_default, vec!["`procMount: Unmasked`"]),
        (&volume_only, vec!["`hostUsers: false`"]),
    ] {
        for (at, happened) in [
            (SandboxCheck::Placed, "No Pod was created"),
            (SandboxCheck::DryRun, "No Pod was created"),
            (SandboxCheck::Stored, "The Pod was deleted"),
        ] {
            let why = process_sandbox_refusal(pod, at).expect("refused");
            assert!(
                why.contains("scarab.build.processSandbox: \"off\""),
                "{why}"
            );
            assert!(why.contains(happened), "{why}");
            for name in &names {
                assert!(why.contains(name), "{why}");
            }
        }
    }

    // A host namespace, which Kubernetes does not run with `hostUsers: false`.
    for field in ["hostNetwork", "hostPID", "hostIPC"] {
        let mut pod = made.clone();
        let ps = pod.spec.as_mut().unwrap();
        match field {
            "hostNetwork" => ps.host_network = Some(true),
            "hostPID" => ps.host_pid = Some(true),
            _ => ps.host_ipc = Some(true),
        }
        let why = process_sandbox_refusal(&pod, SandboxCheck::Placed).expect("refused");
        assert!(why.contains(&format!("`{field}: true`")), "{why}");
        assert!(!why.contains("`hostUsers: false` on the Pod"), "{why}");
    }
    // A raw block volume on any container, an init container included.
    for init in [false, true] {
        let mut pod = made.clone();
        let ps = pod.spec.as_mut().unwrap();
        let c = if init {
            &mut ps.init_containers.as_mut().unwrap()[0]
        } else {
            &mut ps.containers[0]
        };
        c.volume_devices = Some(vec![k8s_openapi::api::core::v1::VolumeDevice {
            name: "disk".into(),
            device_path: "/dev/xvda".into(),
        }]);
        let why = process_sandbox_refusal(&pod, SandboxCheck::Placed).expect("refused");
        assert!(why.contains("`volumeDevices`"), "{why}");
    }

    // The fallback's Pod, a Pod of 0.11.1 and a Pod of another Step are not
    // made for the sandbox.
    let off = with_buildkit_process_sandbox(sandboxed_build_pod(&spec), &spec, false);
    assert_eq!(process_sandbox_refusal(&off, SandboxCheck::Stored), None);
    assert_eq!(
        process_sandbox_refusal(&sandboxed_build_pod(&spec), SandboxCheck::Stored),
        None
    );
    let mut plain = spec.clone();
    plain.sandbox = None;
    let other = with_buildkit_process_sandbox(sandboxed_build_pod(&plain), &plain, true);
    assert_eq!(process_sandbox_refusal(&other, SandboxCheck::Stored), None);

    // The env the build library reads does not make a Pod one: an ordinary
    // step's Pod that carries `SCARAB_BUILDKIT_PROCESS_SANDBOX=true` (from a
    // stored spec, or an overlay from before the env was reserved), or an
    // emptyDir of the subid volume's name, is not refused.
    let mut claims = sandboxed_build_pod(&plain);
    let ps = claims.spec.as_mut().unwrap();
    ps.containers
        .iter_mut()
        .find(|c| c.name == STEP_CONTAINER)
        .unwrap()
        .env
        .get_or_insert_with(Vec::new)
        .push(EnvVar {
            name: scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV.into(),
            value: Some("true".into()),
            ..Default::default()
        });
    ps.volumes
        .get_or_insert_with(Vec::new)
        .push(k8s_openapi::api::core::v1::Volume {
            name: "scarab-buildkit-subid".into(),
            empty_dir: Some(Default::default()),
            ..Default::default()
        });
    for at in [
        SandboxCheck::Placed,
        SandboxCheck::DryRun,
        SandboxCheck::Stored,
    ] {
        assert_eq!(process_sandbox_refusal(&claims, at), None);
    }
}

/// git-bug dfa1b5f: the launch path as `K8sExecutor::launch` runs it:
/// [`build_pod`], then [`with_buildkit_process_sandbox`], then the
/// operator's placement baseline and the step author's `k8s_overlay`. The
/// baseline adds to the Pod and the build container, and the process
/// sandbox's fields, volume and mounts survive it. An author overlay may
/// not mount over `/etc/subuid` (even with an emptyDir of its own) nor set
/// `SCARAB_BUILDKIT_PROCESS_SANDBOX`, on this step or any other. A baseline
/// that sets `hostUsers: true` or a host namespace, or removes `procMount:
/// Unmasked`, leaves a Pod the launch refuses before it creates one.
#[test]
fn the_process_sandbox_survives_placement_and_an_author_cannot_undo_it() {
    use crate::overlay::apply_placement;
    use crate::placement::PlacementConfig;

    let placement = PlacementConfig {
        baseline: Some(serde_json::json!({
            "metadata": { "labels": { "team": "ci" } },
            "spec": {
                "nodeSelector": { "pool": "build" },
                "tolerations": [
                    { "key": "dedicated", "operator": "Equal", "value": "ci",
                      "effect": "NoSchedule" }
                ],
                "containers": [
                    { "name": "step", "env": [ { "name": "TZ", "value": "UTC" } ] }
                ]
            }
        })),
        ..Default::default()
    };
    let launch = |spec: &StepSpec, placement: &PlacementConfig| {
        let pod = with_buildkit_process_sandbox(sandboxed_build_pod(spec), spec, true);
        apply_placement(pod, "image/build[arch=native]", spec, placement)
    };

    // The baseline, and an author overlay that keeps to its own fields.
    let mut spec = sandboxed_build_spec();
    spec.k8s_overlay = Some(serde_json::json!({
        "spec": {
            "volumes": [ { "name": "scratch", "emptyDir": {} } ],
            "containers": [
                { "name": "step", "volumeMounts": [ { "name": "scratch", "mountPath": "/scratch" } ] }
            ]
        }
    }));
    let pod = launch(&spec, &placement).expect("placed");
    assert_eq!(process_sandbox_refusal(&pod, SandboxCheck::Placed), None);
    let ps = pod.spec.as_ref().unwrap();
    assert_eq!(ps.host_users, Some(false));
    assert_eq!(
        ps.node_selector
            .as_ref()
            .unwrap()
            .get("pool")
            .map(String::as_str),
        Some("build")
    );
    let step = ps
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .unwrap();
    assert_eq!(
        step.security_context
            .as_ref()
            .and_then(|sc| sc.proc_mount.as_deref()),
        Some("Unmasked")
    );
    assert!(step.env.iter().flatten().any(|e| e.name == "TZ"));
    assert!(step
        .volume_mounts
        .iter()
        .flatten()
        .any(|m| m.mount_path == "/scratch"));
    assert_eq!(
        step_env(&pod, scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV).as_deref(),
        Some("true")
    );
    assert_eq!(
        pod.metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(ANNOTATION_BUILDKIT_SUBID))
            .map(String::as_str),
        Some(BUILDKIT_SUBID)
    );
    assert!(ps
        .volumes
        .iter()
        .flatten()
        .any(|v| v.name == "scarab-buildkit-subid" && v.downward_api.is_some()));
    let mut subid: Vec<&str> = step
        .volume_mounts
        .iter()
        .flatten()
        .filter(|m| m.name == "scarab-buildkit-subid")
        .map(|m| m.mount_path.as_str())
        .collect();
    subid.sort();
    assert_eq!(subid, ["/etc/subgid", "/etc/subuid"]);

    // An author overlay that mounts an emptyDir of its own over /etc/subuid.
    let mut spec = sandboxed_build_spec();
    spec.k8s_overlay = Some(serde_json::json!({
        "spec": {
            "volumes": [ { "name": "mine", "emptyDir": {} } ],
            "containers": [
                { "name": "step",
                  "volumeMounts": [ { "name": "mine", "mountPath": "/etc/subuid" } ] }
            ]
        }
    }));
    let err = launch(&spec, &placement).unwrap_err().to_string();
    assert!(err.contains("/etc/subuid"), "{err}");
    assert!(err.contains("scarab-buildkit-subid"), "{err}");

    // An author overlay that sets the env the build library reads.
    for value in ["true", "false"] {
        let mut spec = sandboxed_build_spec();
        spec.k8s_overlay = Some(serde_json::json!({
            "spec": { "containers": [
                { "name": "step", "env": [
                    { "name": scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV, "value": value }
                ] }
            ] }
        }));
        let err = launch(&spec, &placement).unwrap_err().to_string();
        assert!(
            err.contains(&format!(
                "env `{}`",
                scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV
            )),
            "{err}"
        );
    }

    // The same overlay on an ordinary step is refused too: the build
    // library would read it on any step.
    let mut plain = busybox();
    plain.k8s_overlay = Some(serde_json::json!({
        "spec": { "containers": [
            { "name": "step", "env": [
                { "name": scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV, "value": "true" }
            ] }
        ] }
    }));
    let pod = build_pod(
        "scarab-plain-a1",
        "ns",
        &step_with_attempt("run-1", "plain", "a1"),
        &plain,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let err = apply_placement(pod, "plain", &plain, &placement)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!(
            "env `{}`",
            scarab_pipeline::BUILDKIT_PROCESS_SANDBOX_ENV
        )),
        "{err}"
    );

    // An operator baseline that sets `hostUsers: true` or a host namespace,
    // or a `procMount` of its own, is the operator's to make. The launch
    // refuses the Pod it leaves before it creates one (`K8sExecutor::launch`
    // runs this check right after the placement).
    for baseline in [
        serde_json::json!({ "spec": { "hostUsers": true } }),
        serde_json::json!({ "spec": { "hostNetwork": true } }),
        serde_json::json!({ "spec": { "hostPID": true } }),
        serde_json::json!({ "spec": { "hostIPC": true } }),
        serde_json::json!({ "spec": { "containers": [
            { "name": "step", "securityContext": { "procMount": "Default" } }
        ] } }),
    ] {
        let mut host = placement.clone();
        host.baseline = Some(baseline.clone());
        let pod = launch(&sandboxed_build_spec(), &host).expect("placed");
        let why = process_sandbox_refusal(&pod, SandboxCheck::Placed)
            .unwrap_or_else(|| panic!("{baseline}: refused"));
        assert!(why.contains("No Pod was created"), "{why}");
    }
}

/// git-bug dfa1b5f: the ids BuildKit gets from [`BUILDKIT_SUBID`], as
/// rootlesskit maps them: BuildKit's 0 is the build user's own uid (1000),
/// then each range in order. Every range lies inside the Pod's 65536 ids,
/// none maps Pod root, the build user or an id twice, and BuildKit's ids run
/// 0 to 65534, so `nonroot` (65532) and `nobody` (65534) have a mapping. One
/// range, `user:1001:64535`, stopped at 64535, and `COPY --chown=65534`
/// failed on EKS with `lchown: invalid argument`.
#[test]
fn the_subordinate_ids_give_buildkit_every_id_up_to_65534() {
    let mut outer: Vec<u64> = vec![1000];
    for line in BUILDKIT_SUBID.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        assert_eq!(fields.len(), 3, "{line:?}");
        assert_eq!(fields[0], "1000", "names the build user by uid: {line:?}");
        let start: u64 = fields[1].parse().unwrap();
        let count: u64 = fields[2].parse().unwrap();
        outer.extend(start..start + count);
    }
    let inner_max = outer.len() as u64 - 1;
    assert_eq!(inner_max, 65534, "BuildKit's highest id");
    assert!(
        outer.iter().all(|&id| (1..=65535).contains(&id)),
        "inside the Pod, not root"
    );
    let mut sorted = outer.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), outer.len(), "no Pod id is mapped twice");
}

/// GitHub #292: shadow 4.20 (`moby/buildkit:v0.35.2-rootless`) refuses a
/// subid file whose last line has no newline ("/etc/subuid: Non-text
/// file."), so rootlesskit could not map the ids and buildkitd never
/// started. The file is [`BUILDKIT_SUBID`] byte for byte.
#[test]
fn the_subordinate_id_file_ends_in_a_newline() {
    assert!(BUILDKIT_SUBID.ends_with('\n'), "{BUILDKIT_SUBID:?}");
    assert!(!BUILDKIT_SUBID.ends_with("\n\n"), "{BUILDKIT_SUBID:?}");
}

/// A kube API error with `code` and `message`, as the API server answers a
/// create it refuses.
fn api_error(code: u16, message: &str) -> kube::Error {
    kube::Error::Api(
        kube::core::Status::failure(message, "Invalid")
            .with_code(code)
            .boxed(),
    )
}

/// git-bug dfa1b5f: the API server refusing a Pod made for the sandbox for
/// its user namespace fields fails the build step with what the cluster
/// needs and the setting that builds without it. Kubernetes 1.30 to 1.32
/// with `ProcMountType` on and `UserNamespacesSupport` off answers this way:
/// it drops `hostUsers: false`, then `procMount: Unmasked` needs it. Any
/// other refusal, a create race, Pod Security, or a Pod not made for the
/// sandbox is left to the launch's other readings.
#[test]
fn an_api_refusal_of_the_sandbox_fields_names_the_setting() {
    let spec = StepSpec {
        sandbox: Some(sandbox_config()),
        ..busybox()
    };
    let made = with_buildkit_process_sandbox(sandboxed_build_pod(&spec), &spec, true);
    let proc_mount = "Pod \"x\" is invalid: spec.containers[0].securityContext.procMount: \
                      Invalid value: \"Unmasked\": `hostUsers` must be false to use `Unmasked`";
    let why = api_refusal(&made, &api_error(422, proc_mount)).expect("refused");
    assert!(why.contains(proc_mount), "{why}");
    assert!(why.contains("No Pod was created"), "{why}");
    assert!(
        why.contains("This cluster cannot run BuildKit's process sandbox"),
        "{why}"
    );
    assert!(why.contains("UserNamespacesSupport"), "{why}");
    assert!(why.contains("containerd 2.0"), "{why}");
    assert!(why.contains("Linux 6.3"), "{why}");
    assert!(
        why.contains("scarab.build.processSandbox: \"off\""),
        "{why}"
    );
    for message in [
        "spec.hostUsers: Forbidden: not supported",
        "user namespaces are not supported by the runtime",
    ] {
        assert!(
            api_refusal(&made, &api_error(400, message)).is_some(),
            "{message}"
        );
    }

    for (code, message) in [
        // Another cause.
        (422, "spec.containers[0].image: Required value"),
        // A create race, answered by adopting the Pod.
        (409, "pods \"x\" already exists: hostUsers"),
        // Not a refusal of the Pod.
        (500, "etcdserver: request timed out (procMount)"),
        // Pod Security names procMount and seccomp; the setting changes
        // only the first.
        (
            403,
            "pods \"x\" is forbidden: violates PodSecurity \"baseline:latest\": procMount \
             (container \"step\" must not set securityContext.procMount to \"Unmasked\"), \
             seccompProfile (pod must not set securityContext.seccompProfile.type to \
             \"Unconfined\")",
        ),
    ] {
        assert_eq!(
            api_refusal(&made, &api_error(code, message)),
            None,
            "{message}"
        );
    }
    // The Pod of a build step with the sandbox off, and another step's Pod.
    let off = with_buildkit_process_sandbox(sandboxed_build_pod(&spec), &spec, false);
    assert_eq!(api_refusal(&off, &api_error(422, proc_mount)), None);
    let mut plain = spec.clone();
    plain.sandbox = None;
    let other = with_buildkit_process_sandbox(sandboxed_build_pod(&plain), &plain, true);
    assert_eq!(api_refusal(&other, &api_error(422, proc_mount)), None);
}
