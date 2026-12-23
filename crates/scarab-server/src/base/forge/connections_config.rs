//! Declarative (IaC) forge connections — ADR-0060 part D.
//!
//! Two things live here, and they are the whole of the decision:
//!
//! 1. **One owner per connection.** A connection is owned by the `connections:`
//!    config **or** by the database, never both. Config-owned connections are
//!    provisioned at boot, are authoritative over their row, and are read-only
//!    in the UI. A connection declared in config that already exists as a
//!    DB-owned row is a **collision that refuses the boot** — the operator must
//!    say which source owns it. This is what keeps IaC and the running system
//!    from drifting apart with no authority to break the tie.
//!
//! 2. **One credential-resolution path**: `env-override → SecretProvider`. A
//!    connection whose config supplies material directly (`credential.env` /
//!    `credential.file`) uses that; everything else resolves its
//!    `credential_ref` from `SecretProvider` under the `_forge` org. This
//!    generalizes `SCARAB_GITHUB_APP_PEM[_FILE]` from "just the PEM" to any
//!    connection + its credential: the PEM is now simply a kind-wide override in
//!    the same table.
//!
//! Config-owned connections are provisioned as **real registry rows** rather
//! than a parallel in-memory registry, so every existing consumer — the forge
//! router, the clone-step enricher, webhook resolution, `forge_repos`' foreign
//! key — works unchanged. The `owned_by_config` column is what makes ownership
//! durable, and therefore what makes the collision check exact on the *second*
//! boot as well as the first.

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_forge::{
    DeclaredConnection, DeclaredConnectionStore, DeclaredRefusal, ForgeConnection,
    ForgeConnectionStore, ForgeKind, NotApplied, RepoRef,
};

use crate::base::config::ConnectionSpec;
use crate::base::error::ApiError;
use crate::base::forge::secret_store::ForgeSecrets;
use crate::base::orgs::FORGE_CREDENTIALS_ORG;

/// Credential material supplied by the **deployment** rather than by
/// `SecretProvider` — the env-override half of the one resolution path
/// (ADR-0060 part D).
///
/// Two override shapes exist and they compose in one lookup:
///
/// - **per connection** — a config-declared `credential.env` / `credential.file`.
/// - **kind-wide GitHub App PEM** — `SCARAB_GITHUB_APP_PEM[_FILE]` (enh
///   245a99c), which predates the block and applies to *every* GitHub
///   connection in App mode, because at boot we do not know the installation
///   ids. Kept as the special case it is, resolved *after* an explicit
///   per-connection override so config always wins.
#[derive(Debug, Default, Clone)]
pub struct CredentialOverrides {
    by_connection: BTreeMap<String, String>,
    github_app_pem: Option<String>,
}

impl CredentialOverrides {
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the credential for one connection id.
    pub fn with_connection(mut self, id: impl Into<String>, material: impl Into<String>) -> Self {
        self.by_connection.insert(id.into(), material.into());
        self
    }

    /// The kind-wide GitHub App PEM override, applied only in App mode — in
    /// token mode the credential is a plain token and the PEM means nothing, so
    /// silently using it there would produce a baffling auth failure.
    pub fn with_github_app_pem(mut self, pem: Option<String>, app_mode: bool) -> Self {
        self.github_app_pem = pem.filter(|_| app_mode);
        self
    }

    /// Every config-declared connection's material, keyed by id.
    pub fn from_specs(specs: &[ConnectionSpec]) -> Self {
        let mut out = Self::new();
        for spec in specs {
            if let Some(material) = &spec.credential_material {
                out.by_connection
                    .insert(spec.id.clone(), material.expose().to_string());
            }
        }
        out
    }

    /// `self` layered on top of `base`: `self`'s per-connection entries win, and
    /// `base`'s kind-wide App PEM is inherited when `self` declares none. Used to
    /// fold the config-declared overrides into the App-PEM one the forge router
    /// is constructed with, so both live in a single table.
    pub fn merged_over(&self, base: &CredentialOverrides) -> CredentialOverrides {
        let mut out = base.clone();
        out.by_connection.extend(
            self.by_connection
                .iter()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        if self.github_app_pem.is_some() {
            out.github_app_pem = self.github_app_pem.clone();
        }
        out
    }

    /// The override serving `conn`, if any. `None` means "fall through to
    /// `SecretProvider`" — the second and last step of the path.
    pub fn material_for(&self, conn: &ForgeConnection) -> Option<&str> {
        // A connection of a GitHub App an Org registered signs with that
        // App's key only (git-bug 0765b19): neither the server App's PEM
        // nor any other override is its credential.
        if scarab_forge::github_app_of(conn).is_some() {
            return None;
        }
        // The kind-wide fallback: only GitHub App-mode connections have one.
        let kind_wide = match conn.kind {
            ForgeKind::GitHub => self.github_app_pem.as_deref(),
            ForgeKind::Forgejo => None,
        };
        self.by_connection
            .get(&conn.id)
            .map(String::as_str)
            .or(kind_wide)
    }
}

/// **The** credential-resolution path (ADR-0060 part D): deployment override
/// first, `SecretProvider` second. Every caller that needs a connection's
/// credential material, or asks whether it has one, goes through here, so
/// there is exactly one order of precedence in the process. With no secret
/// store, only an override supplies a credential.
pub async fn resolve_connection_credential(
    overrides: &CredentialOverrides,
    secrets: Option<&dyn scarab_secrets::SecretProvider>,
    conn: &ForgeConnection,
) -> Result<Vec<u8>, scarab_secrets::SecretError> {
    // A registered App's connection: the key is the App's, found by the
    // App's id, never copied onto the connection (git-bug 0765b19).
    if let Some(app_id) = scarab_forge::github_app_of(conn) {
        let secrets = secrets.ok_or(scarab_secrets::SecretError::NotFound)?;
        return super::github_apps::AppSecrets::of(secrets, app_id)
            .key()
            .await;
    }
    match (overrides.material_for(conn), secrets) {
        (Some(material), _) => Ok(material.as_bytes().to_vec()),
        (None, Some(secrets)) => connection_credential(secrets, conn).await,
        (None, None) => Err(scarab_secrets::SecretError::NotFound),
    }
}

/// Why boot provisioning refused. Every one is a boot failure (ADR-0048),
/// and none leaves a part of the block applied.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProvisionError {
    /// Every reason, one a line.
    #[error("{}", .0.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))]
    Refused(Vec<DeclaredRefusal>),

    #[error("forge connection registry unavailable: {0}")]
    Store(String),

    #[error(
        "forge connection `{id}` moved to another host and its old webhook secret could not be \
         deleted: {message}"
    )]
    Secret { id: String, message: String },
}

impl From<scarab_forge::RegistryError> for ProvisionError {
    fn from(e: scarab_forge::RegistryError) -> Self {
        Self::Store(e.to_string())
    }
}

/// What a boot's provisioning did — logged, and asserted on by tests.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Provisioned {
    /// Connection ids config now owns (provisioned or refreshed this boot).
    pub owned: Vec<String>,
    /// Ids that were config-owned but are no longer declared. Ownership is
    /// **released** back to the database rather than the connection being
    /// deleted: a Project is a repo binding, so undeclaring a connection must
    /// not disable its repositories.
    /// The operator can then delete it explicitly in the UI.
    pub released: Vec<String>,
    /// Ids configuration owns from an earlier start, when this one was given
    /// no list ([`keep`]). They stay read-only.
    pub kept: Vec<String>,
    /// Repo bindings written this boot, each of which *is* a Project.
    pub bound: Vec<RepoRef>,
    /// Config-owned connections whose `base_url` changed this boot (flow
    /// audit L32). Their hooks were on the old host, which holds their
    /// webhook secret: the secret is deleted before the row takes the new
    /// URL, and the hooks are forgotten with it, so the startup move makes
    /// a new secret the old host never saw and registers the hooks on the
    /// new host.
    pub rehosted: Vec<String>,
    /// Declared repositories left unbound because another spelling of the
    /// same repository (ASCII case) is enabled in their Org (flow audit
    /// L29): `(declared, enabled)`, each `owner/name`. Only a binding that
    /// does not exist yet is refused; the start goes on and warns.
    pub refused_spellings: Vec<(String, String)>,
    /// Declared repositories bound through another connection of their Org,
    /// as a move leaves them (git-bug ea2fa30): `(declared, connection)`.
    /// The binding is left where it is; the start goes on and warns, until
    /// the repository is taken out of this connection's `repos:`.
    pub declared_elsewhere: Vec<(String, String)>,
    /// Repositories bound under two or more spellings in their Org, on any
    /// connection, rows from before a second spelling was refused
    /// (pre-release review 0.14.0 C-2): each group holds every spelling.
    pub twice_bound: Vec<Vec<BoundSpelling>>,
}

/// One spelling of a repository that is bound under another spelling too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundSpelling {
    /// `owner/name`, as bound.
    pub repo: String,
    /// The connection it is bound through.
    pub connection: String,
    /// The connection is declared in `scarab.connections`, so the row cannot
    /// be disabled in Settings, and taking it out of `repos:` does not
    /// unbind it.
    pub managed_by_config: bool,
}

/// Apply the declarative `connections:` block to the registry (ADR-0060 part
/// D), all of it or none (git-bug 1231d53).
///
/// Idempotent: re-running with the same specs re-upserts the same rows and
/// re-claims ownership, so a restart is a no-op and a changed `base_url` in
/// config wins over whatever the row said — config is authoritative for the
/// connections it declares.
pub async fn provision(
    store: &dyn DeclaredConnectionStore,
    secrets: &dyn scarab_secrets::SecretProvider,
    specs: &[ConnectionSpec],
) -> Result<Provisioned, ProvisionError> {
    let declared: Vec<DeclaredConnection> = specs.iter().map(declared_connection).collect();
    let done = store
        .apply_declared(&declared, &ForgeSecrets::new(secrets))
        .await?
        .map_err(|why| match why {
            NotApplied::Refused(refused) => ProvisionError::Refused(refused),
            NotApplied::OldSecret { id, message } => ProvisionError::Secret { id, message },
        })?;
    Ok(Provisioned {
        owned: specs.iter().map(|s| s.id.clone()).collect(),
        released: done.plan.released,
        kept: Vec::new(),
        bound: done.bound,
        rehosted: done.plan.rehosted,
        refused_spellings: done.refused_spellings,
        declared_elsewhere: done.declared_elsewhere,
        twice_bound: twice_bound(store).await?,
    })
}

/// A start whose configuration gives no list of connections: nothing is
/// written, and what configuration owns stays its own. Values that lost the
/// key, as in a `helm upgrade` without its values file, look like this.
pub async fn keep(store: &dyn ForgeConnectionStore) -> Result<Provisioned, ProvisionError> {
    Ok(Provisioned {
        kept: store.config_owned_connection_ids().await?,
        twice_bound: twice_bound(store).await?,
        ..Provisioned::default()
    })
}

/// What an operator has to know when `kept` connections stay the
/// configuration's without being declared; `None` when there are none.
pub fn without_connections(kept: &[String]) -> Option<String> {
    (!kept.is_empty()).then(|| {
        format!(
            "neither SCARAB_CONNECTIONS nor SCARAB_CONNECTIONS_FILE gives a list of connections, \
             and the configuration owns forge connections from before. They stay as they are and \
             read-only, but one whose token came from `credential.env` or `credential.file` has \
             no token now. If the values lost `scarab.connections`, put it back. To hand them \
             back to the UI, set `scarab.connections: []` in the Helm values, or `connections: \
             []` without the chart. They are: {}",
            kept.join(", ")
        )
    })
}

/// What the registry holds of `spec`: everything but its credential.
pub fn declared_connection(spec: &ConnectionSpec) -> DeclaredConnection {
    DeclaredConnection {
        id: spec.id.clone(),
        kind: spec.kind,
        base_url: spec.base_url.clone(),
        credential_ref: spec.credential_ref.clone(),
        org: spec.org.clone(),
        installation_id: spec.installation_id,
        repos: spec.repos.clone(),
    }
}

/// Repositories bound under more than one spelling in their Org
/// (pre-release review 0.14.0 C-2; verification N5), on any connection.
/// Every binding's Org is its owner (the one mapping every bind uses), so
/// the rows are compared by owner exactly and name ignoring ASCII case.
async fn twice_bound(
    store: &dyn ForgeConnectionStore,
) -> Result<Vec<Vec<BoundSpelling>>, ProvisionError> {
    let config_owned = store.config_owned_connection_ids().await?;
    let mut groups: BTreeMap<(String, String), Vec<BoundSpelling>> = BTreeMap::new();
    for conn in store.list_connections().await? {
        for repo in store.repos_of(&conn.id).await? {
            groups
                .entry((
                    repo.owner.clone(),
                    scarab_forge::project_name_key(&repo.name),
                ))
                .or_default()
                .push(BoundSpelling {
                    repo: format!("{}/{}", repo.owner, repo.name),
                    connection: conn.id.clone(),
                    managed_by_config: config_owned.contains(&conn.id),
                });
        }
    }
    Ok(groups
        .into_values()
        .filter(|rows| rows.len() > 1)
        .map(|mut rows| {
            rows.sort_by(|a, b| a.repo.cmp(&b.repo));
            rows
        })
        .collect())
}

/// Guard for any endpoint that would **mutate** a connection (ADR-0060 part D):
/// config-owned connections are read-only through the API, because the config is
/// authoritative and a write here would be silently reverted on the next boot.
///
/// Returns `true` when `id` is config-owned and the caller must refuse.
pub async fn is_config_owned(
    store: &dyn ForgeConnectionStore,
    id: &str,
) -> Result<bool, scarab_forge::RegistryError> {
    Ok(store
        .config_owned_connection_ids()
        .await?
        .iter()
        .any(|owned| owned == id))
}

/// The forge adapter for **one connection** (ADR-0060) — the port the onboarding
/// endpoints act through.
///
/// Not `forge`: that port routes each call by resolving its repo through the
/// registry, and every question here is asked of a connection that may have
/// nothing bound yet ("what can this credential reach?", "put a hook on this repo
/// I am about to bind"). Falls back to `forge` when no factory is wired, which
/// is exactly what a test with one fake adapter means.
pub(crate) async fn connection_adapter(
    forge: Option<&Arc<dyn scarab_forge::ForgePort>>,
    forge_adapters: Option<&dyn scarab_forge::ForgeAdapters>,
    conn: &scarab_forge::ForgeConnection,
) -> Result<Arc<dyn scarab_forge::ForgePort>, ApiError> {
    if forge.is_none() && forge_adapters.is_none() {
        return Err(ApiError::NotFound);
    }
    adapter_or_reason(forge, forge_adapters, conn)
        .await
        .map_err(ApiError::BadRequest)
}

/// [`connection_adapter`] for an answer that carries on without the adapter
/// and shows a person why there is none.
pub(crate) async fn adapter_or_reason(
    forge: Option<&Arc<dyn scarab_forge::ForgePort>>,
    forge_adapters: Option<&dyn scarab_forge::ForgeAdapters>,
    conn: &scarab_forge::ForgeConnection,
) -> Result<Arc<dyn scarab_forge::ForgePort>, String> {
    match forge_adapters {
        Some(factory) => factory
            .adapter_for_connection(conn)
            .await
            .map_err(|e| super::logged_call(&e, "use the connection")),
        None => forge
            .cloned()
            .ok_or_else(|| "no forge adapter is wired for this connection".to_string()),
    }
}

/// Remove a connection's secrets from the `_forge` scope when the
/// connection goes: its webhook secret (one already gone is not an error),
/// and its credential when `credential_ref` is given. The caller leaves the
/// credential out while another connection still names it (the App
/// credential is shared). A registered GitHub App's key is the App's, not
/// the connection's: it goes only with the App (git-bug 0765b19).
pub(crate) async fn remove_connection_secrets(
    secrets: &dyn scarab_secrets::SecretProvider,
    connection_id: &str,
    credential_ref: Option<&str>,
) -> Result<(), scarab_secrets::SecretError> {
    let credential_ref =
        credential_ref.filter(|r| scarab_forge::github_app_of_credential_ref(r).is_none());
    if let Some(credential_ref) = credential_ref {
        let scope = scarab_secrets::SecretScope::Org {
            org: FORGE_CREDENTIALS_ORG.to_string(),
        };
        secrets.delete(&scope, credential_ref).await?;
    }
    super::webhook_secrets::delete_webhook_secret(secrets, connection_id).await
}

/// The credential stored under `conn`'s `credential_ref` in the `_forge`
/// scope, with no deployment override: the second half of
/// [`resolve_connection_credential`].
async fn connection_credential(
    secrets: &dyn scarab_secrets::SecretProvider,
    conn: &scarab_forge::ForgeConnection,
) -> Result<Vec<u8>, scarab_secrets::SecretError> {
    let scope = scarab_secrets::SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.to_string(),
    };
    Ok(secrets.get(&scope, &conn.credential_ref).await?.value)
}
