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

use scarab_forge::ForgeError;

/// What someone who can read a repository is told of `e`. The text of a
/// failed call can hold the forge's answer, its address or a store's error,
/// so it goes to the server's log only.
pub(crate) fn shown_words(e: &ForgeError) -> String {
    match e {
        ForgeError::Api(_) | ForgeError::Forbidden(_) => {
            "Scarab could not read the repository. An operator finds the error in the server's log"
                .to_string()
        }
        ForgeError::RateLimited { .. } => "the forge rate-limited Scarab".to_string(),
        own => own.to_string(),
    }
}

/// [`shown_words`] of `e`, with `e` written to the log.
pub(crate) fn logged_words(e: &ForgeError) -> String {
    tracing::warn!(error = %e, "a request could not read a repository from its forge");
    shown_words(e)
}
