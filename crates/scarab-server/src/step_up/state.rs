//! What the step-up handlers read: the step-up policy and its service, the
//! clock, the identity and role-binding stores, and the build sandbox notice
//! the Org summary carries. The
//! state layer builds it from the server's state.

use std::sync::Arc;

use scarab_engine::Clock;
use scarab_identity::{IdentityStore, OrgSecurityEventLog, RbacStore};

use crate::auth::{AuthPorts, AuthState, AuthStores};
use crate::step_up::StepUpPolicy;

/// The step-up slice of the server's state.
#[derive(Clone)]
pub(crate) struct StepUpState {
    pub(crate) auth: AuthStores,
    pub(crate) clock: Arc<dyn Clock>,
    /// Off, or enforced by its service.
    pub(crate) step_up: StepUpPolicy,
    /// The log the events pages read; kept with step-up off too.
    pub(crate) security_events: Option<Arc<dyn OrgSecurityEventLog>>,
    pub(crate) identities: Option<Arc<dyn IdentityStore>>,
    pub(crate) rbac: Option<Arc<dyn RbacStore>>,
    /// What the Org summary tells admins about BuildKit's process sandbox.
    pub(crate) build_sandbox_warning: crate::base::config::BuildSandboxWarning,
}

impl AuthState for StepUpState {
    fn auth_ports(&self) -> AuthPorts<'_> {
        self.auth.auth_ports()
    }
}
