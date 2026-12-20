//! Whether the GitHub App a connection mints with can reach the
//! installation the connection names (git-bug 1a98a32).
//!
//! A connection whose installation belongs to another App resolves its
//! credential (the App's key is there) while every installation-token mint
//! answers 404. The check asks GitHub, with the minting App's JWT,
//! `GET /app/installations/{id}`; the last answer per connection is kept on
//! this replica so the connection list can show it without a GitHub call
//! per row.

use std::collections::HashMap;
use std::sync::Mutex;

use scarab_forge::ForgeConnection;
use scarab_forge_github::GithubAppClient;
use scarab_secrets::{SecretError, SecretProvider};

use super::connections_config::{resolve_connection_credential, CredentialOverrides};
use super::github_apps::{app_client, AppSecrets};

/// The installation a GitHub connection names and the App it mints with,
/// or `None` for a connection with no installation or no App (token mode,
/// Forgejo).
pub(crate) fn minted_installation(
    conn: &ForgeConnection,
    server_app: Option<u64>,
) -> Option<MintedInstallation> {
    if conn.kind != scarab_forge::ForgeKind::GitHub {
        return None;
    }
    let installation_id = conn
        .installation_id
        .or_else(|| scarab_forge::installation_id_of(&conn.id))?;
    let (app_id, server_app) = match scarab_forge::github_app_of(conn) {
        Some(app) => (app, false),
        None => (server_app?, true),
    };
    Some(MintedInstallation {
        installation_id,
        app_id,
        server_app,
    })
}

/// An installation and the App asked about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MintedInstallation {
    pub installation_id: u64,
    pub app_id: u64,
    /// The App is the server's own (`SCARAB_GITHUB_APP_ID`).
    pub server_app: bool,
}

/// A client acting as the server's own App `app_id`, with the key the
/// deployment or the secret store holds for it: the credential of `conn`
/// as a connection of the server's App.
pub(crate) async fn server_app_client(
    overrides: &CredentialOverrides,
    secrets: Option<&dyn SecretProvider>,
    conn: &ForgeConnection,
    api_base: &str,
    app_id: u64,
) -> Result<GithubAppClient, SecretError> {
    let server_conn = ForgeConnection {
        credential_ref: crate::base::orgs::GITHUB_APP_CREDENTIAL_REF.into(),
        ..conn.clone()
    };
    let pem = resolve_connection_credential(overrides, secrets, &server_conn).await?;
    let pem = String::from_utf8(pem)
        .map_err(|_| SecretError::Backend("the server App's key is not UTF-8".into()))?;
    Ok(app_client(api_base, app_id, pem))
}

/// A client acting as the App `asked` names, or why its key could not be
/// read.
pub(crate) async fn minting_client(
    asked: MintedInstallation,
    conn: &ForgeConnection,
    overrides: &CredentialOverrides,
    secrets: Option<&dyn SecretProvider>,
    api_base: &str,
) -> Result<GithubAppClient, String> {
    if asked.server_app {
        return server_app_client(overrides, secrets, conn, api_base, asked.app_id)
            .await
            .map_err(|e| format!("the server App's key could not be read: {e}"));
    }
    let secrets = secrets.ok_or("no secret store holds the App's key")?;
    AppSecrets::of(secrets, asked.app_id)
        .client(api_base)
        .await
        .map_err(|e| format!("GitHub App {}'s key could not be read: {e}", asked.app_id))
}

/// What GitHub answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InstallationReach {
    /// GitHub lists the installation as the App's.
    Reachable,
    /// GitHub answered 404 to the App: the installation is another App's,
    /// or was removed.
    NotFound,
    /// GitHub could not be asked, or answered with another error.
    Unknown(String),
}

/// One check: what was asked, the answer, and when (unix ms).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InstallationCheck {
    pub asked: MintedInstallation,
    pub reach: InstallationReach,
    pub checked_at: i64,
}

/// Ask GitHub, as the App `client` acts as, about `installation`. `client`
/// is `Err` with the reason when the App's key could not be read.
pub(crate) async fn ask(
    client: Result<GithubAppClient, String>,
    installation: u64,
) -> InstallationReach {
    let client = match client {
        Ok(client) => client,
        Err(why) => return InstallationReach::Unknown(why),
    };
    match client.installation(installation).await {
        Ok(Some(_)) => InstallationReach::Reachable,
        Ok(None) => InstallationReach::NotFound,
        Err(e) => InstallationReach::Unknown(e.to_string()),
    }
}

/// The last check per connection id, on this replica.
#[derive(Default)]
pub(crate) struct InstallationChecks(Mutex<HashMap<String, InstallationCheck>>);

impl InstallationChecks {
    pub(crate) fn record(&self, connection_id: &str, check: InstallationCheck) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(connection_id.to_string(), check);
    }

    /// The last check of `connection_id`, when it asked about the same
    /// installation and App as `now`: one made before the connection moved
    /// to another App says nothing about it.
    pub(crate) fn last(
        &self,
        connection_id: &str,
        now: MintedInstallation,
    ) -> Option<InstallationCheck> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(connection_id)
            .filter(|c| c.asked == now)
            .cloned()
    }
}
