//! The top layer: what the process serves. The route list of the main API,
//! the CredentialBroker listener, and the drivers a converged server runs.

/// ADR-0072: the CredentialBroker's plugin-facing router — its own listener,
/// not part of the public API.
pub mod broker;
pub mod converged;
pub mod openapi;
pub mod router;
pub(crate) mod routes;
