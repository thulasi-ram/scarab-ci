//! The base layer: modules that every other layer may use and that use none
//! of them.

/// Whether an approval of an Environment approval gate still counts: its
/// approver holds Write on the Project and has not left the org since.
pub(crate) mod approval_standing;
/// The wall clock production wires.
pub mod clock;
/// The cloud identity signing key files: read at boot, written by
/// `scarab-server identity keygen`.
pub mod cloud_identity_keys;
pub mod config;
/// The error every handler answers with.
pub mod error;
/// Forge connections: the config-declared ones and their credentials, the
/// router that picks a connection's adapter, and each Forgejo connection's
/// webhook secret.
pub mod forge;
pub mod library_fetch;
pub mod metrics;
pub mod oauth;
pub mod oidc;
/// Org names and scopes: which names are reserved, the RBAC scope of an org
/// or a repo, and a typed subject resolved to a Principal.
pub mod orgs;
pub mod people;
pub(crate) mod policy_checkpoints;
pub(crate) mod redact;
/// Facts read back from a stored Run: what triggered it, whether that was
/// fork code, and the wire names of its statuses.
pub mod run_facts;
