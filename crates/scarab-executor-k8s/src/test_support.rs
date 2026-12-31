//! Builders the unit tests across the crate share: a step, its spec, and the
//! Pod Scarab builds for it.

use crate::names::STEP_CONTAINER;
use crate::placement::PlacementConfig;
use crate::pod::workspace::DEFAULT_STEP_TIMEOUT_SECS;
use crate::pod::{build_pod, ResultsEgress, WorkspaceFetch};
use k8s_openapi::api::core::v1::{Container, Pod};
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, RunId, StepId, StepRun, StepSpec, StepStatus, Timestamp,
};

pub(crate) fn step_with_attempt(run: &str, step: &str, attempt: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId(run.into()),
        step: StepId(step.into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId(attempt.into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

pub(crate) fn busybox() -> StepSpec {
    StepSpec {
        image: "busybox:latest".into(),
        command: vec!["echo".into(), "hi".into()],
        env: vec![("FOO".into(), "bar".into())],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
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
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: vec![],
        uses: vec![],
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}

pub(crate) fn profile(name: &str, k8s: serde_json::Value) -> scarab_pipeline::PlacementProfile {
    scarab_pipeline::PlacementProfile {
        name: name.into(),
        default: false,
        k8s: Some(k8s),
        registry_auth_only: false,
        privileged_only: false,
        allow_fork_code: None,
        only_for: None,
    }
}

pub(crate) fn pod_for(spec: &StepSpec) -> Pod {
    let step = step_with_attempt("run-1", "s", "a1");
    build_pod(
        "scarab-x",
        "ns",
        &step,
        spec,
        None,
        DEFAULT_STEP_TIMEOUT_SECS,
        false,
        None,
    )
}

/// A registry with `ecr-push`, a profile that carries a registry
/// credential (a ServiceAccount with a push role), marked
/// `registry_auth_only`.
pub(crate) fn with_push_profile() -> PlacementConfig {
    let mut push = profile(
        "ecr-push",
        serde_json::json!({"spec": {"serviceAccountName": "ecr-pusher"}}),
    );
    push.registry_auth_only = true;
    PlacementConfig {
        profiles: vec![push],
        ..Default::default()
    }
}

/// The fullest step Pod: the results sidecar, the workspace fetcher and
/// drain, and the workspace volumes and mounts on the step container.
pub(crate) fn full_pod_for(spec: &StepSpec) -> Pod {
    let egress = ResultsEgress {
        base_url: "http://scarab-server".into(),
        token_secret: b"secret".to_vec(),
        sidecar_image: "ghcr.io/acme/scarab-sidecar:1".into(),
    };
    let step = step_with_attempt("run-1", "s", "a1");
    build_pod(
        "scarab-x",
        "ns",
        &step,
        spec,
        Some(&egress),
        DEFAULT_STEP_TIMEOUT_SECS,
        true,
        Some(&sample_fetch()),
    )
}

pub(crate) fn full_spec() -> StepSpec {
    let mut spec = busybox();
    spec.workspace_inputs = vec!["tree-a".into()];
    spec
}

pub(crate) fn step_container(ps: &k8s_openapi::api::core::v1::PodSpec) -> &Container {
    ps.containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)
        .expect("step container")
}

pub(crate) fn init_names(ps: &k8s_openapi::api::core::v1::PodSpec) -> Vec<String> {
    ps.init_containers
        .iter()
        .flatten()
        .map(|c| c.name.clone())
        .collect()
}

/// The ADR-0061 workspace service, as a Step Pod is told about it.
pub(crate) fn sample_fetch() -> WorkspaceFetch {
    WorkspaceFetch {
        url: "http://scarab-workspace".into(),
        token_secret: b"ws-secret".to_vec(),
        fetcher_image: "ghcr.io/acme/scarab-wsfetch:test".into(),
        helper_resources: scarab_pipeline::Resources::default(),
        cache_home: None,
    }
}

pub(crate) fn sandbox_config() -> scarab_engine::SandboxConfig {
    scarab_engine::SandboxConfig {
        sandbox: scarab_pipeline::Sandbox::RootlessBuildkit,
        org: "acme".into(),
        library: "ab".repeat(32),
    }
}

// ------------------------------------------------------------------
// ADR-0042 / judge-b23 J1: `Succeeded` is withheld while the
// results-egress sidecar's drain is in flight, on workspace and
// non-workspace Pods alike — the engine completes DeploymentRequests from
// the STORED results at `Succeeded`, and the sidecar's POST commits them.
// ------------------------------------------------------------------

/// A fixed wall clock for the pure verdict functions. The fixture Pods
/// carry no `finishedAt` unless a test sets one (`step_finished_at`), so
/// at `NOW` no results-drain bound applies to them.
pub(crate) const NOW: i64 = 1_800_000_000;
