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
use std::sync::{Arc, Mutex};

use scarab_forge::ForgeConnection;
use scarab_forge_github::{AppCallError, GithubAppClient};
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
) -> Result<GithubAppClient, ServerKeyError> {
    let server_conn = ForgeConnection {
        credential_ref: crate::base::orgs::GITHUB_APP_CREDENTIAL_REF.into(),
        ..conn.clone()
    };
    let pem = resolve_connection_credential(overrides, secrets, &server_conn)
        .await
        .map_err(ServerKeyError::Secret)?;
    let pem = String::from_utf8(pem).map_err(|_| ServerKeyError::NotUtf8)?;
    Ok(app_client(api_base, app_id, pem))
}

/// Why the server App's key could not be read.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ServerKeyError {
    #[error("{0}")]
    Secret(SecretError),
    /// The stored key is not text, so it cannot be a PEM key.
    #[error("the server App's key is not UTF-8")]
    NotUtf8,
}

/// A client acting as the App `asked` names. A key that cannot be read is
/// logged in full; the caller gets a fixed sentence, since an org admin is
/// not the operator of the server's secret store.
async fn minting_client(
    asked: MintedInstallation,
    conn: &ForgeConnection,
    overrides: &CredentialOverrides,
    secrets: Option<&dyn SecretProvider>,
    api_base: &str,
) -> Result<GithubAppClient, &'static str> {
    let client = if asked.server_app {
        server_app_client(overrides, secrets, conn, api_base, asked.app_id)
            .await
            .map_err(|e| e.to_string())
    } else {
        match secrets {
            Some(secrets) => AppSecrets::of(secrets, asked.app_id)
                .client(api_base)
                .await
                .map_err(|e| e.to_string()),
            None => Err("no secret store is configured".to_string()),
        }
    };
    client.map_err(|e| {
        tracing::warn!(
            connection = %conn.id,
            app = asked.app_id,
            error = %e,
            "installation check: the GitHub App's private key could not be read"
        );
        "could not read the App's private key"
    })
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

/// How long a check's answer is reused before GitHub is asked again: a page
/// reloaded in a loop costs one call a minute, not one per load, on an App
/// quota every org's token requests share.
pub(crate) const REUSE_MS: i64 = 60_000;

/// Ask GitHub, with the key of the App `asked` names, about its
/// installation. Error text from the secret store or from GitHub goes to
/// the server log; [`InstallationReach::Unknown`] carries a fixed sentence
/// per kind of failure.
pub(crate) async fn check(
    asked: MintedInstallation,
    conn: &ForgeConnection,
    overrides: &CredentialOverrides,
    secrets: Option<&dyn SecretProvider>,
    api_base: &str,
) -> InstallationReach {
    let client = match minting_client(asked, conn, overrides, secrets, api_base).await {
        Ok(client) => client,
        Err(why) => return InstallationReach::Unknown(why.into()),
    };
    let e = match client.installation(asked.installation_id).await {
        Ok(Some(_)) => return InstallationReach::Reachable,
        Ok(None) => return InstallationReach::NotFound,
        Err(e) => e,
    };
    tracing::warn!(
        connection = %conn.id,
        app = asked.app_id,
        installation = asked.installation_id,
        error = %e,
        "installation check: GitHub could not be asked"
    );
    InstallationReach::Unknown(match e {
        AppCallError::Refused { status, .. } => format!("GitHub answered {status}"),
        AppCallError::Unknown(_) => "GitHub did not answer, or answered with a server error".into(),
        AppCallError::Key(_) => "the App's private key is not a valid RSA key".into(),
    })
}

/// The last check per connection id, on this replica, and one lock per
/// connection id so a burst of requests asks GitHub once.
#[derive(Default)]
pub(crate) struct InstallationChecks {
    last: Mutex<HashMap<String, InstallationCheck>>,
    flights: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl InstallationChecks {
    /// The lock a check of `connection_id` holds while it asks GitHub: the
    /// requests that wait on it then find the answer through
    /// [`recent`](Self::recent). One entry per connection id ever checked
    /// on this replica.
    pub(crate) fn flight(&self, connection_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(connection_id.to_string())
            .or_default()
            .clone()
    }

    pub(crate) fn record(&self, connection_id: &str, check: InstallationCheck) {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(connection_id.to_string(), check);
    }

    /// The last check of `connection_id` for `asked`, when it is younger
    /// than [`REUSE_MS`] at `now` (unix ms).
    pub(crate) fn recent(
        &self,
        connection_id: &str,
        asked: MintedInstallation,
        now: i64,
    ) -> Option<InstallationCheck> {
        self.last(connection_id, asked)
            .filter(|c| now.saturating_sub(c.checked_at) < REUSE_MS)
    }

    /// The last check of `connection_id`, when it asked about the same
    /// installation and App as `now`: one made before the connection moved
    /// to another App says nothing about it.
    pub(crate) fn last(
        &self,
        connection_id: &str,
        now: MintedInstallation,
    ) -> Option<InstallationCheck> {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(connection_id)
            .filter(|c| c.asked == now)
            .cloned()
    }
}
