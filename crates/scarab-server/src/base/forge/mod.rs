//! Forge connections in the base layer: the connections declared in
//! configuration and how a connection's credential is resolved
//! ([`connections_config`]), the forge port that routes each repository to
//! its connection's adapter ([`router`]), each Forgejo connection's own
//! webhook secret ([`webhook_secrets`]), the ids its webhook deliveries are
//! recorded under ([`delivery_ids`]), and the key and webhook secrets of
//! the GitHub Apps Orgs registered ([`github_apps`]), both kept in the
//! forge scope of the secret store ([`secret_store`]).

/// A Project's move to another connection of its Org: what the forge must
/// confirm through the new connection, before and after the Repair.
pub mod connection_move;
pub mod connections_config;
/// The ids webhook deliveries are recorded under.
pub(crate) mod delivery_ids;
/// The GitHub Apps Orgs registered: their secrets and the App client.
pub(crate) mod github_apps;
/// The forge side of a Forgejo connection's webhooks.
pub(crate) mod hooks;
/// Whether a GitHub connection's App reaches the installation it names.
pub(crate) mod installation_check;
pub mod router;
/// The forge scope of the secret store.
pub(crate) mod secret_store;
/// Each Forgejo connection's own webhook secret.
pub(crate) mod webhook_secrets;
