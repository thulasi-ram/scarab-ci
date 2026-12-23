//! The base layer: modules that every other layer may use and that use none
//! of them.

/// Who an Environment's approvers are, people and groups of them, and
/// whether an approval counts.
pub(crate) mod approvers;
/// The wall clock production wires.
pub mod clock;
pub mod config;
/// The error every handler answers with.
pub mod error;
/// Forge connections: the config-declared ones and their credentials, the
/// router that picks a connection's adapter, and each Forgejo connection's
/// webhook secret.
pub mod forge;
pub mod library_fetch;
/// How the process uses glibc's allocator: two arenas, and freed memory
/// handed back after the CAS GC pass.
pub mod malloc;
pub mod metrics;
pub mod oauth;
/// Org names and scopes: which names are reserved, the RBAC scope of an org
/// or a repo, and a typed subject resolved to a Principal.
pub mod orgs;
pub mod people;
pub(crate) mod policy_checkpoints;
/// Facts read back from a stored Run: what triggered it, whether that was
/// fork code, and the wire names of its statuses.
pub mod run_facts;
/// The name of this process's Postgres sessions.
pub mod session;
pub mod text;
