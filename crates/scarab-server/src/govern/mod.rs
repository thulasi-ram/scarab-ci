//! Governance features the launch path, Plugins and the handlers all read:
//! installed libraries, org Environments, whether a gate may release and what
//! Policies say of it, and the sentences a refusal is told in.

/// What repositories set differently from their org, and in which direction.
pub(crate) mod differences;
/// Whether a gate may release by request now, and the reason a fail
/// verdict gives.
pub(crate) mod gate_release;
pub mod libraries;
/// ADR-0071: an org-level Environment's protection rules, checked.
pub mod org_environments;
/// What an org's and a Project's Policies say of a gate's release.
pub(crate) mod policy_checkpoints;
/// The refusal sentences admission, a dispatch and a gate release answer with.
pub(crate) mod refusal;
/// What the governance handlers read of the server's state.
pub(crate) mod state;
