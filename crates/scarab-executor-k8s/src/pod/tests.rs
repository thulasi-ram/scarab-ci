use super::{
    build_pod, process_sandbox_refusal, with_buildkit_process_sandbox, ResultsEgress, SandboxCheck,
    WorkspaceFetch, BUILDKIT_SUBID,
};
use crate::executor::debug::build_debug_pod;
use crate::names::{
    ANNOTATION_BUILDKIT_SUBID, ANNOTATION_WS_INPUTS, ANNOTATION_WS_OUTPUTS,
    RESULTS_EGRESS_CONTAINER, SERVICE_CONTAINER_PREFIX, STEP_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
    WORKSPACE_INIT_CONTAINER,
};
use crate::pod::secrets::{
    step_registry_dockerconfig, REGISTRY_AUTH_MOUNT_PATH, REGISTRY_AUTH_VOLUME,
};
use crate::pod::services::build_service_pod;
use crate::pod::workspace::{
    sandbox_is_launchable, step_token_claims, workspace_fetch_container, workspace_token_volume,
    DEFAULT_STEP_TIMEOUT_SECS, RESULTS_MOUNT_PATH, RESULTS_VOLUME, WORKSPACE_MOUNT_PATH,
    WORKSPACE_VOLUME,
};
use crate::resources::step_container_resources;
use crate::test_support::{busybox, sample_fetch, sandbox_config, step_with_attempt};
use crate::{cache_home, workspace_token};
use k8s_openapi::api::core::v1::{Container, EnvVar, ResourceRequirements, VolumeMount};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use scarab_engine::StepSpec;

#[test]
fn step_pod_is_hardened_restricted_by_default() {
    let step = step_with_attempt("run-1", "build", "a1");
    let pod = build_pod(
        "scarab-x",
        "scarab-run-1",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let sc = pod.spec.unwrap().containers[0]
        .security_context
        .clone()
        .expect("baseline security context must be set");
    // ADR-0039 restricted floor.
    assert_eq!(sc.run_as_non_root, Some(true));
    assert_eq!(sc.run_as_user, None);
    assert_eq!(sc.privileged, Some(false));
    assert_eq!(sc.allow_privilege_escalation, Some(false));
    assert_eq!(
        sc.capabilities.as_ref().unwrap().drop,
        Some(vec!["ALL".to_string()])
    );
    assert!(sc.capabilities.as_ref().unwrap().add.is_none());
    assert_eq!(sc.seccomp_profile.unwrap().type_, "RuntimeDefault");
}

#[test]
fn admitted_grants_are_applied_as_exceptions() {
    let step = step_with_attempt("run-1", "build", "a1");
    let spec = StepSpec {
        image: "ghcr.io/acme/deployer@sha256:aaaa".into(),
        command: vec![],
        env: vec![],
        secrets: vec![],
        run_as_root: true,
        run_as_user: None,
        add_capabilities: vec!["NET_ADMIN".into()],
        privileged: true,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        oidc_token: None,
        service_take: None,
        resolved_secrets: Default::default(),
        services: vec![],
        uses: vec![],
        matrix_values: Default::default(),
        scope: None,
    };
    let pod = build_pod(
        "scarab-x",
        "scarab-run-1",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let sc = pod.spec.unwrap().containers[0]
        .security_context
        .clone()
        .unwrap();
    assert_eq!(sc.run_as_non_root, Some(false));
    assert_eq!(sc.run_as_user, Some(0));
    assert_eq!(sc.privileged, Some(true));
    assert_eq!(sc.allow_privilege_escalation, Some(true));
    // Still drops ALL, then adds only the admitted capability.
    let caps = sc.capabilities.unwrap();
    assert_eq!(caps.drop, Some(vec!["ALL".to_string()]));
    assert_eq!(caps.add, Some(vec!["NET_ADMIN".to_string()]));
}

#[test]
fn run_as_root_alone_does_not_enable_privilege_escalation() {
    let step = step_with_attempt("run-1", "build", "a1");
    let spec = StepSpec {
        run_as_root: true,
        ..busybox()
    };
    let pod = build_pod(
        "scarab-x",
        "scarab-run-1",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let sc = pod.spec.unwrap().containers[0]
        .security_context
        .clone()
        .unwrap();
    assert_eq!(sc.run_as_non_root, Some(false));
    assert_eq!(sc.privileged, Some(false));
    // Self-service root stays unprivileged and non-escalating.
    assert_eq!(sc.allow_privilege_escalation, Some(false));
}

/// git-bug 1a20384: a Step's non-zero `run_as_user` becomes the step
/// container's `runAsUser` under `runAsNonRoot`, with the rest of the
/// baseline intact; an admitted `run_as_root` still pins uid 0.
#[test]
fn run_as_user_pins_the_step_uid_under_run_as_non_root() {
    let step = step_with_attempt("run-1", "push", "a1");
    let sc_of = |spec: &StepSpec| {
        build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        )
        .spec
        .unwrap()
        .containers[0]
            .security_context
            .clone()
            .unwrap()
    };
    let sc = sc_of(&StepSpec {
        run_as_user: Some(1000),
        ..busybox()
    });
    assert_eq!(sc.run_as_user, Some(1000));
    assert_eq!(sc.run_as_non_root, Some(true));
    assert_eq!(sc.privileged, Some(false));
    assert_eq!(sc.allow_privilege_escalation, Some(false));
    assert_eq!(sc.capabilities.unwrap().drop, Some(vec!["ALL".to_string()]));
    assert_eq!(sc.seccomp_profile.unwrap().type_, "RuntimeDefault");

    // A stored uid 0 that reached the executor without the grant stays
    // under `runAsNonRoot`, so the kubelet refuses it: never root.
    let sc = sc_of(&StepSpec {
        run_as_user: Some(0),
        ..busybox()
    });
    assert_eq!(sc.run_as_non_root, Some(true));

    let sc = sc_of(&busybox());
    assert_eq!(sc.run_as_user, None, "the image's own user");
    assert_eq!(sc.run_as_non_root, Some(true));
}

#[test]
fn build_pod_sets_image_command_restart_policy_and_fence_env() {
    let step = step_with_attempt("run-1", "build", "a1");
    let pod = build_pod(
        "scarab-build-a1-deadbeef",
        "scarab-run-1",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );

    let spec = pod.spec.unwrap();
    assert_eq!(spec.restart_policy.as_deref(), Some("Never"));
    let c = &spec.containers[0];
    assert_eq!(c.image.as_deref(), Some("busybox:latest"));
    assert_eq!(
        c.command.as_ref().unwrap(),
        &vec!["echo".to_string(), "hi".to_string()]
    );

    let env = c.env.as_ref().unwrap();
    let get = |k: &str| {
        env.iter()
            .find(|e| e.name == k)
            .and_then(|e| e.value.clone())
    };
    assert_eq!(get("FOO").as_deref(), Some("bar")); // spec env preserved
    assert_eq!(get("SCARAB_RUN").as_deref(), Some("run-1")); // fence injected
    assert_eq!(get("SCARAB_STEP").as_deref(), Some("build"));
    assert_eq!(get("SCARAB_ATTEMPT").as_deref(), Some("a1"));

    assert_eq!(
        pod.metadata
            .labels
            .as_ref()
            .unwrap()
            .get("app.kubernetes.io/managed-by")
            .map(String::as_str),
        Some("scarab")
    );
}

#[test]
fn build_pod_without_egress_has_no_results_volume_or_sidecar() {
    let step = step_with_attempt("run-1", "build", "a1");
    let pod = build_pod(
        "scarab-x",
        "scarab-run-1",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let spec = pod.spec.unwrap();
    assert!(spec.volumes.is_none(), "no shared volume without egress");
    assert!(spec.init_containers.is_none(), "no sidecar without egress");
    let env = spec.containers[0].env.as_ref().unwrap();
    assert!(
        !env.iter().any(|e| e.name == "SCARAB_RESULTS"),
        "no results env"
    );
}

#[test]
fn build_pod_with_egress_wires_shared_volume_and_a_native_sidecar() {
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    let step = step_with_attempt("run-1", "build", "a1");
    let pod = build_pod(
        "scarab-x",
        "scarab-run-1",
        &step,
        &busybox(),
        Some(&egress),
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let spec = pod.spec.unwrap();

    // Shared results emptyDir.
    let vol = spec
        .volumes
        .as_ref()
        .unwrap()
        .iter()
        .find(|v| v.name == RESULTS_VOLUME)
        .unwrap();
    assert!(vol.empty_dir.is_some());

    // Step container: mounts the volume and knows where to write.
    let stepc = spec.containers.iter().find(|c| c.name == "step").unwrap();
    assert!(stepc
        .volume_mounts
        .as_ref()
        .unwrap()
        .iter()
        .any(|m| m.name == RESULTS_VOLUME && m.mount_path == RESULTS_MOUNT_PATH));
    let senv = |c: &Container, k: &str| {
        c.env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == k)
            .and_then(|e| e.value.clone())
    };
    assert_eq!(
        senv(stepc, "SCARAB_RESULTS").as_deref(),
        Some(RESULTS_MOUNT_PATH)
    );

    // Native sidecar: initContainer, restartPolicy Always, fence token + URL,
    // read-only view of the results.
    let side = spec
        .init_containers
        .as_ref()
        .unwrap()
        .iter()
        .find(|c| c.name == "scarab-results-egress")
        .unwrap();
    assert_eq!(
        side.restart_policy.as_deref(),
        Some("Always"),
        "native sidecar"
    );
    assert_eq!(side.image.as_deref(), Some("ghcr.io/acme/scarab-sidecar:1"));
    assert_eq!(
        senv(side, "SCARAB_RESULTS_URL").as_deref(),
        Some("http://scarab-server/v1/runs/run-1/steps/build/results")
    );
    // Token is HMAC over the fence — matches what the server verifies.
    let expected = scarab_forge_github::sign_hex(b"secret", b"run-1:build:a1");
    assert_eq!(senv(side, "SCARAB_RESULTS_TOKEN"), Some(expected));
    assert_eq!(
        side.volume_mounts.as_ref().unwrap()[0].read_only,
        Some(true),
        "sidecar reads results read-only"
    );
}

/// An invoked library's Step (`amd64/image`) and a matrix Step
/// (`test[os=linux,arch=arm64]`) each reach the ingest route as ONE path
/// segment, and the token still signs the raw id, as the server checks
/// it after `Path` decodes the segment. A raw `/` added a segment, the
/// POST matched no route, and the web UI fallback answered 200, so the
/// sidecar logged "results posted" and nothing was stored.
#[test]
fn the_results_url_carries_a_step_id_as_one_encoded_segment() {
    let egress = ResultsEgress {
        base_url: "http://scarab-server/".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    for (step_id, url) in [
        (
            "amd64/image",
            "http://scarab-server/v1/runs/run-1/steps/amd64%2Fimage/results",
        ),
        (
            "test[os=linux,arch=arm64]",
            "http://scarab-server/v1/runs/run-1/steps/\
             test%5Bos%3Dlinux%2Carch%3Darm64%5D/results",
        ),
    ] {
        let step = step_with_attempt("run-1", step_id, "a1");
        let pod = build_pod(
            "scarab-x",
            "scarab-run-1",
            &step,
            &busybox(),
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            false,
            None,
        );
        let spec = pod.spec.unwrap();
        let side = spec
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.name == RESULTS_EGRESS_CONTAINER)
            .unwrap();
        let env = |k: &str| {
            side.env
                .as_ref()
                .unwrap()
                .iter()
                .find(|e| e.name == k)
                .and_then(|e| e.value.clone())
        };
        assert_eq!(env("SCARAB_RESULTS_URL").as_deref(), Some(url));
        let message = format!("run-1:{step_id}:a1");
        assert_eq!(
            env("SCARAB_RESULTS_TOKEN"),
            Some(scarab_forge_github::sign_hex(b"secret", message.as_bytes()))
        );
    }
}

/// A step with a key: the results URL names the step by its key, and the
/// token still signs the authored id the server resolves the key to.
#[test]
fn the_results_url_carries_the_step_key() {
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    let mut step = step_with_attempt("run-1", "amd64/image", "a1");
    step.key = Some("k3ycqx7m2abz".into());
    let pod = build_pod(
        "scarab-x",
        "scarab-run-1",
        &step,
        &busybox(),
        Some(&egress),
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let spec = pod.spec.unwrap();
    let side = spec
        .init_containers
        .as_ref()
        .unwrap()
        .iter()
        .find(|c| c.name == RESULTS_EGRESS_CONTAINER)
        .unwrap();
    let env = |k: &str| {
        side.env
            .as_ref()
            .unwrap()
            .iter()
            .find(|e| e.name == k)
            .and_then(|e| e.value.clone())
    };
    assert_eq!(
        env("SCARAB_RESULTS_URL").as_deref(),
        Some("http://scarab-server/v1/runs/run-1/steps/k3ycqx7m2abz/results")
    );
    assert_eq!(
        env("SCARAB_RESULTS_TOKEN"),
        Some(scarab_forge_github::sign_hex(
            b"secret",
            b"run-1:amd64/image:a1"
        ))
    );
}

/// Kubernetes rewrites `$(VAR)` and `$$` in a container's `command`,
/// `args`, `env[].value` and exec-probe command before the program runs.
/// Scarab renders `${{ }}` once at launch, so whatever reaches the Pod must
/// arrive as rendered: a `$(DEPLOY_TOKEN)` in a dispatch parameter must not
/// become the secret, and an author's `$$` must not become `$`. Every `$`
/// is written as `$$`, which Kubernetes reduces back to one.
#[test]
fn dollar_signs_reach_every_container_as_rendered() {
    let svc = scarab_pipeline::ServiceSpec {
        image: "postgres:16".into(),
        command: vec!["run$(SECRET)".into()],
        args: vec!["--x=$$".into()],
        env: [("PGPASS".to_string(), "$(SECRET)".to_string())].into(),
        ready: Some(scarab_pipeline::ReadyProbe {
            exec: vec!["check".into(), "$(SECRET)".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut spec = busybox();
    spec.command = vec!["sh".into(), "x$(SECRET)y$$z".into()];
    spec.env = vec![("PLAIN".into(), "$(SECRET)".into())];
    spec.services = vec![svc.clone()];
    let step = step_with_attempt("run-1", "s", "a1");
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let ps = pod.spec.as_ref().unwrap();
    let main = &ps.containers[0];
    assert_eq!(
        main.command.as_ref().unwrap(),
        &vec!["sh".to_string(), "x$$(SECRET)y$$$$z".to_string()]
    );
    let env = main.env.as_ref().unwrap();
    let plain = env.iter().find(|e| e.name == "PLAIN").unwrap();
    assert_eq!(plain.value.as_deref(), Some("$$(SECRET)"));

    // The service sidecar (an init container) and the standalone service
    // Pod are built from the same author text and get the same treatment.
    let sidecar = &ps.init_containers.as_ref().unwrap()[0];
    let service_pod = build_service_pod("run-1", "db", 1, "ns", &svc);
    let standalone = &service_pod.spec.as_ref().unwrap().containers[0];
    for (c, probe) in [
        (sidecar, sidecar.startup_probe.as_ref()),
        (standalone, standalone.readiness_probe.as_ref()),
    ] {
        assert_eq!(
            c.command.as_ref().unwrap(),
            &vec!["run$$(SECRET)".to_string()]
        );
        assert_eq!(c.args.as_ref().unwrap(), &vec!["--x=$$$$".to_string()]);
        assert_eq!(
            c.env.as_ref().unwrap()[0].value.as_deref(),
            Some("$$(SECRET)")
        );
        let exec = probe.unwrap().exec.as_ref().unwrap();
        assert_eq!(
            exec.command.as_ref().unwrap(),
            &vec!["check".to_string(), "$$(SECRET)".to_string()]
        );
    }
}

/// No Pod Scarab builds mounts the namespace ServiceAccount's API token
/// (git-bug b29cb9b). The Step runs author and PR code; with the token
/// mounted it could read `/var/run/secrets/kubernetes.io/serviceaccount/token`
/// and send it out. None of Scarab's own containers in these Pods calls the
/// Kubernetes API: the results sidecar carries a fence-scoped results token,
/// the workspace fetcher and drain read a minted token from a Secret volume.
/// Checked on the fullest Step Pod (results sidecar, workspace fetcher and
/// drain, a sidecar service), a shared service Pod and a debug Pod.
#[test]
fn no_pod_scarab_builds_mounts_the_service_account_token() {
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    let svc = scarab_pipeline::ServiceSpec {
        image: "postgres:16".into(),
        ..Default::default()
    };
    let mut spec = busybox();
    spec.workspace_inputs = vec!["tree-a".into()];
    spec.services = vec![svc.clone()];
    let step = step_with_attempt("run-1", "build", "a1");
    let fetch = sample_fetch();
    let step_pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        Some(&egress),
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    let service_pod = build_service_pod("run-1", "db", 1, "ns", &svc);
    let debug_pod = build_debug_pod(
        "scarab-debug-x",
        "ns",
        &step,
        "busybox",
        None,
        300,
        vec![],
        vec![workspace_token_volume("scarab-debug-x")],
    );
    for (what, pod) in [
        ("step", &step_pod),
        ("service", &service_pod),
        ("debug", &debug_pod),
    ] {
        let ps = pod.spec.as_ref().unwrap();
        assert_eq!(
            ps.automount_service_account_token,
            Some(false),
            "{what} Pod mounts the ServiceAccount token"
        );
    }
}

/// git-bug e8b5967: a cluster that enforces a require-resource-limits
/// policy (Kyverno's checks `requests.cpu`, `requests.memory` and
/// `limits.memory` on every container and init container) refused the
/// checkout Pod, because the containers Scarab adds carried no resources.
/// Every container Scarab adds must set all three, on the fullest Step
/// Pod (results sidecar, workspace fetcher, workspace egress helper), on
/// the checkout shape (workspace, no inputs) and on a debug Pod's
/// workspace fetcher. The debug shell gets the step container's
/// resources: with the step's own cpu and the operator's default memory it
/// passes too, and with neither set it carries none (the step container's
/// behaviour). Sidecar services are the author's containers and are not
/// checked here.
#[test]
fn every_container_scarab_adds_sets_requests_and_a_memory_limit() {
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    let step = step_with_attempt("run-1", "build", "a1");
    let fetch = sample_fetch();
    let mut full = busybox();
    full.workspace_inputs = vec!["tree-a".into()];
    full.services = vec![scarab_pipeline::ServiceSpec {
        image: "postgres:16".into(),
        ..Default::default()
    }];
    let checkout = busybox();
    let pod_for = |spec: &StepSpec| {
        build_pod(
            "scarab-x",
            "ns",
            &step,
            spec,
            Some(&egress),
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(&fetch),
        )
    };
    let ws_mount = VolumeMount {
        name: WORKSPACE_VOLUME.to_string(),
        mount_path: WORKSPACE_MOUNT_PATH.to_string(),
        ..Default::default()
    };
    // The step sets cpu, the operator's default resources set memory.
    let shell_resources = step_container_resources(
        &scarab_pipeline::Resources {
            cpu_millis: Some(500),
            memory_mib: None,
        },
        &scarab_pipeline::Resources {
            cpu_millis: Some(250),
            memory_mib: Some(1024),
        },
    );
    let debug_pod = build_debug_pod(
        "scarab-debug-x",
        "ns",
        &step,
        "busybox",
        shell_resources.clone(),
        300,
        vec![workspace_fetch_container(
            "scarab-debug-x",
            &fetch,
            &["tree-a".to_string()],
            &[],
            None,
            &ws_mount,
            DEFAULT_STEP_TIMEOUT_SECS,
        )],
        vec![workspace_token_volume("scarab-debug-x")],
    );
    for (what, pod, expected) in [
        (
            "full step",
            pod_for(&full),
            vec![
                RESULTS_EGRESS_CONTAINER,
                WORKSPACE_INIT_CONTAINER,
                WORKSPACE_EGRESS_CONTAINER,
            ],
        ),
        (
            "checkout",
            pod_for(&checkout),
            vec![RESULTS_EGRESS_CONTAINER, WORKSPACE_EGRESS_CONTAINER],
        ),
        ("debug", debug_pod, vec![WORKSPACE_INIT_CONTAINER]),
    ] {
        let ps = pod.spec.as_ref().unwrap();
        let scarab_added: Vec<&Container> = ps
            .init_containers
            .as_ref()
            .unwrap()
            .iter()
            .filter(|c| !c.name.starts_with(SERVICE_CONTAINER_PREFIX))
            .collect();
        let names: Vec<&str> = scarab_added.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, expected, "{what}: the containers Scarab adds");
        // The debug Pod's own containers (the shell) are checked too.
        let debug_containers = (what == "debug").then_some(&ps.containers);
        for c in scarab_added
            .into_iter()
            .chain(debug_containers.into_iter().flatten())
        {
            let res = c
                .resources
                .as_ref()
                .unwrap_or_else(|| panic!("{what}/{}: no resources", c.name));
            let requests = res.requests.as_ref().unwrap();
            let limits = res.limits.as_ref().unwrap();
            for (field, value) in [
                ("requests.cpu", requests.get("cpu")),
                ("requests.memory", requests.get("memory")),
                ("limits.memory", limits.get("memory")),
            ] {
                assert!(value.is_some(), "{what}/{}: {field} unset", c.name);
            }
        }
    }

    let shell = |resources: Option<ResourceRequirements>| {
        build_debug_pod(
            "scarab-debug-x",
            "ns",
            &step,
            "busybox",
            resources,
            300,
            vec![],
            vec![],
        )
        .spec
        .unwrap()
        .containers
        .remove(0)
        .resources
    };
    let configured = shell(shell_resources).unwrap();
    let requests = configured.requests.unwrap();
    assert_eq!(requests.get("cpu"), Some(&Quantity("500m".into())));
    assert_eq!(requests.get("memory"), Some(&Quantity("1024Mi".into())));
    let unset = step_container_resources(
        &scarab_pipeline::Resources::default(),
        &scarab_pipeline::Resources::default(),
    );
    assert_eq!(
        shell(unset),
        None,
        "nothing set: the shell has no resources"
    );
}

/// ADR-0018 (amendment of 2026-11-12): a `rootless-buildkit` sandbox
/// gives the Step the Pod shape rootless BuildKit needs (uid 1000, not root,
/// not privileged, seccomp and AppArmor unconfined) and runs the Step's
/// own image and command, with its own env.
#[test]
fn a_sandboxed_step_gets_the_rootless_buildkit_pod_shape() {
    let step = step_with_attempt("run-1", "image/image", "a1");
    let mut spec = busybox();
    spec.image = "moby/buildkit:rootless@sha256:abc".into();
    spec.command = vec!["/bin/sh".into(), "-c".into(), "exit 0".into()];
    spec.sandbox = Some(sandbox_config());
    let pod = build_pod(
        "scarab-image-a1",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&sample_fetch()),
    );
    let c = &pod.spec.as_ref().unwrap().containers[0];
    assert_eq!(
        c.image.as_deref(),
        Some("moby/buildkit:rootless@sha256:abc")
    );
    let sc = c.security_context.as_ref().unwrap();
    assert_eq!(sc.privileged, Some(false));
    assert_eq!(sc.run_as_non_root, Some(true));
    assert_eq!(sc.run_as_user, Some(1000));
    assert_eq!(sc.allow_privilege_escalation, Some(true));
    assert_eq!(
        sc.seccomp_profile.as_ref().map(|p| p.type_.as_str()),
        Some("Unconfined")
    );
    assert!(sc.capabilities.is_none(), "{sc:?}");
    assert_eq!(
        pod.metadata
            .annotations
            .as_ref()
            .unwrap()
            .get(&format!(
                "container.apparmor.security.beta.kubernetes.io/{STEP_CONTAINER}"
            ))
            .map(String::as_str),
        Some("unconfined")
    );
    // The Step's own env reaches it: a library's env, which the
    // compiler holds to `SCARAB_<NAME>` names for templated values.
    assert!(c.env.as_ref().unwrap().iter().any(|e| e.name == "FOO"));

    // Without the sandbox: the restricted baseline, no annotation.
    spec.sandbox = None;
    let pod = build_pod(
        "scarab-image-a1",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&sample_fetch()),
    );
    let sc = pod.spec.as_ref().unwrap().containers[0]
        .security_context
        .clone()
        .unwrap();
    assert_eq!(
        sc.seccomp_profile.map(|p| p.type_),
        Some("RuntimeDefault".to_string())
    );
    assert!(pod
        .metadata
        .annotations
        .as_ref()
        .is_none_or(|a| a.keys().all(|k| !k.contains("apparmor"))));
}

/// A stored sandboxed spec that also carries an ADR-0039 grant is
/// refused at launch rather than merged into the sandbox's Pod shape,
/// and so is one that names a secret (git-bug df660b6: it would sit
/// beside the registry credential).
#[test]
fn a_sandbox_with_a_grant_is_refused_at_launch() {
    let mut spec = busybox();
    spec.sandbox = Some(sandbox_config());
    assert_eq!(sandbox_is_launchable(&spec), Ok(()));
    let grants: [fn(&mut StepSpec); 4] = [
        |s| s.run_as_root = true,
        |s| s.run_as_user = Some(1000),
        |s| s.privileged = true,
        |s| s.add_capabilities = vec!["NET_ADMIN".into()],
    ];
    for grant in grants {
        let mut s = spec.clone();
        grant(&mut s);
        assert!(sandbox_is_launchable(&s)
            .unwrap_err()
            .contains("cannot be combined"));
    }
    let mut with_secret = spec.clone();
    with_secret.secrets = vec![scarab_pipeline::SecretRef::file("NPM_TOKEN")];
    assert!(sandbox_is_launchable(&with_secret)
        .unwrap_err()
        .contains("secrets"));
    assert_eq!(sandbox_is_launchable(&busybox()), Ok(()));
}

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
/// Pod's 65536 (`user:1001:64535`, from an annotation through a downward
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
            assert!(why.contains("scarab.build.processSandbox: false"), "{why}");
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
        "spec": { "containers": [
            { "name": "step", "env": [ { "name": "EXTRA", "value": "1" } ] }
        ] }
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
    for name in ["TZ", "EXTRA"] {
        assert!(step.env.iter().flatten().any(|e| e.name == name), "{name}");
    }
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

/// ADR-0018 (amendment of 2026-11-12): a `registry_auth` Step's
/// credential is a file on a read-only Secret volume at
/// /scarab/registry with `DOCKER_CONFIG` pointing there; no env value
/// carries it. With nothing resolved there is no mount.
#[test]
fn a_registry_auth_step_gets_the_credential_as_a_file_never_env() {
    let step = step_with_attempt("run-1", "image/image", "a1");
    let mut spec = busybox();
    spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
        owner: "acme".into(),
        name: "web".into(),
        registry_auth_json: Some(r#"{"auths":{"registry.corp":{"auth":"c2VrcmV0"}}}"#.into()),
        ..Default::default()
    });
    let pod = build_pod(
        "scarab-image-a1",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let c = &pod.spec.as_ref().unwrap().containers[0];
    let env = c.env.as_ref().unwrap();
    assert_eq!(
        env.iter()
            .find(|e| e.name == "DOCKER_CONFIG")
            .and_then(|e| e.value.clone()),
        Some(REGISTRY_AUTH_MOUNT_PATH.to_string())
    );
    assert!(
        env.iter().all(|e| e
            .value
            .as_deref()
            .is_none_or(|v| !v.contains("c2VrcmV0") && !v.contains("auths"))
            && e.value_from.is_none()),
        "no env carries the credential: {env:?}"
    );
    let m = c
        .volume_mounts
        .as_ref()
        .unwrap()
        .iter()
        .find(|m| m.name == REGISTRY_AUTH_VOLUME)
        .unwrap();
    assert_eq!(m.mount_path, REGISTRY_AUTH_MOUNT_PATH);
    assert_eq!(m.read_only, Some(true));
    let v = pod
        .spec
        .as_ref()
        .unwrap()
        .volumes
        .as_ref()
        .unwrap()
        .iter()
        .find(|v| v.name == REGISTRY_AUTH_VOLUME)
        .unwrap();
    assert_eq!(
        v.secret.as_ref().unwrap().secret_name.as_deref(),
        Some("scarab-image-a1-v-registry")
    );
    assert_eq!(
        step_registry_dockerconfig(&spec).as_deref(),
        Some(r#"{"auths":{"registry.corp":{"auth":"c2VrcmV0"}}}"#)
    );
    // Without the sandbox the Step keeps the restricted baseline.
    assert_eq!(c.image.as_deref(), Some("busybox:latest"));
    assert_eq!(
        c.security_context
            .as_ref()
            .unwrap()
            .seccomp_profile
            .as_ref()
            .map(|p| p.type_.as_str()),
        Some("RuntimeDefault")
    );

    // Locked out, or nothing resolved: no mount and no DOCKER_CONFIG.
    spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
        owner: "acme".into(),
        name: "web".into(),
        locked_out: true,
        ..Default::default()
    });
    let pod = build_pod(
        "scarab-image-a1",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let c = &pod.spec.as_ref().unwrap().containers[0];
    assert!(c
        .env
        .as_ref()
        .unwrap()
        .iter()
        .all(|e| e.name != "DOCKER_CONFIG"));
    assert!(c
        .volume_mounts
        .as_ref()
        .is_none_or(|m| m.iter().all(|m| m.name != REGISTRY_AUTH_VOLUME)));
    assert_eq!(step_registry_dockerconfig(&spec), None);

    // The forge-derived credential becomes a dockerconfigjson naming only
    // its registry; a scoped REGISTRY_AUTH secret takes precedence,
    // verbatim.
    let derived = scarab_engine::RegistryCredential {
        registry: "registry.example".into(),
        username: "x-access-token".into(),
        token: "sekret-registry-token".into(),
    };
    spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
        owner: "acme".into(),
        name: "web".into(),
        derived_auth: Some(derived.clone()),
        ..Default::default()
    });
    let json = step_registry_dockerconfig(&spec).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(parsed["auths"]["registry.example"]["auth"].is_string());
    assert_eq!(parsed["auths"].as_object().unwrap().len(), 1);
    let pod = build_pod(
        "scarab-image-a1",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    assert!(pod.spec.as_ref().unwrap().containers[0]
        .env
        .as_ref()
        .unwrap()
        .iter()
        .all(|e| e.value.as_deref() != Some("sekret-registry-token")));
    spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
        owner: "acme".into(),
        name: "web".into(),
        registry_auth_json: Some("{\"auths\":{}}".into()),
        derived_auth: Some(derived),
        ..Default::default()
    });
    assert_eq!(
        step_registry_dockerconfig(&spec).as_deref(),
        Some("{\"auths\":{}}")
    );
}

#[test]
fn oidc_token_is_tmpfs_mounted_never_env() {
    let step = step_with_attempt("run-1", "deploy", "a1");
    let mut spec = busybox();
    spec.oidc_token = Some("eyJhbGciOi.sekret-oidc-jwt.sig".into());
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let c = &pod.spec.as_ref().unwrap().containers[0];
    let env = c.env.as_ref().unwrap();
    assert_eq!(
        env.iter()
            .find(|e| e.name == "SCARAB_OIDC_TOKEN_FILE")
            .and_then(|e| e.value.clone()),
        Some("/scarab/oidc/token".to_string())
    );
    // THE INVARIANT (ADR-0015): the token itself never rides in env.
    assert!(env
        .iter()
        .all(|e| e.value.as_deref() != spec.oidc_token.as_deref()));
    let m = c
        .volume_mounts
        .as_ref()
        .unwrap()
        .iter()
        .find(|m| m.name == "scarab-oidc-token")
        .unwrap();
    assert_eq!(m.mount_path, "/scarab/oidc");
    assert_eq!(m.read_only, Some(true));
    let vols = pod.spec.as_ref().unwrap().volumes.as_ref().unwrap();
    let v = vols.iter().find(|v| v.name == "scarab-oidc-token").unwrap();
    assert_eq!(
        v.secret.as_ref().unwrap().secret_name.as_deref(),
        Some("scarab-x-v-oidc")
    );

    // OIDC disabled (no token) => none of the machinery appears.
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    let c = &pod.spec.as_ref().unwrap().containers[0];
    assert!(c
        .env
        .as_ref()
        .unwrap()
        .iter()
        .all(|e| e.name != "SCARAB_OIDC_TOKEN_FILE"));
    assert!(pod.spec.as_ref().unwrap().volumes.is_none());
}

#[test]
fn workspace_pods_get_the_artifacts_volume_and_globs_annotation() {
    let step = step_with_attempt("run-1", "build", "a1");
    let fetch = sample_fetch();
    let mut spec = busybox();
    spec.artifacts = vec!["dist/*".into()];
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    let c = &pod.spec.as_ref().unwrap().containers[0];
    let m = c
        .volume_mounts
        .as_ref()
        .unwrap()
        .iter()
        .find(|m| m.name == "scarab-artifacts")
        .expect("artifacts mount");
    assert_eq!(m.mount_path, "/scarab/artifacts");
    assert!(c
        .env
        .as_ref()
        .unwrap()
        .iter()
        .any(|e| e.name == "SCARAB_ARTIFACTS" && e.value.as_deref() == Some("/scarab/artifacts")));
    assert_eq!(
        pod.metadata
            .annotations
            .as_ref()
            .unwrap()
            .get("scarab.io/artifact-globs")
            .map(String::as_str),
        Some(r#"["dist/*"]"#)
    );
    // The egress container (the harvest surface) also mounts it.
    let inits = pod.spec.as_ref().unwrap().init_containers.as_ref().unwrap();
    let egress = inits
        .iter()
        .find(|c| c.name == WORKSPACE_EGRESS_CONTAINER)
        .unwrap();
    assert!(egress
        .volume_mounts
        .as_ref()
        .unwrap()
        .iter()
        .any(|m| m.name == "scarab-artifacts"));

    // No workspace flow => no artifacts machinery.
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    assert!(pod.spec.as_ref().unwrap().volumes.is_none());
}

#[test]
fn declared_outputs_ride_the_pod_annotation() {
    // ADR-0007 per-path publishing: the authored `outputs:` must live ON THE
    // POD, because the egress prune runs in `drive_workspace` — which may be
    // a *different* control plane after a restart and has no in-memory spec.
    let step = step_with_attempt("run-1", "build", "a1");
    let fetch = sample_fetch();
    let mut spec = busybox();
    spec.workspace_outputs = vec!["dist".into(), "reports/junit".into()];
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    assert_eq!(
        pod.metadata
            .annotations
            .as_ref()
            .unwrap()
            .get(ANNOTATION_WS_OUTPUTS)
            .map(String::as_str),
        Some("dist,reports/junit"),
        "the declared paths must be recoverable from the Pod alone"
    );

    // No `outputs:` => no annotation at all, which is what the egress leg
    // reads as "publish the whole workspace" (the implicit default).
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    assert!(
        !pod.metadata
            .annotations
            .as_ref()
            .is_some_and(|a| a.contains_key(ANNOTATION_WS_OUTPUTS)),
        "absent, not empty — an empty annotation would be an ambiguous encoding"
    );
}

/// git-bug 7f05f39: `ANNOTATION_WS_INPUTS` used to be inserted **even when
/// empty**, which made one key carry two different questions — "is this a
/// workspace Pod" (present) and "does it need a feed" (non-empty). It is now
/// written only when there ARE inputs, and it is evidence rather than control
/// flow: `drive_workspace` no longer reads it, and the fetcher gets its roots
/// from its own container env.
#[test]
fn the_inputs_annotation_is_absent_when_there_are_no_inputs() {
    let step = step_with_attempt("run-1", "build", "a1");
    let fetch = sample_fetch();
    // A workspace Pod with no `needs:` — the shape of every `clone` step and
    // every first step in a pipeline.
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    assert!(
        !pod.metadata
            .annotations
            .as_ref()
            .is_some_and(|a| a.contains_key(ANNOTATION_WS_INPUTS)),
        "absent, not empty: an always-present key cannot answer two questions"
    );
    // …and it IS a workspace Pod all the same — proven by the machinery, not
    // by an annotation.
    let ps = pod.spec.as_ref().unwrap();
    assert!(ps
        .init_containers
        .as_ref()
        .unwrap()
        .iter()
        .any(|c| c.name == WORKSPACE_EGRESS_CONTAINER));
    assert_eq!(ps.security_context.as_ref().unwrap().fs_group, Some(65532));

    let mut with_inputs = busybox();
    with_inputs.workspace_inputs = vec!["tree-a".into()];
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &with_inputs,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    assert_eq!(
        pod.metadata.annotations.as_ref().unwrap()[ANNOTATION_WS_INPUTS],
        "tree-a"
    );
}

#[test]
fn workspace_pods_trust_the_provisioned_workspace_for_git() {
    // The clone step provisions /workspace as a different uid than most
    // consuming steps; git would refuse it ("dubious ownership"). The
    // executor marks it trusted via env-based git config so no pipeline
    // author has to — present iff the workspace flow is on.
    let step = step_with_attempt("run-1", "version", "a1");
    let fetch = sample_fetch();
    let env_of = |workspace: bool| {
        build_pod(
            "scarab-x",
            "ns",
            &step,
            &busybox(),
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            workspace,
            workspace.then_some(&fetch),
        )
        .spec
        .unwrap()
        .containers[0]
            .env
            .clone()
            .unwrap_or_default()
    };
    let val = |env: &[EnvVar], k: &str| {
        env.iter()
            .find(|e| e.name == k)
            .and_then(|e| e.value.clone())
    };

    let on = env_of(true);
    assert_eq!(val(&on, "GIT_CONFIG_COUNT").as_deref(), Some("1"));
    assert_eq!(
        val(&on, "GIT_CONFIG_KEY_0").as_deref(),
        Some("safe.directory")
    );
    assert_eq!(val(&on, "GIT_CONFIG_VALUE_0").as_deref(), Some("*"));

    // No workspace flow => don't inject it.
    let off = env_of(false);
    assert!(val(&off, "GIT_CONFIG_COUNT").is_none());
}

/// The Pipeline check refuses a templated value on a `forge_token` Step
/// under a name Scarab sets (`scarab_pipeline::scarab_sets_env`). That
/// list is only right while it holds every `SCARAB_*` name this executor
/// sets, in any container of the Pod.
#[test]
fn every_scarab_env_name_the_pod_sets_is_one_the_pipeline_check_knows() {
    let step = step_with_attempt("run-1", "build", "a1");
    let mut spec = busybox();
    spec.env.clear();
    spec.workspace_inputs = vec!["tree-a".into()];
    spec.oidc_token = Some("jwt".into());
    spec.secrets = vec!["TOKEN".into()];
    spec.resolved_secrets = scarab_engine::ResolvedSecrets(vec![("TOKEN".into(), "v".into())]);
    spec.artifacts = vec!["dist/*".into()];
    spec.cache = Some(scarab_engine::CacheConfig {
        dirs: vec!["target".into()],
        key: Some("k".into()),
        restore: vec![("target".into(), "tree-c".into())],
        ..Default::default()
    });
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    let fetch = sample_fetch();
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        Some(&egress),
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&fetch),
    );
    let ps = pod.spec.as_ref().unwrap();
    let names: Vec<String> = ps
        .containers
        .iter()
        .chain(ps.init_containers.iter().flatten())
        .flat_map(|c| c.env.iter().flatten())
        .map(|e| e.name.clone())
        .filter(|n| n.starts_with("SCARAB_"))
        .collect();
    for expected in [
        "SCARAB_RESULTS",
        "SCARAB_OIDC_TOKEN_FILE",
        "SCARAB_CACHE_ROOTS",
        "SCARAB_SECRETS",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "{expected} not set: {names:?}"
        );
    }
    let unknown: Vec<_> = names
        .iter()
        .filter(|n| !scarab_pipeline::scarab_sets_env(n))
        .collect();
    assert!(
        unknown.is_empty(),
        "add these to scarab_pipeline::SCARAB_SET_ENV: {unknown:?}"
    );
}

/// git-bug 2a79b73: the launch-resolved cache restore roots ride the
/// best-effort `cache_roots` claim, never the required `roots` — a Depot
/// replica that does not hold the Cache must not fail the Step's inputs.
#[test]
fn cache_restore_roots_are_claimed_as_cache_roots_not_inputs() {
    let step = step_with_attempt("run-1", "build", "a1");
    let mut spec = busybox();
    spec.workspace_inputs = vec!["tree-a".into()];
    spec.cache = Some(scarab_engine::CacheConfig {
        dirs: vec!["target".into(), "dup".into()],
        key: Some("k".into()),
        restore: vec![
            ("target".into(), "tree-c".into()),
            ("dup".into(), "tree-a".into()),
        ],
        ..Default::default()
    });
    let claims = step_token_claims(&step, &spec, "a1".into(), 10);
    assert_eq!(claims.roots, vec!["tree-a".to_string()]);
    assert_eq!(claims.cache_roots, vec!["tree-c".to_string()]);
    // No cache: no cache claim, so the token keeps the old wire form.
    spec.cache = None;
    assert!(step_token_claims(&step, &spec, "a1".into(), 10)
        .cache_roots
        .is_empty());
}

/// git-bug 12e2f6b: with more than one Depot replica, the fetch init
/// container (restores) and the egress helper (the drain's saves) both
/// get the SAME home URL, chosen from the cache key; with one replica, or
/// a step whose key did not resolve, neither gets one and the Pod is
/// byte-for-byte what it was.
#[test]
fn the_cache_home_url_rides_the_fetch_and_drain_containers() {
    let step = step_with_attempt("run-1", "build", "a1");
    let mut spec = busybox();
    spec.workspace_inputs = vec!["tree-a".into()];
    spec.cache = Some(scarab_engine::CacheConfig {
        dirs: vec!["target".into()],
        key: Some("cache-key-1".into()),
        restore: vec![("target".into(), "tree-c".into())],
        ..Default::default()
    });
    let home_env = |fetch: &WorkspaceFetch, spec: &StepSpec| -> Vec<(String, Option<String>)> {
        let pod = build_pod(
            "scarab-x",
            "ns",
            &step,
            spec,
            None,
            DEFAULT_STEP_TIMEOUT_SECS,
            true,
            Some(fetch),
        );
        pod.spec
            .unwrap()
            .init_containers
            .unwrap_or_default()
            .into_iter()
            .flat_map(|c| {
                let name = c.name.clone();
                c.env
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|e| e.name == workspace_token::WORKSPACE_CACHE_URL_ENV)
                    .map(move |e| (name.clone(), e.value))
            })
            .collect()
    };

    let mut fetch = sample_fetch();
    fetch.cache_home = cache_home::CacheHome::new(3, "http://scarab-workspace-{ordinal}.ns.svc");
    let want = format!(
        "http://scarab-workspace-{}.ns.svc",
        cache_home::home_ordinal("cache-key-1", 3)
    );
    let got = home_env(&fetch, &spec);
    let names: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(
        names,
        vec![WORKSPACE_INIT_CONTAINER, WORKSPACE_EGRESS_CONTAINER]
    );
    assert!(
        got.iter().all(|(_, v)| v.as_deref() == Some(want.as_str())),
        "{got:?}"
    );

    // git-bug efcec77: a restore found under the default branch's key
    // reads from that key's home, while the drain still saves to the
    // home of the Step's own key.
    let fallback = (0..)
        .map(|i| format!("fallback-key-{i}"))
        .find(|k| cache_home::home_ordinal(k, 3) != cache_home::home_ordinal("cache-key-1", 3))
        .unwrap();
    let mut from_fallback = spec.clone();
    from_fallback.cache.as_mut().unwrap().fallback_key = Some(fallback.clone());
    let fallback_home = format!(
        "http://scarab-workspace-{}.ns.svc",
        cache_home::home_ordinal(&fallback, 3)
    );
    assert_eq!(
        home_env(&fetch, &from_fallback),
        vec![
            (WORKSPACE_INIT_CONTAINER.to_string(), Some(fallback_home)),
            (WORKSPACE_EGRESS_CONTAINER.to_string(), Some(want.clone())),
        ]
    );

    // One Depot replica: no home, no env.
    let mut one = sample_fetch();
    one.cache_home = cache_home::CacheHome::new(1, "http://scarab-workspace-{ordinal}.ns.svc");
    assert!(home_env(&one, &spec).is_empty());
    // A key that did not resolve: no cache, no home.
    spec.cache.as_mut().unwrap().key = None;
    spec.cache.as_mut().unwrap().restore.clear();
    assert!(home_env(&fetch, &spec).is_empty());
}

#[test]
fn build_pod_sets_the_step_deadline() {
    let step = step_with_attempt("run-1", "build", "a1");
    // Default: the global default deadline.
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &busybox(),
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    // git-bug cfb5edb: plus the provisioning deadline, because the
    // kubelet counts from the Pod's start and the timeout from the step's.
    assert_eq!(
        pod.spec.as_ref().unwrap().active_deadline_seconds,
        Some(i64::from(
            DEFAULT_STEP_TIMEOUT_SECS + scarab_engine::PROVISIONING_DEADLINE_SECS
        )),
    );
    // Authored `timeout:` overrides it (ADR-0047).
    let mut spec = busybox();
    spec.timeout_seconds = Some(120);
    let pod = build_pod(
        "scarab-x",
        "ns",
        &step,
        &spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    );
    assert_eq!(
        pod.spec.as_ref().unwrap().active_deadline_seconds,
        Some(i64::from(120 + scarab_engine::PROVISIONING_DEADLINE_SECS))
    );
}
