//! Forge connections in the base layer: the connections declared in
//! configuration and how a connection's credential is resolved
//! ([`connections_config`]), the forge port that routes each repository to
//! its connection's adapter ([`router`]), each Forgejo connection's own
//! webhook secret ([`webhook_secrets`]), and the key and webhook secrets of
//! the GitHub Apps Orgs registered ([`github_apps`]).

pub mod connections_config;
/// The GitHub Apps Orgs registered: their secrets and the App client.
pub(crate) mod github_apps;
pub mod router;
/// Each Forgejo connection's own webhook secret.
pub(crate) mod webhook_secrets;
