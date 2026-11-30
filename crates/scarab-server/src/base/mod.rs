//! The base layer: modules that every other layer may use and that use none
//! of them.

/// A Plugin endpoint's address: its canonical URL and that URL read back.
pub mod endpoint_address;
/// Org names and scopes: which names are reserved, the RBAC scope of an org
/// or a repo, and a typed subject resolved to a Principal.
pub mod orgs;
/// Facts read back from a stored Run: what triggered it, whether that was
/// fork code, and the wire names of its statuses.
pub mod run_facts;
