//! GitHub Apps an Org registered for itself, and the connections that name
//! one (git-bug 0765b19).
//!
//! A server has one GitHub App of its own (`SCARAB_GITHUB_APP_ID`), and any
//! number of Apps its Orgs' admins registered. A registration belongs to one
//! Org: the connections its installations become serve that Org and no
//! other. A GitHub connection names its App in its `credential_ref`:
//! `github-app:<app id>` ([`github_app_credential_ref`]) is the key of that
//! registered App, resolved by the composition root from the App's id; any
//! other handle is the server's App (or, with no server App, a token).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::registry::{ForgeConnection, RegistryError};
use crate::ForgeKind;

/// What a connection's `credential_ref` starts with when it names a
/// registered GitHub App.
const APP_CREDENTIAL_PREFIX: &str = "github-app:";

/// The `credential_ref` of a connection of registered App `app_id`.
pub fn github_app_credential_ref(app_id: u64) -> String {
    format!("{APP_CREDENTIAL_PREFIX}{app_id}")
}

/// The registered GitHub App a credential reference names, or `None` when
/// it names none (the server's App, a token, a Forgejo credential).
pub fn github_app_of_credential_ref(credential_ref: &str) -> Option<u64> {
    let digits = credential_ref.strip_prefix(APP_CREDENTIAL_PREFIX)?;
    if digits.is_empty() || digits.len() > 18 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// The registered GitHub App connection `conn` mints with, or `None` when it
/// uses the server's App (or is not a GitHub connection).
pub fn github_app_of(conn: &ForgeConnection) -> Option<u64> {
    if conn.kind != ForgeKind::GitHub {
        return None;
    }
    github_app_of_credential_ref(&conn.credential_ref)
}

/// A GitHub App an Org admin registered for the Org. What GitHub answered
/// for its key at registration (`GET /app`) is kept for display; the key and
/// the webhook secret live in the secret store, never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredGithubApp {
    /// GitHub's id of the App. Unique on the server.
    pub app_id: u64,
    /// The Org the App serves. Its installations become connections of this
    /// Org only.
    pub org: String,
    /// The App's slug (`https://github.com/apps/<slug>`).
    pub slug: String,
    /// The App's name.
    pub name: String,
    /// The login of the account that owns the App.
    pub owner_login: String,
    /// GitHub's id of that account. While the Org has no connection that
    /// records an account id, an installation delivery is believed only for
    /// an installation on this account: a login can be renamed and taken by
    /// another account, an id cannot.
    pub owner_id: u64,
    /// The App's page on GitHub.
    pub html_url: String,
    /// Raised each time the key is replaced, so an adapter built with the
    /// previous key is built again on every replica.
    pub key_version: i64,
    /// Until when (unix ms) the previous webhook secret still verifies, after
    /// a rotation: ten minutes after GitHub confirmed it, or a day after a
    /// rotation whose outcome is not known. `None` = no previous secret is
    /// accepted.
    pub previous_hook_secret_until: Option<i64>,
    /// GitHub confirmed the App's webhook URL and secret (the last
    /// `PATCH /app/hook/config` succeeded).
    pub hook_confirmed: bool,
    /// Who registered it, and when (unix ms).
    pub registered_by: String,
    pub registered_at: i64,
    /// When the key was last replaced (unix ms), if ever.
    pub key_replaced_at: Option<i64>,
}

/// Why a registered App could not be deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubAppDelete {
    Deleted,
    /// No such App.
    Missing,
    /// These connections still name it.
    InUse(Vec<String>),
}

/// The registered GitHub Apps, beside the [`ForgeConnectionStore`](crate::ForgeConnectionStore).
/// A connection names an App only through its credential reference, and a
/// store refuses a connection that names an App it does not hold, and the
/// delete of an App a connection names.
#[async_trait]
pub trait GithubAppStore: Send + Sync {
    /// Insert `app`. `Ok(false)` when an App with its id is registered
    /// already (nothing changes).
    async fn insert_github_app(&self, app: &RegisteredGithubApp) -> Result<bool, RegistryError>;

    async fn github_app(&self, app_id: u64) -> Result<Option<RegisteredGithubApp>, RegistryError>;

    /// The Org's Apps, by id.
    async fn github_apps_of(&self, org: &str) -> Result<Vec<RegisteredGithubApp>, RegistryError>;

    /// Record a replaced key: `key_version` raised by one, `key_replaced_at`
    /// set. `false` when there is no such App.
    async fn github_app_key_replaced(&self, app_id: u64, at: i64) -> Result<bool, RegistryError>;

    /// Record the webhook state after a registration or a rotation.
    async fn set_github_app_hook(
        &self,
        app_id: u64,
        previous_hook_secret_until: Option<i64>,
        hook_confirmed: bool,
    ) -> Result<(), RegistryError>;

    /// Claim the right to rotate App `app_id`'s webhook secret until
    /// `until` (unix ms), unless another claim is held past `now`: rotations
    /// on any replica run one at a time. `false` when another holds it or
    /// there is no such App.
    async fn claim_github_app_hook(
        &self,
        app_id: u64,
        now: i64,
        until: i64,
    ) -> Result<bool, RegistryError>;

    /// Give up the claim [`claim_github_app_hook`](Self::claim_github_app_hook) took.
    async fn release_github_app_hook(&self, app_id: u64) -> Result<(), RegistryError>;

    /// Insert `conn`, a connection of a registered App, unless a connection
    /// with its id exists. `Ok(false)` when one does: nothing changes.
    async fn insert_app_connection(&self, conn: &ForgeConnection) -> Result<bool, RegistryError>;

    /// Delete the App unless a connection names it.
    async fn delete_github_app(&self, app_id: u64) -> Result<GithubAppDelete, RegistryError>;

    /// The ids of the connections that name App `app_id`.
    async fn connections_of_github_app(&self, app_id: u64) -> Result<Vec<String>, RegistryError>;

    /// Point connection `id` at registered App `app_id`, or at the server's
    /// App (`None`, credential reference `server_credential_ref`). The only
    /// write that changes which App a connection names: writing a
    /// connection keeps the App of one that exists.
    async fn set_connection_github_app(
        &self,
        id: &str,
        app_id: Option<u64>,
        server_credential_ref: &str,
    ) -> Result<(), RegistryError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_credential_ref_names_a_registered_app_only_in_its_own_shape() {
        assert_eq!(
            github_app_of_credential_ref(&github_app_credential_ref(42)),
            Some(42)
        );
        for other in [
            "github-app",
            "github-app:",
            "github-app:x1",
            "github-app:1 ",
            "github-app:1234567890123456789",
            "forgejo-1-credential",
        ] {
            assert_eq!(github_app_of_credential_ref(other), None, "{other}");
        }
    }
}
