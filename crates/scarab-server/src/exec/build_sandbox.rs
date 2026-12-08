//! The startup check of BuildKit's process sandbox (git-bug dfa1b5f): the
//! server asks the API server, with a dry-run create of a build step's Pod,
//! whether it would store the Pod with `hostUsers: false` and `procMount:
//! Unmasked`. The answer only warns: a log line, and a notice org admins see
//! on the app's banner ([`BuildSandboxWarning`]). Build steps get the
//! sandbox unless the operator turned it off, whatever the check said.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use scarab_executor_k8s::{K8sExecutor, ProcessSandboxCheck};

/// How long the check waits for the API server's answer.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// What org admins are told about BuildKit's process sandbox: set when this
/// replica's startup check found the cluster cannot run it. Empty until the
/// check has answered, and when it found nothing to say.
#[derive(Clone, Default)]
pub struct BuildSandboxWarning(Arc<RwLock<Option<String>>>);

impl BuildSandboxWarning {
    /// The warning, if the check found the cluster cannot run the sandbox.
    pub fn current(&self) -> Option<String> {
        self.0.read().map(|w| w.clone()).unwrap_or_default()
    }

    fn set(&self, warning: Option<String>) {
        if let Ok(mut w) = self.0.write() {
            *w = warning;
        }
    }
}

/// Run the check with `exec`, the executor that launches build steps, log
/// what it found, and keep the warning in `warning`. Changes nothing else.
pub async fn check_at_startup(exec: &K8sExecutor, warning: &BuildSandboxWarning) {
    let check = exec.check_process_sandbox(CHECK_TIMEOUT).await;
    match &check {
        ProcessSandboxCheck::Off => {}
        ProcessSandboxCheck::Kept => tracing::info!(
            "build sandbox: the API server keeps hostUsers: false and procMount: Unmasked on a \
             build step's Pod. Whether the nodes can run it is known only when a build step \
             runs: a node that cannot fails the step with a message naming \
             scarab.build.processSandbox"
        ),
        ProcessSandboxCheck::Unsupported(why) => tracing::warn!(
            reason = %why,
            "build sandbox: every build step will fail on this cluster until it runs Pods in \
             user namespaces, or scarab.build.processSandbox is \"off\""
        ),
        ProcessSandboxCheck::Unknown(why) => tracing::warn!(
            error = %why,
            "build sandbox: could not check whether the API server keeps a build step's Pod in \
             a user namespace of its own; build steps run with BuildKit's process sandbox, and \
             one the cluster cannot run fails with a message naming scarab.build.processSandbox"
        ),
    }
    warning.set(check.warning().map(str::to_string));
}
