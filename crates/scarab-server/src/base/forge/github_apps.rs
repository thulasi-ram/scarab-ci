//! GitHub Apps an Org registered (git-bug 0765b19), server side: where an
//! App's key and webhook secrets are kept ([`AppSecrets`]), and the client
//! that acts as the App ([`app_client`]). How a delivery naming the App is
//! verified is [`crate::state::AppHookSecretCache`].
//!
//! The material lives in the forge scope ([`ForgeSecrets`]) under handles
//! made from the App id. No connection-derived handle (`{id}-credential`,
//! `{id}-webhook-secret`) ends like these, whatever a config-declared
//! connection is called.

use scarab_secrets::{SecretError, SecretProvider};

use super::secret_store::{new_hex_secret, ForgeSecrets};

/// The key and webhook secrets of registered App `app_id`.
pub(crate) struct AppSecrets<'a> {
    store: ForgeSecrets<'a>,
    app_id: u64,
}

impl<'a> AppSecrets<'a> {
    pub(crate) fn of(secrets: &'a dyn SecretProvider, app_id: u64) -> Self {
        Self {
            store: ForgeSecrets::new(secrets),
            app_id,
        }
    }

    fn key_handle(&self) -> String {
        format!("github-app-{}-key", self.app_id)
    }

    fn hook_handle(&self) -> String {
        format!("github-app-{}-hook-hmac", self.app_id)
    }

    fn previous_hook_handle(&self) -> String {
        format!("github-app-{}-hook-hmac-previous", self.app_id)
    }

    /// The App's private key (PEM).
    pub(crate) async fn key(&self) -> Result<Vec<u8>, SecretError> {
        self.store
            .get_opt(&self.key_handle())
            .await?
            .ok_or(SecretError::NotFound)
    }

    async fn put_key(&self, pem: &[u8]) -> Result<(), SecretError> {
        self.store.put(self.key_handle(), pem).await
    }

    /// Store a registration's secrets: the App's private key, and a new
    /// webhook secret, which is returned.
    pub(crate) async fn store(&self, pem: &str) -> Result<String, SecretError> {
        self.put_key(pem.as_bytes()).await?;
        self.put_new_hook(None).await
    }

    /// Store `pem` as the App's key in place of the one stored, then run
    /// `commit` (raise the key's version). When it does not answer
    /// `Ok(true)` the old key is put back: replicas build their adapters
    /// again only for a new version, so a new key under the old version
    /// would reach some of them and not others. Answers what `commit` did.
    pub(crate) async fn replace_key<F, Fut, E>(
        &self,
        pem: &str,
        commit: F,
    ) -> Result<Result<bool, E>, SecretError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<bool, E>>,
    {
        let old = self.key().await?;
        self.put_key(pem.as_bytes()).await?;
        let committed = commit().await;
        if !matches!(committed, Ok(true)) {
            if let Err(e) = self.put_key(&old).await {
                tracing::error!(
                    app = self.app_id,
                    error = %e,
                    "replacing a GitHub App's key: the new key is stored but its version was \
                     not raised, and the old key could not be put back; replace the key again"
                );
            }
        }
        Ok(committed)
    }

    /// The App's webhook secrets as stored: the current one and the
    /// previous one.
    pub(crate) async fn hooks(&self) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>), SecretError> {
        Ok((
            self.store.get_opt(&self.hook_handle()).await?,
            self.store.get_opt(&self.previous_hook_handle()).await?,
        ))
    }

    /// Store a new webhook secret as the App's, with `previous` as the one
    /// before it ([`put_hooks`](Self::put_hooks)); the new secret is
    /// returned.
    pub(crate) async fn put_new_hook(
        &self,
        previous: Option<&[u8]>,
    ) -> Result<String, SecretError> {
        let secret = new_hex_secret();
        self.put_hooks(secret.as_bytes(), previous).await?;
        Ok(secret)
    }

    /// Store the App's webhook secrets: `previous` first (removed when
    /// `None`), then `current`, so a replica that reads between the two
    /// writes finds the secret it may still get deliveries signed with.
    pub(crate) async fn put_hooks(
        &self,
        current: &[u8],
        previous: Option<&[u8]>,
    ) -> Result<(), SecretError> {
        match previous {
            Some(previous) => {
                self.store
                    .put(self.previous_hook_handle(), previous)
                    .await?
            }
            None => {
                self.store
                    .delete_if_present(&self.previous_hook_handle())
                    .await?
            }
        }
        self.store.put(self.hook_handle(), current).await
    }

    /// Remove the App's key and webhook secrets; one already gone is not an
    /// error.
    pub(crate) async fn delete(&self) -> Result<(), SecretError> {
        for key in [
            self.key_handle(),
            self.hook_handle(),
            self.previous_hook_handle(),
        ] {
            self.store.delete_if_present(&key).await?;
        }
        Ok(())
    }

    /// The App's client, with the key the store holds, against the GitHub
    /// API at `api_base`.
    pub(crate) async fn client(
        &self,
        api_base: &str,
    ) -> Result<scarab_forge_github::GithubAppClient, SecretError> {
        let pem = String::from_utf8(self.key().await?)
            .map_err(|_| SecretError::Backend("a GitHub App key is not UTF-8".into()))?;
        Ok(app_client(api_base, self.app_id, pem))
    }
}

/// The App id whose secret `key` is, when it is one of a registered App's
/// handles.
fn app_of_handle(key: &str) -> Option<u64> {
    let (id, what) = key.strip_prefix("github-app-")?.split_once('-')?;
    matches!(what, "key" | "hook-hmac" | "hook-hmac-previous")
        .then(|| id.parse().ok())
        .flatten()
}

/// The App ids the forge scope holds secrets of: the registered Apps, and
/// any an earlier remove left secrets of.
pub(crate) async fn app_ids_with_secrets(
    secrets: &dyn SecretProvider,
) -> Result<std::collections::BTreeSet<u64>, SecretError> {
    let keys = ForgeSecrets::new(secrets).keys().await?;
    Ok(keys.iter().filter_map(|k| app_of_handle(k)).collect())
}

/// Remove the secrets of App ids no registration has (red team B6, round-2
/// N6): a remove, or a failed registration, whose secret delete failed after
/// the row was gone leaves them behind. `first_seen` keeps, from one pass to
/// the next, when (unix ms) each such id was first found with no row; its
/// secrets are removed only once it has had no row on every pass for
/// `grace_ms`, and again just before they are removed. A registration writes
/// its row before its secrets, so one that lands in that time is kept.
/// Returns how many Apps' secrets were removed.
pub(crate) async fn delete_orphaned_app_secrets(
    secrets: &dyn SecretProvider,
    apps: &dyn scarab_forge::GithubAppStore,
    first_seen: &mut std::collections::HashMap<u64, i64>,
    now: i64,
    grace_ms: i64,
) -> Result<u64, String> {
    let ids = app_ids_with_secrets(secrets)
        .await
        .map_err(|e| e.to_string())?;
    let registered = |id| async move {
        apps.github_app(id)
            .await
            .map(|a| a.is_some())
            .map_err(|e| e.to_string())
    };
    let mut orphans = std::collections::BTreeSet::new();
    for id in ids {
        if !registered(id).await? {
            orphans.insert(id);
        }
    }
    first_seen.retain(|id, _| orphans.contains(id));
    let mut deleted = 0;
    for id in orphans {
        let first = *first_seen.entry(id).or_insert(now);
        if now - first < grace_ms {
            continue;
        }
        if registered(id).await? {
            first_seen.remove(&id);
            continue;
        }
        AppSecrets::of(secrets, id)
            .delete()
            .await
            .map_err(|e| e.to_string())?;
        first_seen.remove(&id);
        deleted += 1;
    }
    Ok(deleted)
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
