//! The base layer: modules that every other layer may use and that use none
//! of them.

/// The wall clock production wires.
pub mod clock;
pub mod config;
pub mod connections_config;
/// A Plugin endpoint's address: its canonical URL and that URL read back.
pub mod endpoint_address;
/// The error every handler answers with.
pub mod error;
pub mod forge_router;
/// The converged driver's health, which `/livez` reads.
pub mod health;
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
pub mod step_path;
