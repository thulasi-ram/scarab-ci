//! The server's startup check of BuildKit's process sandbox (git-bug
//! dfa1b5f): would the API server store a build step's Pod with
//! `hostUsers: false` and `procMount: Unmasked`? The answer only warns. A
//! build step gets the sandbox unless the operator turned it off, whatever
//! the check said, and a cluster that cannot run it fails the step with a
//! message naming the setting.

use std::time::Duration;

use k8s_openapi::api::core::v1::Pod;
use scarab_engine::{RunId, SandboxConfig, StepId, StepRun, StepSpec, StepStatus};

use super::K8sExecutor;
use crate::admission::dry_run_stored;
use crate::overlay::apply_placement;
use crate::pod::build_pod;
use crate::pod::process_sandbox::{
    api_refusal, process_sandbox_refusal, with_buildkit_process_sandbox, SandboxCheck,
};
use crate::status::with_unschedulable_grace;

/// The image the checked Pod names. A dry run pulls nothing; it is the
/// image the build library's build step runs, so an admission policy that
/// lists images answers as it would for a build step.
const CHECK_IMAGE: &str = "moby/buildkit:rootless";

/// The checked Pod's name. A fixed one, since a dry run stores nothing: the
/// chart's admission policy refuses a Pod whose Secret volumes are not named
/// after the Pod, which they are not once the API server completes a
/// `generateName`.
const CHECK_POD_NAME: &str = "scarab-sandbox-check";

/// What the startup check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessSandboxCheck {
    /// The operator turned the sandbox off: nothing was asked.
    Off,
    /// The API server would store a build step's Pod with the sandbox's
    /// fields. Whether the nodes can run it is not known until one does.
    Kept,
    /// The API server would store the Pod without them, refuses it, or the
    /// operator's placement conflicts with it: the sentence says which and
    /// names the setting that builds without the sandbox.
    Unsupported(String),
    /// The check could not tell: the dry run failed for another reason, or
    /// the API server did not answer in time.
    Unknown(String),
}

/// What every org's admins are told when the check found the cluster cannot
/// run the sandbox. One fixed sentence: the API server's or an admission
/// webhook's own text stays in [`ProcessSandboxCheck::Unsupported`], for the
/// server's log, since it can name the cluster's policies and objects.
const WARNING: &str = "This cluster cannot run BuildKit's process sandbox: the server's \
    startup check found that a build step's Pod would not keep `hostUsers: false` and \
    `procMount: Unmasked` here. Every build step fails until the cluster runs Pods in user \
    namespaces (Kubernetes 1.33 or later, containerd 2.0 or later with runc 1.2 or later, \
    Linux 6.3 or later on the nodes) or the operator sets the Scarab chart value \
    `scarab.build.processSandbox: \"off\"`. The server's log has the reason.";

impl ProcessSandboxCheck {
    /// What an org admin is told: only a cluster the check found cannot run
    /// the sandbox. Every build step fails there until the setting changes.
    /// The sentence is the same for every cluster; the reason is in the
    /// variant, for the log.
    pub fn warning(&self) -> Option<&'static str> {
        match self {
            Self::Unsupported(_) => Some(WARNING),
            _ => None,
        }
    }
}

impl K8sExecutor {
    /// Ask the API server, with a dry-run create (`?dryRun=All`, nothing is
    /// stored), whether it would store a build step's Pod with BuildKit's
    /// process sandbox: the Pod [`build_pod`] makes for the build library's
    /// build step, with the sandbox's fields and the operator's baseline
    /// placement. Gives up after `timeout`. Changes nothing: the caller
    /// logs the answer and shows [`ProcessSandboxCheck::warning`] to org
    /// admins.
    pub async fn check_process_sandbox(&self, timeout: Duration) -> ProcessSandboxCheck {
        if !self.buildkit_process_sandbox {
            return ProcessSandboxCheck::Off;
        }
        let pods = match self.pods() {
            Ok(pods) => pods,
            Err(e) => return ProcessSandboxCheck::Unknown(e.to_string()),
        };
        let pod = match self.sandbox_check_pod() {
            Ok(pod) => pod,
            Err(why) => return why,
        };
        match tokio::time::timeout(timeout, dry_run_stored(&pods, &pod)).await {
            Err(_) => ProcessSandboxCheck::Unknown(format!(
                "the API server did not answer a dry-run create in {} seconds",
                timeout.as_secs()
            )),
            Ok(Ok(would)) => match process_sandbox_refusal(&would, SandboxCheck::DryRun) {
                Some(why) => ProcessSandboxCheck::Unsupported(why),
                None => ProcessSandboxCheck::Kept,
            },
            Ok(Err(e)) => match api_refusal(&pod, &e) {
                Some(why) => ProcessSandboxCheck::Unsupported(why),
                None => ProcessSandboxCheck::Unknown(e.to_string()),
            },
        }
    }

    /// The Pod the check sends: a build step's, as a launch makes it, named
    /// [`CHECK_POD_NAME`]. A placement the sandbox conflicts with is the
    /// answer itself; one that fails to apply leaves the Pod without it.
    fn sandbox_check_pod(&self) -> Result<Pod, ProcessSandboxCheck> {
        let step = StepRun {
            check_lane: None,
            key: None,
            run: RunId("sandbox-check".into()),
            step: StepId("build".into()),
            status: StepStatus::Ready,
            attempts: vec![],
            needs: vec![],
            gate_kind: None,
        };
        let spec = check_spec();
        let fetch = self.workspace_fetch.as_ref();
        let workspace = self.workspace_cas.is_some() && fetch.is_some();
        let pod = build_pod(
            CHECK_POD_NAME,
            &self.namespace,
            &step,
            &spec,
            self.results_egress.as_ref(),
            self.default_step_timeout_secs,
            workspace,
            fetch,
        );
        let pod = with_buildkit_process_sandbox(pod, &spec, true);
        let pod = apply_placement(pod.clone(), &step.step.0, &spec, &self.placement).unwrap_or(pod);
        if let Some(why) = process_sandbox_refusal(&pod, SandboxCheck::Placed) {
            return Err(ProcessSandboxCheck::Unsupported(why));
        }
        Ok(with_unschedulable_grace(pod, self.unschedulable_grace_secs))
    }
}

/// The build library's build step as the check stands it in: the
/// `rootless-buildkit` sandbox and nothing else.
fn check_spec() -> StepSpec {
    StepSpec {
        image: CHECK_IMAGE.into(),
        command: vec!["true".into()],
        env: vec![],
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
        sandbox: Some(SandboxConfig {
            sandbox: scarab_pipeline::Sandbox::RootlessBuildkit,
            org: String::new(),
            library: String::new(),
        }),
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
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}
