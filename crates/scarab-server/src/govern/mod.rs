//! Governance features the launch path, Plugins and the handlers all read:
//! installed libraries, org Environments, and the rules a gate release must
//! meet.

/// What a gate release must meet, and the refusal sentences it shares with
/// admission.
pub(crate) mod gate_rules;
pub mod libraries;
/// ADR-0071: the minimal org-level Environment — its admin/read API.
pub mod org_environments;
/// What the governance handlers read of the server's state.
pub(crate) mod state;
