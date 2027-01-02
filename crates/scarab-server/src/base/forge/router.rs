//! The production forge wiring (ADR-0046): a [`ForgePort`] that routes each
//! call to the vendor adapter serving the repo's `ForgeConnection`.
//!
//! Resolution is per call: `repo → registry → connection → adapter`, with the
//! credential material fetched from `SecretProvider` at use-time (never stored
//! on the connection) and the constructed adapter cached per connection id.
//! This is composition-root glue — it knows every adapter crate — so it lives
//! in the server, not in the pure `scarab-forge`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_forge::{
    CheckoutCredential, Commit, Event, ForgeAdapters, ForgeConnection, ForgeConnectionStore,
    ForgeError, ForgeKind, ForgePort, ForgeRef, Permissions, RepoRef, Status, WebhookDelivery,
};

use crate::base::forge::connections_config::{resolve_connection_credential, CredentialOverrides};

/// A registry-routed [`ForgePort`]. See the module docs.
pub struct RegistryForge {
    connections: Arc<dyn ForgeConnectionStore>,
    secrets: Arc<dyn scarab_secrets::SecretProvider>,
    /// GitHub App id (`SCARAB_GITHUB_APP_ID`). When set, GitHub connections
    /// authenticate in App mode (the credential secret is the App PEM); when
    /// absent, the credential secret is used as a plain token (dev).
    github_app_id: Option<String>,
    /// Deployment-supplied credential material (ADR-0060 part D): config-declared
    /// `credential.env`/`file` per connection, plus the kind-wide
    /// `SCARAB_GITHUB_APP_PEM[_FILE]` (enh 245a99c). Consulted BEFORE
    /// `SecretProvider` — one path, one precedence, for every forge.
    overrides: Arc<CredentialOverrides>,
    /// Constructed adapters, cached by connection id. Rebuilt only when a
    /// connection is first seen; credential rotation lands on restart (the
    /// GitHub adapter refreshes its *installation* tokens internally anyway),
    /// except a registered GitHub App's key: its replacement raises the
    /// App's `key_version`, which is part of the key.
    adapters: Mutex<HashMap<String, Arc<dyn ForgePort>>>,
    /// The GitHub Apps Orgs registered (git-bug 0765b19): read for the key
    /// version of an App connection's adapter.
    apps: Option<Arc<dyn scarab_forge::GithubAppStore>>,
}

impl RegistryForge {
    pub fn new(
        connections: Arc<dyn ForgeConnectionStore>,
        secrets: Arc<dyn scarab_secrets::SecretProvider>,
        github_app_id: Option<String>,
        github_app_pem: Option<String>,
    ) -> Self {
        let app_mode = github_app_id.is_some();
        Self {
            connections,
            secrets,
            github_app_id,
            overrides: Arc::new(
                CredentialOverrides::new().with_github_app_pem(github_app_pem, app_mode),
            ),
            adapters: Mutex::new(HashMap::new()),
            apps: None,
        }
    }

    /// The forge the server's configuration `config` builds: the
    /// kind-wide App key (`SCARAB_GITHUB_APP_PEM`, or the file
    /// `SCARAB_GITHUB_APP_PEM_FILE` names), the config-declared connection
    /// credentials, and the GitHub Apps Orgs registered in `apps`. The server
    /// and the operator's `admin repair apply` both build it here, so the
    /// command reads the forge as the server does. Also the override table,
    /// which the server's start checks each connection's credential with.
    /// A key file that cannot be read is an error.
    pub fn from_config(
        config: &crate::config::Config,
        connections: Arc<dyn ForgeConnectionStore>,
        secrets: Arc<dyn scarab_secrets::SecretProvider>,
        apps: Arc<dyn scarab_forge::GithubAppStore>,
    ) -> Result<(Self, Arc<CredentialOverrides>), String> {
        let pem = match (&config.github_app_pem, &config.github_app_pem_file) {
            (Some(pem), _) => Some(pem.clone()),
            (None, Some(path)) => Some(
                std::fs::read_to_string(path)
                    .map_err(|e| format!("cannot read SCARAB_GITHUB_APP_PEM_FILE {path}: {e}"))?,
            ),
            (None, None) => None,
        };
        let overrides = Arc::new(
            CredentialOverrides::from_specs(config.connections.as_deref().unwrap_or_default())
                .with_github_app_pem(pem.clone(), config.github_app_id.is_some()),
        );
        let forge = Self::new(connections, secrets, config.github_app_id.clone(), pem)
            .with_credential_overrides(overrides.clone())
            .with_github_apps(apps);
        Ok((forge, overrides))
    }

    /// The registry of GitHub Apps Orgs registered (git-bug 0765b19).
    pub fn with_github_apps(mut self, apps: Arc<dyn scarab_forge::GithubAppStore>) -> Self {
        self.apps = Some(apps);
        self
    }

    /// Add the config-declared connection credentials (ADR-0060 part D) to the
    /// override table. The kind-wide App PEM from [`new`](Self::new) is kept, and
    /// an explicit per-connection override wins over it.
    pub fn with_credential_overrides(mut self, overrides: Arc<CredentialOverrides>) -> Self {
        let merged = overrides.merged_over(&self.overrides);
        self.overrides = Arc::new(merged);
        self
    }

    /// Build the vendor adapter for `conn`, fetching its credential material
    /// at use-time (ADR-0046) through the one resolution path: deployment
    /// override → `SecretProvider` (ADR-0060 part D).
    async fn build_adapter(
        &self,
        conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        let credential = || async {
            let credential =
                resolve_connection_credential(&self.overrides, Some(self.secrets.as_ref()), conn)
                    .await
                    .map_err(|e| match e {
                        scarab_secrets::SecretError::NotFound => not_asked(format!(
                            "the credential of connection `{}` is unavailable: none is stored",
                            conn.id
                        )),
                        e => ForgeError::Api(format!(
                            "credential `{}` for connection `{}` unavailable: {e}",
                            conn.credential_ref, conn.id
                        )),
                    })?;
            String::from_utf8(credential).map_err(|_| {
                not_asked(format!(
                    "the credential of connection `{}` is not valid UTF-8",
                    conn.id
                ))
            })
        };
        // A connection of a GitHub App an Org registered mints with that
        // App, whatever the server's own App is (git-bug 0765b19); its
        // credential is the App's key.
        let app_id = scarab_forge::github_app_of(conn)
            .map(|id| id.to_string())
            .or_else(|| self.github_app_id.clone());
        Ok(match conn.kind {
            ForgeKind::GitHub => match &app_id {
                // App mode: the credential is the App private-key PEM.
                // A connection that serves an Org mints only for that Org's
                // repositories, and only from its own installation when it
                // has one (git-bug 19b0a45). An unassigned (legacy) row is
                // not pinned: it may hold repositories of other
                // installations, and each repo's installation is looked up.
                Some(app_id) => {
                    let mut adapter =
                        scarab_forge_github::GithubForge::app(scarab_forge_github::GithubApp {
                            app_id: app_id.clone(),
                            private_key_pem: credential().await?,
                        })
                        .with_base_url(conn.base_url.clone());
                    if let Some(org) = &conn.org {
                        adapter = adapter.with_owner(org.clone());
                    }
                    if let Some(id) = pinned_installation(conn) {
                        adapter = adapter.with_installation(id);
                    }
                    Arc::new(adapter)
                }
                // Token mode (dev): the credential is a plain token.
                None => Arc::new(
                    scarab_forge_github::GithubForge::new(credential().await?)
                        .with_base_url(conn.base_url.clone()),
                ),
            },
            ForgeKind::Forgejo => {
                // `credential()` is the one resolution path (override →
                // SecretProvider, ADR-0060 part D). A hook's secret is the
                // connection's own, passed with each registration.
                Arc::new(scarab_forge_forgejo::ForgejoForge::new(
                    conn.base_url.clone(),
                    credential().await?,
                ))
            }
        })
    }

    /// The cached adapter for `conn`, building it on first use.
    async fn cached_adapter(
        &self,
        conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        // Keyed by the Org and the installation too: a connection a global
        // admin assigns to an Org gets an adapter held to it, not the
        // unpinned one cached before. And by the base URL: a connection
        // moved to another host is never served by the old host's adapter.
        // And by the credential reference and a registered App's key
        // version: a connection moved to another App, or whose App's key
        // was replaced, is served by an adapter with the key it has now.
        let key_version = match (scarab_forge::github_app_of(conn), &self.apps) {
            (Some(app), Some(apps)) => {
                apps.github_app(app)
                    .await
                    .map_err(|e| ForgeError::Api(e.to_string()))?
                    .ok_or_else(|| {
                        not_asked(format!(
                            "connection `{}` names GitHub App {app}, which is not registered",
                            conn.id
                        ))
                    })?
                    .key_version
            }
            _ => 0,
        };
        let key = format!(
            "{}#{}#{}#{}#{}#{key_version}",
            conn.id,
            conn.base_url,
            conn.org.as_deref().unwrap_or(""),
            pinned_installation(conn)
                .map(|i| i.to_string())
                .unwrap_or_default(),
            conn.credential_ref,
        );
        if let Some(adapter) = self.adapters.lock().unwrap().get(&key) {
            return Ok(adapter.clone());
        }
        let adapter = self.build_adapter(conn).await?;
        self.adapters.lock().unwrap().insert(key, adapter.clone());
        Ok(adapter)
    }

    /// The adapter serving `repo`, via the registry (cached per connection).
    async fn adapter_for(&self, repo: &RepoRef) -> Result<Arc<dyn ForgePort>, ForgeError> {
        let resolved = self
            .connections
            .resolve(repo)
            .await
            .map_err(|e| ForgeError::Api(e.to_string()))?
            .ok_or_else(|| {
                not_asked(format!(
                    "repo {}/{} is not registered with any ForgeConnection",
                    repo.owner, repo.name
                ))
            })?;
        // The connection no longer reaches it (the GitHub App's installation
        // stopped covering it): say so rather than send a call the forge
        // answers with a 404.
        if let Some(since) = resolved.unreachable_since {
            return Err(not_asked(format!(
                "repo {}/{} is unreachable since {since} (unix ms): connection `{}` no longer \
                 covers it",
                repo.owner, repo.name, resolved.connection.id
            )));
        }
        // A binding through a connection that serves an Org is that Org's
        // repo (git-bug 19b0a45); the registry guarantees it, and nothing is
        // asked of the forge if a row says otherwise.
        if let Some(org) = &resolved.connection.org {
            if *org != repo.owner {
                return Err(not_asked(format!(
                    "connection `{}` serves org `{org}`, not the owner of {}/{}",
                    resolved.connection.id, repo.owner, repo.name
                )));
            }
        }
        self.cached_adapter(&resolved.connection).await
    }
}

/// How the text of a [`not_asked`] error starts. No forge's text does: the
/// adapters write the status or their own words first.
const NOT_ASKED: &str = "the forge was not asked: ";

/// Why the router sent no call, in Scarab's own words, which a person may
/// read. It is an [`Api`](ForgeError::Api) error, as a call that failed is:
/// a delivery whose files it could not read stays open for a redelivery.
pub(super) fn not_asked(why: impl std::fmt::Display) -> ForgeError {
    ForgeError::Api(format!("{NOT_ASKED}{why}"))
}

/// The reason of a [`not_asked`] error.
pub(super) fn not_asked_reason(e: &ForgeError) -> Option<&str> {
    match e {
        ForgeError::Api(text) => text.strip_prefix(NOT_ASKED),
        _ => None,
    }
}

/// The installation a GitHub connection mints from (git-bug 19b0a45): its
/// own, once it serves an Org. Its stored id, or the one its
/// `github-install-<id>` name carries (a row an older server registered, or
/// a config-declared one). An unassigned connection is never pinned.
fn pinned_installation(conn: &ForgeConnection) -> Option<u64> {
    if conn.kind != ForgeKind::GitHub || conn.org.is_none() {
        return None;
    }
    conn.installation_id
        .or_else(|| scarab_forge::installation_id_of(&conn.id))
}

/// The connection-scoped half of the same wiring (ADR-0060): onboarding asks
/// "which repos does this credential reach?" and "register a hook on this repo"
/// of a connection that may have **nothing bound yet**, so there is no repo to
/// route through. Same adapter, same cache — a different way in.
#[async_trait]
impl ForgeAdapters for RegistryForge {
    async fn adapter_for_connection(
        &self,
        conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        self.cached_adapter(conn).await
    }

    /// The App's adapter, built like an unassigned installation connection's
    /// (the shared `github-app` credential, no Org, no installation pinned).
    async fn github_app(&self) -> Result<Option<Arc<dyn ForgePort>>, ForgeError> {
        if self.github_app_id.is_none() {
            return Ok(None);
        }
        let conn = ForgeConnection {
            id: "github-app".into(),
            kind: ForgeKind::GitHub,
            base_url: crate::base::orgs::GITHUB_API_BASE.into(),
            credential_ref: crate::base::orgs::GITHUB_APP_CREDENTIAL_REF.into(),
            org: None,
            installation_id: None,
            account_id: None,
            account_login: None,
        };
        self.cached_adapter(&conn).await.map(Some)
    }
}

#[async_trait]
impl ForgePort for RegistryForge {
    async fn latest_commit(&self, repo: &RepoRef, r#ref: &str) -> Result<Commit, ForgeError> {
        self.adapter_for(repo)
            .await?
            .latest_commit(repo, r#ref)
            .await
    }

    async fn default_branch(&self, repo: &RepoRef) -> Result<String, ForgeError> {
        self.adapter_for(repo).await?.default_branch(repo).await
    }

    async fn repository_id(&self, repo: &RepoRef) -> Result<u64, ForgeError> {
        self.adapter_for(repo).await?.repository_id(repo).await
    }

    async fn repository_identity(
        &self,
        repo: &RepoRef,
    ) -> Result<scarab_forge::RepoIdentityRead, ForgeError> {
        self.adapter_for(repo)
            .await?
            .repository_identity(repo)
            .await
    }

    async fn repository_named_by_id(&self, via: &RepoRef, id: u64) -> Result<RepoRef, ForgeError> {
        self.adapter_for(via)
            .await?
            .repository_named_by_id(via, id)
            .await
    }

    async fn webhook_urls(&self, repo: &RepoRef) -> Result<Vec<String>, ForgeError> {
        self.adapter_for(repo).await?.webhook_urls(repo).await
    }

    async fn remove_webhooks(&self, repo: &RepoRef, urls: &[String]) -> Result<(), ForgeError> {
        self.adapter_for(repo)
            .await?
            .remove_webhooks(repo, urls)
            .await
    }

    async fn prove_reach(&self, repo: &RepoRef, forge_repo_id: u64) -> Result<bool, ForgeError> {
        self.adapter_for(repo)
            .await?
            .prove_reach(repo, forge_repo_id)
            .await
    }

    async fn repository_owner(
        &self,
        repo: &RepoRef,
    ) -> Result<scarab_forge::RepoOwner, ForgeError> {
        self.adapter_for(repo).await?.repository_owner(repo).await
    }

    async fn read_file_at_ref(
        &self,
        repo: &RepoRef,
        r#ref: &str,
        path: &str,
    ) -> Result<Vec<u8>, ForgeError> {
        self.adapter_for(repo)
            .await?
            .read_file_at_ref(repo, r#ref, path)
            .await
    }

    async fn list_dir_at_ref(
        &self,
        repo: &RepoRef,
        r#ref: &str,
        dir: &str,
    ) -> Result<Vec<String>, ForgeError> {
        self.adapter_for(repo)
            .await?
            .list_dir_at_ref(repo, r#ref, dir)
            .await
    }

    async fn register_webhook(
        &self,
        repo: &RepoRef,
        hook: &scarab_forge::HookRegistration,
    ) -> Result<(), ForgeError> {
        self.adapter_for(repo)
            .await?
            .register_webhook(repo, hook)
            .await
    }

    async fn list_refs(
        &self,
        repo: &RepoRef,
        query: Option<&str>,
    ) -> Result<Vec<ForgeRef>, ForgeError> {
        self.adapter_for(repo).await?.list_refs(repo, query).await
    }

    async fn ref_commit(
        &self,
        repo: &RepoRef,
        kind: scarab_forge::RefKind,
        name: &str,
    ) -> Result<Option<String>, ForgeError> {
        self.adapter_for(repo)
            .await?
            .ref_commit(repo, kind, name)
            .await
    }

    async fn commit_in_branch(
        &self,
        repo: &RepoRef,
        branch: &str,
        sha: &str,
    ) -> Result<bool, ForgeError> {
        self.adapter_for(repo)
            .await?
            .commit_in_branch(repo, branch, sha)
            .await
    }

    /// Not routable: normalization has no repo until AFTER it runs. The
    /// per-forge webhook endpoints call their vendor's pure `normalize`
    /// directly (ADR-0046 routing); nothing should reach this.
    async fn normalize_event(&self, raw: WebhookDelivery) -> Result<Event, ForgeError> {
        Err(ForgeError::UnsupportedEvent(format!(
            "normalize_event is handled by the per-forge webhook endpoints (event `{}`)",
            raw.event
        )))
    }

    /// The adapter's answer; a repo with no adapter is
    /// [`ForgeError`](scarab_forge::PathsUnknown::ForgeError).
    async fn push_changed_paths(
        &self,
        repo: &RepoRef,
        before: &str,
        after: &str,
    ) -> scarab_forge::ChangedPaths {
        match self.adapter_for(repo).await {
            Ok(adapter) => adapter.push_changed_paths(repo, before, after).await,
            Err(_) => scarab_forge::ChangedPaths::Unknown(scarab_forge::PathsUnknown::ForgeError),
        }
    }

    async fn pull_request_files(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<Vec<String>>, ForgeError> {
        self.adapter_for(repo)
            .await?
            .pull_request_files(repo, number)
            .await
    }

    async fn pull_request_head(&self, repo: &RepoRef, number: u64) -> Result<String, ForgeError> {
        self.adapter_for(repo)
            .await?
            .pull_request_head(repo, number)
            .await
    }

    async fn pull_request_origin(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<scarab_forge::PullRequestOrigin, ForgeError> {
        self.adapter_for(repo)
            .await?
            .pull_request_origin(repo, number)
            .await
    }

    async fn set_status(
        &self,
        repo: &RepoRef,
        commit: &Commit,
        status: Status,
    ) -> Result<(), ForgeError> {
        self.adapter_for(repo)
            .await?
            .set_status(repo, commit, status)
            .await
    }

    async fn connection_of(&self, repo: &RepoRef) -> Option<String> {
        let resolved = self.connections.resolve(repo).await.ok().flatten()?;
        Some(resolved.connection.id)
    }

    async fn create_deployment(&self, repo: &RepoRef, environment: &str) -> Result<(), ForgeError> {
        self.adapter_for(repo)
            .await?
            .create_deployment(repo, environment)
            .await
    }

    async fn post_comment(&self, repo: &RepoRef, issue: u64, body: &str) -> Result<(), ForgeError> {
        self.adapter_for(repo)
            .await?
            .post_comment(repo, issue, body)
            .await
    }

    async fn list_collaborators(
        &self,
        repo: &RepoRef,
    ) -> Result<Vec<scarab_forge::Collaborator>, ForgeError> {
        self.adapter_for(repo).await?.list_collaborators(repo).await
    }

    async fn get_permissions(&self, repo: &RepoRef, user: &str) -> Result<Permissions, ForgeError> {
        self.adapter_for(repo)
            .await?
            .get_permissions(repo, user)
            .await
    }

    async fn mint_checkout_credential(
        &self,
        repo: &RepoRef,
        read_only: bool,
    ) -> Result<CheckoutCredential, ForgeError> {
        self.adapter_for(repo)
            .await?
            .mint_checkout_credential(repo, read_only)
            .await
    }

    async fn mints_repo_tokens(&self, repo: &RepoRef) -> Result<bool, ForgeError> {
        self.adapter_for(repo).await?.mints_repo_tokens(repo).await
    }

    async fn mint_write_credential(
        &self,
        repo: &RepoRef,
    ) -> Result<CheckoutCredential, ForgeError> {
        self.adapter_for(repo)
            .await?
            .mint_write_credential(repo)
            .await
    }

    async fn revoke_credential(&self, repo: &RepoRef, token: &str) -> Result<(), ForgeError> {
        self.adapter_for(repo)
            .await?
            .revoke_credential(repo, token)
            .await
    }

    async fn registry_credential(
        &self,
        repo: &RepoRef,
    ) -> Result<Option<scarab_forge::RegistryCredential>, ForgeError> {
        self.adapter_for(repo)
            .await?
            .registry_credential(repo)
            .await
    }
}
