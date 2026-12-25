//! In-memory stores of the rules an org sets: its Environments' governance,
//! its Policies and its own settings.

/// `EnvironmentGovernanceStore`, with a helper that seeds one Project's
/// overlay.
mod environments;
/// The Fork Run approval and the leak check limits.
mod org_settings;
/// `PolicyStore`, with the Postgres adapter's versioning, name and
/// concurrency rules.
mod policies;

pub use environments::{environment_id_for, InMemoryEnvironmentGovernance};
pub use org_settings::{InMemoryForkRunApproval, InMemoryLeakCheckLimits};
pub use policies::InMemoryPolicies;
