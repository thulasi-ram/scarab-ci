//! What the step-up handlers read: the step-up policy and its service, the
//! clock, and the identity and role-binding stores. The
//! state layer builds it from the server's state.

use std::sync::Arc;

use scarab_engine::Clock;
use scarab_identity::{IdentityStore, RbacStore};

use crate::auth::{AuthPorts, AuthState, AuthStores};
use crate::step_up::StepUpPolicy;

/// The step-up slice of the server's state.
#[derive(Clone)]
pub(crate) struct StepUpState {
    pub(crate) auth: AuthStores,
    pub(crate) clock: Arc<dyn Clock>,
    /// Off, or enforced by its service.
    pub(crate) step_up: StepUpPolicy,
    pub(crate) identities: Option<Arc<dyn IdentityStore>>,
    pub(crate) rbac: Option<Arc<dyn RbacStore>>,
}

impl AuthState for StepUpState {
    fn auth_ports(&self) -> AuthPorts<'_> {
        self.auth.auth_ports()
    }
}
