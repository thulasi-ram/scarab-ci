//! Governance features the launch path, Plugins and the handlers all read:
//! installed libraries, org Environments, and the rules a gate release must
//! meet.

/// What a gate release must meet.
pub(crate) mod gate_rules;
pub mod libraries;
/// ADR-0071: an org-level Environment's protection rules, checked.
pub mod org_environments;
/// The refusal sentences admission, a dispatch and a gate release answer with.
pub(crate) mod refusal;
/// What the governance handlers read of the server's state.
pub(crate) mod state;
