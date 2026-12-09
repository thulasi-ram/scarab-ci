//! What org admins are told about BuildKit's process sandbox (git-bug
//! dfa1b5f): a notice about the `scarab.build.processSandbox` setting,
//! written by the startup check ([`crate::exec::build_sandbox`]) and read
//! by the Org summary.

use std::sync::{Arc, RwLock};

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

    /// Keep what the startup check found.
    pub(crate) fn set(&self, warning: Option<String>) {
        if let Ok(mut w) = self.0.write() {
            *w = warning;
        }
    }
}
