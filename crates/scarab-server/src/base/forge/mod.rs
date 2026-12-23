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

/// What a person is told of `e`, the failure of a call that was to `doing`:
/// what the router or an adapter says in Scarab's words, a refusal's status
/// with what to fix, else that the log has it. Never the forge's body.
fn call_words(e: &ForgeError, doing: &str) -> String {
    if let Some(why) = router::not_asked_reason(e) {
        return format!("Scarab could not {doing}: {why}");
    }
    match e {
        ForgeError::Api(_) => match e.refused_status() {
            Some(status) => format!(
                "Scarab could not {doing}: the forge answered {status}: {}",
                match status {
                    401 => "it refused the connection's credential",
                    403 => "the connection's credential lacks a permission this needs",
                    _ => "not found, or the connection's credential cannot see it",
                }
            ),
            None => {
                format!("Scarab could not {doing}. An operator finds the error in the server's log")
            }
        },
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

    /// Kills: a refused credential shown as an outage, the forge's body or
    /// address shown to a reader, and Scarab's own reasons hidden.
    #[test]
    fn a_refusal_says_what_to_fix_and_never_shows_the_body() {
        let api = |text: &str| shown_words(&ForgeError::Api(text.into()));
        assert_eq!(
            api("401 Unauthorized: {\"message\":\"Bad credentials\"}"),
            "Scarab could not read the repository: the forge answered 401: it refused the \
             connection's credential"
        );
        assert_eq!(
            api("http://forge.internal: reset"),
            "Scarab could not read the repository. An operator finds the error in the server's log"
        );
        let own = router::not_asked("connection `gh` names GitHub App 7, which is not registered");
        assert!(shown_words(&own).contains("GitHub App 7, which is not registered"));
        let scope = shown_words(&ForgeError::Forbidden("needs `members: read`".into()));
        assert!(scope.contains("`members: read`"), "{scope}");
    }
}
