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

/// How long both webhook secrets verify after a rotation whose outcome is
/// not known (GitHub did not answer): a leaked old secret stops working
/// after a day even if no rotation is confirmed.
pub(crate) const UNCONFIRMED_HOOK_SECRET_MS: i64 = 24 * 60 * 60 * 1000;

/// How long a replica answers an App's deliveries with the secrets it read,
/// without reading them again.
const CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// How old a read must be before a delivery that does not verify against it
/// reads the App's secrets again: a flood of bad signatures reads each App
/// at most once in this time, and a rotation on another replica is seen
/// within it.
pub(crate) const REREAD_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

/// How long an App id found unregistered is answered from memory.
const UNKNOWN_TTL: std::time::Duration = std::time::Duration::from_secs(30);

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

/// App `app_id`'s webhook secrets as stored: the current one and the
/// previous one.
pub(crate) async fn hook_secrets_stored(
    secrets: &dyn SecretProvider,
    app_id: u64,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), SecretError> {
    Ok((
        read(secrets, &hook_handle(app_id)).await?,
        read(secrets, &previous_hook_handle(app_id)).await?,
    ))
}

/// Store App `app_id`'s webhook secrets: `previous` first (removed when
/// `None`), then `current`, so a replica that reads between the two writes
/// finds the secret it may still get deliveries signed with.
pub(crate) async fn put_hook_secrets(
    secrets: &dyn SecretProvider,
    app_id: u64,
    current: &[u8],
    previous: Option<&[u8]>,
) -> Result<(), SecretError> {
    match previous {
        Some(previous) => write(secrets, previous_hook_handle(app_id), previous).await?,
        None => match secrets
            .delete(&scope(), &previous_hook_handle(app_id))
            .await
        {
            Ok(()) | Err(SecretError::NotFound) => {}
            Err(e) => return Err(e),
        },
    }
    write(secrets, hook_handle(app_id), current).await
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

/// What a replica knows of an App id a delivery named.
#[derive(Clone)]
enum Known {
    Registered(AppHookSecrets),
    /// Not registered when it was read.
    Unregistered,
}

#[derive(Clone)]
struct Entry {
    known: Known,
    read_at: tokio::time::Instant,
}

/// The verdict on a delivery that names a registered App id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// Signed with the App's secret (or its previous one, while it verifies).
    Verified,
    /// Not signed with any secret of the App.
    BadSignature,
    /// No App of that id is registered.
    Unregistered,
}

/// The webhook secrets of registered Apps, and the App ids found
/// unregistered, as this replica read them: a post to `/webhooks/github`
/// naming an App is unauthenticated until its signature is checked, and each
/// one would otherwise read the App and decrypt its secrets.
///
/// A delivery that does not verify against what is cached reads the App
/// again only when that read is older than [`REREAD_AFTER`], and one read
/// runs per App at a time: the posts that wait for it are answered from
/// what it read. So a rotation on another replica is seen within
/// [`REREAD_AFTER`], and a flood of bad signatures reads each App at most
/// once in that time.
#[derive(Clone)]
pub(crate) struct AppHookSecretCache {
    entries: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<u64, Entry>>>,
    reads: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<u64, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    >,
    reread_after: std::time::Duration,
}

impl Default for AppHookSecretCache {
    fn default() -> Self {
        Self::new(REREAD_AFTER)
    }
}

impl AppHookSecretCache {
    pub(crate) fn new(reread_after: std::time::Duration) -> Self {
        Self {
            entries: Default::default(),
            reads: Default::default(),
            reread_after,
        }
    }

    fn entry(&self, app_id: u64) -> Option<Entry> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.get(&app_id).cloned().filter(|e| {
            e.read_at.elapsed()
                < match e.known {
                    Known::Registered(_) => CACHE_TTL,
                    Known::Unregistered => UNKNOWN_TTL,
                }
        })
    }

    fn put(&self, app_id: u64, known: Known) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= CACHE_CAP && !entries.contains_key(&app_id) {
            entries.clear();
        }
        entries.insert(
            app_id,
            Entry {
                known,
                read_at: tokio::time::Instant::now(),
            },
        );
    }

    /// Forget App `app_id`: registered, rotated or removed on this replica.
    pub(crate) fn forget(&self, app_id: u64) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(&app_id);
    }

    fn read_lock(&self, app_id: u64) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut reads = self.reads.lock().unwrap_or_else(|e| e.into_inner());
        if reads.len() >= CACHE_CAP && !reads.contains_key(&app_id) {
            reads.clear();
        }
        reads.entry(app_id).or_default().clone()
    }

    fn verdict(known: &Known, body: &[u8], signature: Option<&str>, now: i64) -> Verdict {
        match known {
            Known::Unregistered => Verdict::Unregistered,
            Known::Registered(s) if s.verify(body, signature, now) => Verdict::Verified,
            Known::Registered(_) => Verdict::BadSignature,
        }
    }

    /// The verdict on `body` signed `signature`, naming App `app_id`, at
    /// `now` (unix ms). `load` reads the App's secrets from the stores
    /// (`None`: not registered); it runs only when the cache cannot answer.
    pub(crate) async fn verify<F, Fut, E>(
        &self,
        app_id: u64,
        body: &[u8],
        signature: Option<&str>,
        now: i64,
        load: F,
    ) -> Result<Verdict, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Option<AppHookSecrets>, E>>,
    {
        let asked = tokio::time::Instant::now();
        if let Some(e) = self.entry(app_id) {
            let verdict = Self::verdict(&e.known, body, signature, now);
            if verdict != Verdict::BadSignature || e.read_at.elapsed() < self.reread_after {
                return Ok(verdict);
            }
        }
        let lock = self.read_lock(app_id);
        let _one_read = lock.lock().await;
        // Another post read the App while this one waited: its read answers.
        if let Some(e) = self.entry(app_id).filter(|e| e.read_at >= asked) {
            return Ok(Self::verdict(&e.known, body, signature, now));
        }
        let known = match load().await? {
            Some(secrets) => Known::Registered(secrets),
            None => Known::Unregistered,
        };
        self.put(app_id, known.clone());
        Ok(Self::verdict(&known, body, signature, now))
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
