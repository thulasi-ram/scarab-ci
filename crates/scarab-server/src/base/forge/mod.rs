//! Forge connections in the base layer: the connections declared in
//! configuration and how a connection's credential is resolved
//! ([`connections_config`]), the forge port that routes each repository to
//! its connection's adapter ([`router`]), and each Forgejo connection's own
//! webhook secret ([`webhook_secrets`]).

pub mod connections_config;
pub mod router;
/// Each Forgejo connection's own webhook secret.
pub(crate) mod webhook_secrets;
