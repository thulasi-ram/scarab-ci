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

use scarab_forge::{ForgeError, RegistryError};

/// What someone who can read a repository is told of `e`. The text of a
/// failed call can hold the forge's answer, its address or a store's error,
/// so it goes to the server's log only.
pub(crate) fn shown_words(e: &ForgeError) -> String {
    call_words(e, READ_REPOSITORY)
}

const READ_REPOSITORY: &str = "read the repository";

/// What a person is told of `e`, the failure of a call that was to `doing`.
fn call_words(e: &ForgeError, doing: &str) -> String {
    match e {
        ForgeError::Api(_) => {
            format!("Scarab could not {doing}. An operator finds the error in the server's log")
        }
        ForgeError::Forbidden(_) => {
            "the forge refused Scarab's access to the repository".to_string()
        }
        ForgeError::RateLimited { .. } => "the forge rate-limited Scarab".to_string(),
        own => own.to_string(),
    }
}

/// [`shown_words`] of `e`, with `e` written to the log.
pub(crate) fn logged_words(e: &ForgeError) -> String {
    logged_call(e, READ_REPOSITORY)
}

/// What a person is told of `e`, the failure of a call that was to `doing`
/// ("list the connection's repositories"), with `e` written to the log.
pub(crate) fn logged_call(e: &ForgeError, doing: &str) -> String {
    tracing::warn!(error = %e, doing, "a call to a forge failed");
    call_words(e, doing)
}

/// What a person is told of `e`: a refusal in its own words, and a store's
/// error as a sentence, with its text in the log.
pub(crate) fn registry_words(e: &RegistryError) -> String {
    match e {
        RegistryError::Store(_) => {
            tracing::error!(error = %e, "the connection registry failed");
            "the connections could not be read or changed. An operator finds the error in the \
             server's log"
                .to_string()
        }
        refused => refused.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a forge that refuses Scarab shown as one that did not answer,
    /// and the text of either shown to a reader.
    #[test]
    fn a_refused_repository_does_not_read_as_an_outage() {
        let refused = shown_words(&ForgeError::Forbidden("needs `members: read`".into()));
        assert_eq!(
            refused,
            "the forge refused Scarab's access to the repository"
        );
        let failed = shown_words(&ForgeError::Api("http://forge.internal: reset".into()));
        assert!(
            failed.starts_with("Scarab could not read the repository."),
            "{failed}"
        );
        assert!(!failed.contains("internal"), "{failed}");
    }
}
