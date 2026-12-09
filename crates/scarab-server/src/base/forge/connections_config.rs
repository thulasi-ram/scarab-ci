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

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};

use crate::base::config::ConnectionSpec;
use crate::base::error::ApiError;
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

/// Why boot provisioning refused. Both variants are boot failures (ADR-0048):
/// a declarative block that cannot be applied must not degrade into "some of
/// your connections exist".
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProvisionError {
    #[error(
        "forge connection `{id}` is declared in the `connections:` config but already exists \
         as a database-owned connection (created through the API/UI, or by the GitHub \
         installation webhook). A connection has exactly ONE owner — config or the \
         database, never both (ADR-0060 part D) — because two owners means config and the \
         running system can disagree with no authority to break the tie. Either remove \
         `{id}` from the config, or delete the database-owned connection first."
    )]
    OwnershipCollision { id: String },

    #[error(
        "forge connection `{id}` serves org `{from}`, but the `connections:` config now says \
         `org: {to}`. A connection's org is not changed by config: its projects belong to \
         `{from}`. To move it, remove `{id}` from the config, unbind its repositories, and add \
         it again with the new org."
    )]
    OrgChanged {
        id: String,
        from: String,
        to: String,
    },

    #[error(
        "forge connection `{id}` holds `{repo}`, which is not owned by `{org}`, the org the \
         `connections:` config gives it. Unbind `{repo}` from it first, or remove `{id}` from \
         the config."
    )]
    ForeignBinding {
        id: String,
        org: String,
        repo: String,
    },

    #[error("forge connection registry unavailable while provisioning `{id}`: {message}")]
    Store { id: String, message: String },

    #[error(
        "forge connection `{id}` moved to another host and its old webhook secret could not be \
         deleted: {message}"
    )]
    Secret { id: String, message: String },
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
    /// Repo bindings written this boot (`owner/name`), each of which *is* a
    /// Project.
    pub bound: Vec<String>,
    /// Config-owned connections whose `base_url` changed this boot (flow
    /// audit L32). Their hooks were on the old host, which holds their
    /// webhook secret: the hooks are forgotten and the secret deleted
    /// before the row takes the new URL, so the startup move makes a new
    /// secret the old host never saw and registers the hooks on the new
    /// host.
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

/// Apply the declarative `connections:` block to the registry (ADR-0060 part D).
///
/// Idempotent: re-running with the same specs re-upserts the same rows and
/// re-claims ownership, so a restart is a no-op and a changed `base_url` in
/// config wins over whatever the row said — config is authoritative for the
/// connections it declares.
pub async fn provision(
    store: &dyn ForgeConnectionStore,
    secrets: &dyn scarab_secrets::SecretProvider,
    specs: &[ConnectionSpec],
) -> Result<Provisioned, ProvisionError> {
    let store_err = |id: &str| {
        let id = id.to_string();
        move |e: scarab_forge::RegistryError| ProvisionError::Store {
            id,
            message: e.to_string(),
        }
    };

    let already_config_owned: std::collections::BTreeSet<String> = store
        .config_owned_connection_ids()
        .await
        .map_err(store_err(""))?
        .into_iter()
        .collect();

    let mut out = Provisioned::default();
    for spec in specs {
        // The collision check: a row we did not provision, with an id config
        // now claims. Checked BEFORE any write, so a refused boot leaves the
        // registry exactly as it was.
        let existing = store
            .get_connection(&spec.id)
            .await
            .map_err(store_err(&spec.id))?;
        if existing.is_some() && !already_config_owned.contains(&spec.id) {
            return Err(ProvisionError::OwnershipCollision {
                id: spec.id.clone(),
            });
        }
        // Config does not move a connection to another Org (git-bug
        // 19b0a45): its bindings would stay, so the new Org's admins would
        // hold the old Org's Projects. Exact comparison: `Acme` is another
        // Org than `acme`.
        match existing.as_ref().and_then(|c| c.org.as_deref()) {
            Some(from) if from != spec.org => {
                return Err(ProvisionError::OrgChanged {
                    id: spec.id.clone(),
                    from: from.to_string(),
                    to: spec.org.clone(),
                });
            }
            Some(_) => {}
            // Unassigned (the upgrade leaves a connection whose bindings span
            // owners unassigned): config assigns it only when everything
            // bound through it is that Org's.
            None if existing.is_some() => {
                for repo in store
                    .repos_of(&spec.id)
                    .await
                    .map_err(store_err(&spec.id))?
                {
                    let homed = store
                        .resolve(&repo)
                        .await
                        .map_err(store_err(&spec.id))?
                        .map(|r| r.org);
                    if repo.owner != spec.org || homed.as_deref().is_some_and(|h| h != spec.org) {
                        return Err(ProvisionError::ForeignBinding {
                            id: spec.id.clone(),
                            org: spec.org.clone(),
                            repo: format!("{}/{}", repo.owner, repo.name),
                        });
                    }
                }
            }
            None => {}
        }

        // Moved to another host (flow audit L32): the old host holds the
        // webhook secret, and the hooks are there; the repositories' forge
        // ids are the old host's (pre-release verification 0.14.0 N3), and
        // the store drops the connection's account id and login with the
        // old URL (N2). Hooks, ids and secret are dropped before the row
        // takes the new URL, so a start that fails or is killed anywhere
        // after this still finds the old URL and does it again (pre-release
        // review 0.14.0 C-1); the startup move then makes a new secret,
        // reads the new ids and registers the hooks on the new host.
        if existing.as_ref().is_some_and(|c| {
            c.base_url.trim_end_matches('/') != spec.base_url.trim_end_matches('/')
        }) {
            store
                .forget_repo_forge_state(&spec.id)
                .await
                .map_err(store_err(&spec.id))?;
            crate::base::forge::webhook_secrets::delete_webhook_secret(secrets, &spec.id)
                .await
                .map_err(|e| ProvisionError::Secret {
                    id: spec.id.clone(),
                    message: e.to_string(),
                })?;
            out.rehosted.push(spec.id.clone());
        }
        store
            .put_connection(&ForgeConnection {
                id: spec.id.clone(),
                kind: spec.kind,
                base_url: spec.base_url.clone(),
                credential_ref: spec.credential_ref.clone(),
                org: Some(spec.org.clone()),
                installation_id: spec.installation_id,
                // Kept by the store: config does not know it.
                account_id: None,
                account_login: None,
            })
            .await
            .map_err(store_err(&spec.id))?;
        // Claim ownership only after the row exists — the marker is an UPDATE.
        store
            .set_connection_owned_by_config(&spec.id, true)
            .await
            .map_err(store_err(&spec.id))?;
        out.owned.push(spec.id.clone());

        for repo in &spec.repos {
            // Org = owner, Project = name: the same 1:1 mapping the
            // installation webhook and re-sync use, so a config-bound Project is
            // indistinguishable from a webhook-registered one.
            let declared = format!("{}/{}", repo.owner, repo.name);
            match store
                .bind_repo(&spec.id, repo, &repo.owner, &repo.name)
                .await
            {
                Ok(()) => out.bound.push(declared),
                // A new second spelling of a repository the Org has enabled
                // is left unbound and warned of: refusing the start would
                // stop every new server on a block the API cannot repair.
                Err(scarab_forge::RegistryError::SpelledOtherwise { bound, .. }) => {
                    out.refused_spellings.push((declared, bound))
                }
                // Moved to another connection: the move is the newer
                // decision, and refusing the start would leave the operator
                // no server to move it back with.
                Err(scarab_forge::RegistryError::BoundElsewhere { connection, .. }) => {
                    out.declared_elsewhere.push((declared, connection))
                }
                Err(e) => return Err(store_err(&spec.id)(e)),
            }
        }
    }
    out.twice_bound = twice_bound(store).await?;

    // Undeclared: hand ownership back so the connection becomes editable and
    // deletable again. Nothing is deleted, and nothing ends up with two owners —
    // config has stopped claiming it, so the database is the sole owner.
    let declared: std::collections::BTreeSet<&str> = specs.iter().map(|s| s.id.as_str()).collect();
    for id in &already_config_owned {
        if !declared.contains(id.as_str()) {
            store
                .set_connection_owned_by_config(id, false)
                .await
                .map_err(store_err(id))?;
            out.released.push(id.clone());
        }
    }
    Ok(out)
}

/// Repositories bound under more than one spelling in their Org
/// (pre-release review 0.14.0 C-2; verification N5), on any connection.
/// Every binding's Org is its owner (the one mapping every bind uses), so
/// the rows are compared by owner exactly and name ignoring ASCII case.
async fn twice_bound(
    store: &dyn ForgeConnectionStore,
) -> Result<Vec<Vec<BoundSpelling>>, ProvisionError> {
    let read = |id: &str| {
        let id = id.to_string();
        move |e: scarab_forge::RegistryError| ProvisionError::Store {
            id,
            message: e.to_string(),
        }
    };
    let config_owned = store
        .config_owned_connection_ids()
        .await
        .map_err(read(""))?;
    let mut groups: BTreeMap<(String, String), Vec<BoundSpelling>> = BTreeMap::new();
    for conn in store.list_connections().await.map_err(read(""))? {
        for repo in store.repos_of(&conn.id).await.map_err(read(&conn.id))? {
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
    match forge_adapters {
        Some(factory) => factory
            .adapter_for_connection(conn)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string())),
        None => forge.cloned().ok_or(ApiError::NotFound),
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
