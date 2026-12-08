//! GitHub Apps an Org registered (git-bug 0765b19), server side: where an
//! App's key and webhook secrets are kept, how a delivery that names the
//! App is verified, and the client that acts as the App.
//!
//! The material lives in the reserved `_forge` scope under handles made
//! from the App id. No connection-derived handle (`{id}-credential`,
//! `{id}-webhook-secret`) ends like these, whatever a config-declared
//! connection is called, and `/v1/secrets` reaches `_forge` only for a
//! global admin.

use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};

use crate::base::orgs::FORGE_CREDENTIALS_ORG;

/// How long the previous webhook secret still verifies after a rotation
/// GitHub confirmed: deliveries GitHub signed before it took the new one.
pub(crate) const PREVIOUS_HOOK_SECRET_MS: i64 = 10 * 60 * 1000;

/// How long a replica answers an App's deliveries with the secrets it read,
/// without reading them again (a delivery that does not verify reads them
/// again at once).
const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Apps whose secrets the cache holds at most; past it the cache starts
/// again empty.
const CACHE_CAP: usize = 256;

/// Random bytes in a webhook secret (sent hex-encoded).
const SECRET_BYTES: usize = 32;

fn scope() -> SecretScope {
    SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.to_string(),
    }
}

fn key_handle(app_id: u64) -> String {
    format!("github-app-{app_id}-key")
}

fn hook_handle(app_id: u64) -> String {
    format!("github-app-{app_id}-hook-hmac")
}

fn previous_hook_handle(app_id: u64) -> String {
    format!("github-app-{app_id}-hook-hmac-previous")
}

async fn read(secrets: &dyn SecretProvider, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
    match secrets.get(&scope(), key).await {
        Ok(secret) => Ok(Some(secret.value).filter(|v| !v.is_empty())),
        Err(SecretError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

async fn write(secrets: &dyn SecretProvider, key: String, value: &[u8]) -> Result<(), SecretError> {
    secrets
        .put(
            &scope(),
            Secret {
                key,
                value: value.to_vec(),
            },
        )
        .await
}

/// The private key (PEM) of registered App `app_id`.
pub(crate) async fn app_key(
    secrets: &dyn SecretProvider,
    app_id: u64,
) -> Result<Vec<u8>, SecretError> {
    read(secrets, &key_handle(app_id))
        .await?
        .ok_or(SecretError::NotFound)
}

/// Store App `app_id`'s private key, over the one stored.
pub(crate) async fn put_app_key(
    secrets: &dyn SecretProvider,
    app_id: u64,
    pem: &str,
) -> Result<(), SecretError> {
    write(secrets, key_handle(app_id), pem.as_bytes()).await
}

/// Store `secret` as App `app_id`'s webhook secret. The one it replaces
/// becomes the previous secret, unless `keep_previous`: a rotation GitHub
/// did not confirm left the previous secret as the one GitHub may still
/// sign with, and a second rotation must not drop it.
pub(crate) async fn rotate_hook_secret(
    secrets: &dyn SecretProvider,
    app_id: u64,
    secret: &str,
    keep_previous: bool,
) -> Result<(), SecretError> {
    if !keep_previous {
        if let Some(current) = read(secrets, &hook_handle(app_id)).await? {
            write(secrets, previous_hook_handle(app_id), &current).await?;
        }
    }
    write(secrets, hook_handle(app_id), secret.as_bytes()).await
}

/// Remove App `app_id`'s key and webhook secrets; one already gone is not
/// an error.
pub(crate) async fn delete_app_secrets(
    secrets: &dyn SecretProvider,
    app_id: u64,
) -> Result<(), SecretError> {
    for key in [
        key_handle(app_id),
        hook_handle(app_id),
        previous_hook_handle(app_id),
    ] {
        match secrets.delete(&scope(), &key).await {
            Ok(()) | Err(SecretError::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A new webhook secret: [`SECRET_BYTES`] from the operating system's
/// generator, hex-encoded.
pub(crate) fn new_hook_secret() -> String {
    use std::fmt::Write;
    let mut bytes = [0u8; SECRET_BYTES];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// The secrets a delivery that names a registered App is verified with.
#[derive(Clone)]
pub(crate) struct AppHookSecrets {
    current: Option<Vec<u8>>,
    previous: Option<Vec<u8>>,
    /// Until when (unix ms) `previous` verifies.
    previous_until: Option<i64>,
}

impl AppHookSecrets {
    /// Whether `body` is signed (`signature`) with the App's secret, or with
    /// its previous one while that still verifies at `now` (unix ms).
    pub(crate) fn verify(&self, body: &[u8], signature: Option<&str>, now: i64) -> bool {
        let current = self
            .current
            .as_deref()
            .is_some_and(|s| scarab_forge_github::verify_signature(s, body, signature).is_ok());
        let previous = self.previous_until.is_some_and(|until| until > now)
            && self
                .previous
                .as_deref()
                .is_some_and(|s| scarab_forge_github::verify_signature(s, body, signature).is_ok());
        current || previous
    }
}

/// App `app`'s webhook secrets, as stored now.
pub(crate) async fn read_hook_secrets(
    secrets: &dyn SecretProvider,
    app: &scarab_forge::RegisteredGithubApp,
) -> Result<AppHookSecrets, SecretError> {
    Ok(AppHookSecrets {
        current: read(secrets, &hook_handle(app.app_id)).await?,
        previous: read(secrets, &previous_hook_handle(app.app_id)).await?,
        previous_until: app.previous_hook_secret_until,
    })
}

/// The webhook secrets of registered Apps this replica read in the last
/// [`CACHE_TTL`]: a post to `/webhooks/github` naming an App is
/// unauthenticated until its signature is checked, and each one would read
/// the App and decrypt its secrets. Only an App found is kept. A rotation on
/// another replica is seen at once: a delivery that does not verify against
/// what is cached reads the App again before it is refused.
#[derive(Clone, Default)]
pub(crate) struct AppHookSecretCache {
    entries: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<u64, (AppHookSecrets, std::time::Instant)>>,
    >,
}

impl AppHookSecretCache {
    /// App `app_id`'s secrets, as read less than the TTL ago.
    pub(crate) fn get(&self, app_id: u64) -> Option<AppHookSecrets> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&app_id)
            .filter(|(_, at)| at.elapsed() < CACHE_TTL)
            .map(|(secrets, _)| secrets.clone())
    }

    pub(crate) fn put(&self, app_id: u64, secrets: AppHookSecrets) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= CACHE_CAP && !entries.contains_key(&app_id) {
            entries.clear();
        }
        entries.insert(app_id, (secrets, std::time::Instant::now()));
    }

    pub(crate) fn forget(&self, app_id: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(&app_id);
    }
}

/// A client acting as App `app_id` with private key `pem`, against the
/// GitHub API at `api_base`.
pub(crate) fn app_client(
    api_base: &str,
    app_id: u64,
    pem: String,
) -> scarab_forge_github::GithubAppClient {
    scarab_forge_github::GithubAppClient::new(
        api_base,
        scarab_forge_github::GithubApp {
            app_id: app_id.to_string(),
            private_key_pem: pem,
        },
    )
}

/// The client of registered App `app_id`, with the key the store holds.
pub(crate) async fn stored_app_client(
    secrets: &dyn SecretProvider,
    api_base: &str,
    app_id: u64,
) -> Result<scarab_forge_github::GithubAppClient, SecretError> {
    let pem = String::from_utf8(app_key(secrets, app_id).await?)
        .map_err(|_| SecretError::Backend("a GitHub App key is not UTF-8".into()))?;
    Ok(app_client(api_base, app_id, pem))
}
