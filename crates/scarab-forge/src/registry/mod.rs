//! The forge connection registry: connections, the adapters built from them,
//! repo bindings, org assignment and delivery pins.

pub(crate) mod declared;
mod given_roles;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::ForgeError;
use crate::forge_kind::ForgeKind;
use crate::port::ForgePort;
use crate::refs::RepoRef;

pub use given_roles::{ConnectionChange, GivenRoles, OrgGivenRoles};

/// A configured link between Scarab and a forge account (ADR-0046, CONTEXT
/// §4.5): a GitHub App installation and a Forgejo connection are both
/// instances. It owns a set of [`RepoRef`]s (persisted by the
/// [`ForgeConnectionStore`]) and is the **seam** that resolves a `RepoRef` to
/// its governed Project and supplies credentials.
///
/// Holds a credential **reference** (`credential_ref`, a `SecretProvider`
/// handle), never secret bytes — the material (GitHub App PEM / Forgejo
/// token) is resolved at use-time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeConnection {
    pub id: String,
    pub kind: ForgeKind,
    /// The API base URL — adapter config even for GitHub (GHES), e.g.
    /// `https://api.github.com` or a self-hosted Forgejo host.
    pub base_url: String,
    /// The handle under which the credential material lives in
    /// `SecretProvider`. Opaque here; resolved at use-time by the composition
    /// root. Never plaintext.
    pub credential_ref: String,
    /// The Org this connection serves (git-bug 19b0a45): the forge owner or
    /// account whose repositories it binds. Scarab's Org *is* that owner, so
    /// every binding through the connection has `org == repo.owner ==
    /// conn.org`. `None` = **unassigned**: a legacy row whose bindings span
    /// several owners, or a GitHub installation not yet attached to an Org.
    /// Only a global admin may act on an unassigned connection.
    #[serde(default)]
    pub org: Option<String>,
    /// The GitHub App installation this connection is (`github-install-N`).
    /// Once the connection serves an Org, tokens are minted from this
    /// installation only and enumeration lists only its repositories. An
    /// unassigned connection is not pinned to it: a legacy row may hold
    /// repositories of other installations, and each repo's installation is
    /// looked up. `None` for every other kind.
    #[serde(default)]
    pub installation_id: Option<u64>,
    /// The forge's immutable id of the account the connection serves: a
    /// GitHub installation's `account.id`, recorded from its installation
    /// delivery (git-bug 19b0a45), or the id of the Forgejo org (or user)
    /// its `org` names, read from the forge with the connection's own
    /// credential. A login can be renamed and then taken by someone else;
    /// this id cannot, so an installation joins an existing Org only when a
    /// connection already serving it has the same id, and a sign-in matches
    /// a person's Forgejo orgs to the connection by it. A Forgejo
    /// connection assigned to another org drops it ([`reassigned`]).
    /// `None` = not known (rows from before it was recorded, and a Forgejo
    /// connection whose forge could not be read yet).
    #[serde(default)]
    pub account_id: Option<u64>,
    /// The account's login (a GitHub installation's `account.login`, a
    /// Forgejo account's name as the forge last answered for `account_id`).
    /// Updated on every installation delivery, and when a Forgejo
    /// connection's account is read again, so a renamed account shows its
    /// current name. Never used to decide anything when `account_id` is
    /// known: a login can be renamed and then taken by someone else. `None`
    /// = not known yet.
    #[serde(default)]
    pub account_login: Option<String>,
}

/// Connection `conn` assigned to Org `org`. A Forgejo connection's account
/// is the one its org names, so a new org drops the old account's id and
/// login, to be read again from the forge. A GitHub connection's account is
/// its installation's, whatever the org.
pub fn reassigned(conn: ForgeConnection, org: &str) -> ForgeConnection {
    let moved = conn.org.as_deref() != Some(org) && conn.kind != ForgeKind::GitHub;
    ForgeConnection {
        org: Some(org.to_string()),
        account_id: if moved { None } else { conn.account_id },
        account_login: if moved {
            None
        } else {
            conn.account_login.clone()
        },
        ..conn
    }
}

/// The GitHub App installation id a `github-install-<id>` connection id
/// names (git-bug 19b0a45); `None` for any other id.
pub fn installation_id_of(connection_id: &str) -> Option<u64> {
    let digits = connection_id.strip_prefix("github-install-")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Construct the vendor adapter that serves one [`ForgeConnection`] — the
/// **connection-scoped** counterpart to routing a call by its repo.
///
/// Repo-routed resolution (`repo → registry → connection → adapter`) cannot
/// answer a connection-scoped question, and the questions onboarding asks are
/// exactly those: *which repos does this credential reach* and *register a
/// webhook on this repo* both apply to a connection with **nothing bound yet** —
/// there is no repo to route through until binding has already happened.
///
/// The implementation is composition-root glue (it knows every adapter crate and
/// where credentials live), so only its shape lives in this pure crate.
#[async_trait]
pub trait ForgeAdapters: Send + Sync {
    async fn adapter_for_connection(
        &self,
        conn: &ForgeConnection,
    ) -> Result<std::sync::Arc<dyn ForgePort>, ForgeError>;

    /// An adapter that authenticates as the GitHub App itself, not as one of
    /// its installations, when the server runs in App mode; `None` otherwise
    /// (token mode, or no GitHub App configured). It answers questions about
    /// the App before any installation exists, such as the page it is
    /// installed from ([`ForgePort::describe_capabilities`]).
    async fn github_app(&self) -> Result<Option<std::sync::Arc<dyn ForgePort>>, ForgeError> {
        Ok(None)
    }
}

/// The result of resolving a [`RepoRef`] through the registry: which
/// connection (forge, base URL, credential handle) serves it, and which
/// governed Project owns it (ADR-0046: `ForgeConnection` resolves
/// `RepoRef` → Project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRepo {
    pub connection: ForgeConnection,
    /// The owning Project's natural key (org, project) — the project name is
    /// its repo's forge name, 1:1 in v1.
    pub org: String,
    pub project: String,
    /// Unix-ms since when the serving connection has not reached the repo
    /// (the GitHub App's installation stopped covering it), or `None`. The
    /// binding and its Project stay; nothing is read from or posted to the
    /// forge for it until the mark clears.
    pub unreachable_since: Option<i64>,
    /// Where the repo's webhook posts, as far as Scarab knows: `None` when
    /// Scarab has not registered it since the repo was bound through this
    /// connection.
    pub hook: Option<RepoHook>,
    /// How long ago, in ms by the store's clock, the hook moved off the
    /// shared endpoint: set when [`hook`](Self::hook) went from
    /// [`Shared`](RepoHook::Shared) to [`Own`](RepoHook::Own), and only
    /// while it stays `Own`. `None` otherwise, and for a hook that moved
    /// before the store recorded it (read as moved long ago).
    #[serde(default)]
    pub hook_moved_age_ms: Option<i64>,
    /// The forge's own id of the repository, as the forge answered for its
    /// name with the connection's credential when it was enabled, re-synced
    /// or its hook registered (flow audit B11); `None` until then. A
    /// delivery naming the repository with another id is from a repository
    /// deleted and created again under the name, and is refused.
    #[serde(default)]
    pub forge_repo_id: Option<u64>,
    /// Whether [`forge_repo_id`](Self::forge_repo_id) was read while an
    /// admin acted on the repository ([`ForgeIdRead::ByAdmin`]): only such
    /// an id ties the connection's account to the repository's owner.
    #[serde(default)]
    pub forge_repo_id_by_admin: bool,
    /// The id was set by a Repair that could not compare the new
    /// repository's owner with the connection's account: no read raises
    /// [`forge_repo_id_by_admin`](Self::forge_repo_id_by_admin) while it is
    /// set. Cleared by a disable and enable, or by
    /// [`ForgeConnectionStore::prove_repo_forge_id`].
    #[serde(default)]
    pub forge_repo_id_unproven: bool,
    /// The connection the binding moved off, when an operator moved it here
    /// without reading the forge (`admin repair apply --forge-unchecked`,
    /// git-bug ea2fa30): nobody has proven that this connection reaches the
    /// repository, so its events may not arrive and its statuses may not
    /// post. Cleared only by a proof of reach through this connection
    /// ([`ForgeConnectionStore::prove_repo_reach`]), which the hourly
    /// repository check makes. `None` otherwise.
    #[serde(default)]
    pub reach_unproven_from: Option<String>,
}

/// A binding whose connection nobody proved reaches its repository
/// ([`ForgeConnectionStore::repos_with_unproven_reach`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnprovenReach {
    /// The connection the repository is bound through.
    pub connection_id: String,
    pub repo: RepoRef,
    /// The forge id the binding records.
    pub forge_repo_id: u64,
    /// The connection it moved off.
    pub moved_from: String,
}

/// What a repository's forge id was read for (pre-release verification
/// 0.14.0 F2). The id is read by name either way; it says which account
/// the connection serves only when an admin chose the name just then.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgeIdRead {
    /// An admin enabled the repository, registered its webhook or
    /// re-synced its connection.
    ByAdmin,
    /// The server's start read it with nobody acting: the first 0.14 start
    /// for a repository enabled before ids were recorded, or a connection
    /// declared in configuration. The org may have been renamed and its
    /// old name taken since the repository was enabled.
    AtStart,
}

/// Where a repo's webhook posts (flow audit A1). Only Forgejo hooks are
/// tracked: a GitHub App has one webhook for every repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepoHook {
    /// The shared `/webhooks/forgejo` endpoint, signed with the server-wide
    /// secret: a repo enabled before each connection had its own secret,
    /// whose hook has not moved yet. Only such a repo's deliveries are taken
    /// there.
    Shared,
    /// Its connection's own endpoint, signed with the connection's secret.
    Own,
}

impl RepoHook {
    /// The stored spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            RepoHook::Shared => "shared",
            RepoHook::Own => "own",
        }
    }

    /// Parse the stored spelling.
    pub fn from_str_token(s: &str) -> Option<Self> {
        match s {
            "shared" => Some(RepoHook::Shared),
            "own" => Some(RepoHook::Own),
            _ => None,
        }
    }
}

/// What deciding a connection's Org rests on (git-bug 19b0a45), read by
/// [`ForgeConnectionStore::assign_connection_org`] while it holds the
/// connection and the Org, so nothing it reports changes before the write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgAssignView {
    /// The connection, as it stands.
    pub conn: ForgeConnection,
    /// Every repo bound through it, with the Org it is homed in.
    pub bindings: Vec<(RepoRef, String)>,
    /// The other connections that serve the Org: assigned to it, or
    /// unassigned and holding a repo homed in it.
    pub servers: Vec<ForgeConnection>,
    /// The Org is in the Org list ([`ForgeConnectionStore::list_orgs`]).
    pub org_exists: bool,
}

/// The Org list a store without an Org table can derive (git-bug 19b0a45):
/// each connection's `org` and each binding's.
pub async fn derived_orgs<S: ForgeConnectionStore + ?Sized>(
    store: &S,
) -> Result<std::collections::BTreeSet<String>, RegistryError> {
    let mut orgs = std::collections::BTreeSet::new();
    for conn in store.list_connections().await? {
        if let Some(org) = &conn.org {
            orgs.insert(org.clone());
        }
        for repo in store.repos_of(&conn.id).await? {
            if let Some(resolved) = store.resolve(&repo).await? {
                orgs.insert(resolved.org);
            }
        }
    }
    Ok(orgs)
}

/// Errors from the connection registry store.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("registry store error: {0}")]
    Store(String),
    /// A repo may not be bound into a reserved Org ([`is_reserved_org`]).
    #[error(
        "`{0}` is a reserved org name (`_`-prefixed names are Scarab's own): it cannot own a \
         bound repo"
    )]
    ReservedOrg(String),
    /// A connection serves one Org, and a repo bound through it must be owned
    /// by that Org (`org == repo.owner == conn.org`, git-bug 19b0a45).
    #[error(
        "connection `{connection}` serves org `{connection_org}`; `{owner}/{name}` is owned by \
         `{owner}` and cannot be bound through it"
    )]
    OrgMismatch {
        connection: String,
        connection_org: String,
        owner: String,
        name: String,
    },
    /// The repo is bound through another connection that serves an Org. A
    /// bind moves a repo only off an unassigned connection (git-bug
    /// 19b0a45), never off one that serves an Org, its own Org's included:
    /// an admin unbinds it there first.
    #[error(
        "`{owner}/{name}` is already bound through connection `{connection}`; a repository \
         moves only off a connection that does not serve its owner's org"
    )]
    BoundElsewhere {
        owner: String,
        name: String,
        connection: String,
    },
    /// The repo is already bound under another spelling (flow audit L29).
    /// GitHub and Forgejo name a repository ignoring case, and a Project's
    /// overlays, grants and secrets are matched ignoring case, so a second
    /// spelling would be a second Project sharing the first one's.
    #[error(
        "`{bound}` is already enabled; a repository's name is matched ignoring case, so \
         `{owner}/{name}` is the same repository. Disable `{bound}` first to enable it under \
         another spelling"
    )]
    SpelledOtherwise {
        owner: String,
        name: String,
        /// The bound spelling, `owner/name`.
        bound: String,
    },
}

/// Org names Scarab keeps for itself: every `_`-prefixed name. Its own
/// credential scopes live there (`_forge`, `_plugin_connections`), so no
/// Project is homed in one — it would inherit those secrets (git-bug
/// 97223c7). [`ForgeConnectionStore::bind_repo`] refuses one on every path.
pub fn is_reserved_org(org: &str) -> bool {
    org.starts_with('_')
}

/// How long the shared `/webhooks/forgejo` endpoint keeps taking
/// deliveries after the upgrade that gave each Forgejo connection its own
/// endpoint and secret (migration 0125, flow audit M1): seven days. Anyone
/// holding the old server-wide secret can sign a delivery for a repository
/// whose hook has not moved, so that endpoint closes at a fixed time
/// whether or not every hook has moved.
pub const SHARED_HOOK_GRACE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// When the shared `/webhooks/forgejo` endpoint closes
/// ([`ForgeConnectionStore::shared_hook_cutoff`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedHookCutoff {
    /// Unix ms: [`SHARED_HOOK_GRACE_MS`] after migration 0125 ran.
    pub closes_at: i64,
    /// The same time as a date for people, in UTC (`2026-12-13 14:05 UTC`).
    pub closes_on: String,
    /// Whether it has passed, by the store's clock.
    pub closed: bool,
}

/// The ids one sender's webhook deliveries are recorded under (flow audit
/// 0.18.0 L6): one of the prefixes, then the sender's delivery id, which
/// holds no `:`. The empty prefix is the sender's id alone. Which prefixes
/// a connection's deliveries take is the webhook endpoints' to say; the
/// store only matches them ([`ForgeConnectionStore::last_delivery_at`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryIds {
    prefixes: Vec<String>,
}

impl DeliveryIds {
    pub fn new(prefixes: Vec<String>) -> Self {
        Self { prefixes }
    }

    pub fn prefixes(&self) -> &[String] {
        &self.prefixes
    }

    /// Whether a delivery recorded under `id` is one of these.
    pub fn contains(&self, id: &str) -> bool {
        self.prefixes.iter().any(|p| {
            id.strip_prefix(p.as_str())
                .is_some_and(|rest| !rest.contains(':'))
        })
    }
}

/// A webhook delivery as the store holds it
/// ([`ForgeConnectionStore::delivery_record`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryRecord {
    /// How long ago it arrived, in ms by the store's clock.
    pub age_ms: i64,
    /// Whether every Pipeline of it is decided.
    pub finished: bool,
}

/// What the store found when a try of a webhook delivery began
/// ([`ForgeConnectionStore::begin_delivery_try`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryTry {
    /// This try inserted the delivery row; it holds the lease. `at` is when
    /// the delivery arrived (unix ms, the store's clock); `token` names this
    /// try's lease for [`ForgeConnectionStore::end_delivery_try`].
    First { at: i64, token: String },
    /// A later try of an unfinished delivery; it took the lease. `pins` is
    /// what an earlier try pinned, if any.
    Again {
        at: i64,
        pins: Option<DeliveryPins>,
        token: String,
    },
    /// The delivery is finished: a replay.
    Finished,
    /// Another try holds the lease.
    Held,
}

/// What a delivery is pinned to on its first try (ADR-0083 §1, §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryPins {
    /// The commit every try reads `.scarab/` at.
    pub config_sha: String,
    /// The ref or pull request the delivery is about (`HeadScope::key`), for
    /// the head rule; `None` for a delivery the rule does not apply to.
    pub head_scope: Option<String>,
    /// The scope's commit when the delivery arrived.
    pub head_sha: Option<String>,
}

/// Durable store for [`ForgeConnection`]s and the [`RepoRef`]s they own —
/// the repo/Project **registry** (ADR-0046). Persistence is an adapter
/// (Postgres); this port keeps the pure crate I/O-free. In v1 a `RepoRef`
/// (`owner`/`name`) is globally unique across connections, so
/// [`resolve`](ForgeConnectionStore::resolve) is deterministic; multi-host
/// coordinate collisions are deferred with multi-forge Orgs.
#[async_trait]
pub trait ForgeConnectionStore: Send + Sync {
    /// Create or replace a connection (upsert by id).
    async fn put_connection(&self, conn: &ForgeConnection) -> Result<(), RegistryError>;

    /// Fetch a connection by id.
    async fn get_connection(&self, id: &str) -> Result<Option<ForgeConnection>, RegistryError>;

    /// The base URL of connection `id`, once no change of it is under way: a
    /// block that is being applied ([`DeclaredConnectionStore`](
    /// declared::DeclaredConnectionStore::apply_declared)) is waited for.
    async fn settled_base_url(&self, id: &str) -> Result<Option<String>, RegistryError>;

    /// All configured connections.
    async fn list_connections(&self) -> Result<Vec<ForgeConnection>, RegistryError>;

    /// Remove a connection (and the repo bindings it owns). Idempotent. When
    /// it was its Org's last one, the roles the forge gave in that Org end in
    /// the same step, each with an event ([`given_roles`]).
    async fn delete_connection(
        &self,
        id: &str,
        change: ConnectionChange<'_>,
    ) -> Result<(), RegistryError>;

    /// The roles the forge gave in `org`, and since when nobody checks them.
    /// A store with no roles has none.
    async fn given_roles(&self, _org: &str) -> Result<OrgGivenRoles, RegistryError> {
        Ok(OrgGivenRoles::default())
    }

    /// Something asked the forge who is in `org`'s account: it answered
    /// (`failed_at` is `None`), or could not at that time (unix ms). Of
    /// several failures in a row the first one's time is kept.
    async fn note_members_checked(
        &self,
        _org: &str,
        _failed_at: Option<i64>,
    ) -> Result<(), RegistryError> {
        Ok(())
    }

    /// Bind a repo owned by `connection_id` to its governed Project
    /// `(org, project)`. Upserts: re-binding an existing repo re-homes it.
    /// Refuses a reserved `org` ([`RegistryError::ReservedOrg`]) — the one
    /// check every bind path (manual bind, re-sync, installation sync,
    /// declarative connections) goes through. Do not override.
    async fn bind_repo(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        org: &str,
        project: &str,
    ) -> Result<(), RegistryError> {
        if is_reserved_org(org) {
            return Err(RegistryError::ReservedOrg(org.to_string()));
        }
        // An assigned connection binds only its own Org's repos, into that
        // Org. An unassigned one (legacy, global admins only) is not checked.
        if let Some(conn) = self.get_connection(connection_id).await? {
            if let Some(conn_org) = conn.org {
                if repo.owner != conn_org || org != conn_org {
                    return Err(RegistryError::OrgMismatch {
                        connection: connection_id.to_string(),
                        connection_org: conn_org,
                        owner: repo.owner.clone(),
                        name: repo.name.clone(),
                    });
                }
            }
        }
        self.upsert_repo_binding(connection_id, repo, org, project)
            .await
    }

    /// The adapter's raw upsert behind [`bind_repo`](Self::bind_repo). Call
    /// `bind_repo`, never this.
    ///
    /// Re-binding a repo bound through another connection moves it only when
    /// that connection does not serve the repo's owner (it is unassigned, or
    /// serves another Org and holds the repo by mistake); otherwise it
    /// answers [`BoundElsewhere`](RegistryError::BoundElsewhere) and changes
    /// nothing. When `connection_id` serves an Org, a repo of another owner
    /// is refused ([`OrgMismatch`](RegistryError::OrgMismatch)). The checks
    /// and the write are one step, so two concurrent binds of an unbound repo
    /// cannot both win, and a bind cannot race an
    /// [`assign_connection_org`](Self::assign_connection_org).
    /// An implementation also records `org` (and a connection's `org`) in its
    /// Org list ([`list_orgs`](Self::list_orgs)). A repo that moves to another
    /// connection loses its [`RepoHook`]: its hook posts to the old
    /// connection's endpoint, and its forge id
    /// ([`record_repo_forge_id`](Self::record_repo_forge_id)). A new binding of a repo the same Org (named
    /// exactly) already has under another spelling (ASCII case) is refused
    /// ([`SpelledOtherwise`](RegistryError::SpelledOtherwise)) in the same
    /// step, on every bind path (flow audit L29); a binding that exists is
    /// bound again whatever other spelling there is.
    async fn upsert_repo_binding(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        org: &str,
        project: &str,
    ) -> Result<(), RegistryError>;

    /// Remove a repo binding. Idempotent.
    async fn unbind_repo(&self, connection_id: &str, repo: &RepoRef) -> Result<(), RegistryError>;

    /// Mark `repo`, bound through `connection_id`, unreachable since `at`
    /// (unix ms): the forge says the connection no longer reaches it. The
    /// binding and its Project stay. An existing mark keeps its earlier
    /// time. No-op when the repo is not bound through `connection_id`.
    async fn mark_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        at: i64,
    ) -> Result<(), RegistryError>;

    /// Clear the mark [`mark_repo_unreachable`](Self::mark_repo_unreachable)
    /// set: the forge reaches the repo again. No-op when the repo is not
    /// bound through `connection_id` or is not marked. A bind
    /// ([`upsert_repo_binding`](Self::upsert_repo_binding)) clears it too.
    async fn clear_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &RepoRef,
    ) -> Result<(), RegistryError>;

    /// The repos a connection owns.
    async fn repos_of(&self, connection_id: &str) -> Result<Vec<RepoRef>, RegistryError>;

    /// The repos bound through `connection_id` whose forge id was read
    /// while an admin acted ([`ForgeIdRead::ByAdmin`]) and that the
    /// connection still reaches (not [marked
    /// unreachable](Self::mark_repo_unreachable)), each with that id, at
    /// most `limit`, in `owner`, `name` order: the repositories the proof of
    /// a Forgejo connection's account may read (git-bug b8000e9).
    async fn admin_read_repo_ids(
        &self,
        connection_id: &str,
        limit: usize,
    ) -> Result<Vec<(RepoRef, u64)>, RegistryError>;

    /// Record where `repo`'s webhook posts now (flow audit A1). No-op when
    /// the repo is not bound through `connection_id`. A bind through another
    /// connection clears it ([`upsert_repo_binding`](Self::upsert_repo_binding)).
    /// Going from `Shared` to `Own` records when, by the store's clock
    /// ([`ResolvedRepo::hook_moved_age_ms`]); `Own` again keeps that time,
    /// and anything else clears it.
    async fn set_repo_hook(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        hook: RepoHook,
    ) -> Result<(), RegistryError>;

    /// Record `forge_repo_id` as the forge's id of `repo`, bound through
    /// `connection_id`, when no id is recorded (flow audit B11), and answer
    /// the id recorded after: the one given, or the one recorded before.
    /// `None` when the repo is not bound through `connection_id`. Never
    /// overwrites: a different id later is a repository created again under
    /// the name, which becomes the Project only when an admin disables and
    /// enables it. A bind through another connection clears it
    /// ([`upsert_repo_binding`](Self::upsert_repo_binding)): ids are the
    /// forge host's. A read [`ByAdmin`](ForgeIdRead::ByAdmin) that answers
    /// the recorded id marks it read by an admin
    /// ([`ResolvedRepo::forge_repo_id_by_admin`]); the mark is never taken
    /// back while the id stays.
    async fn record_repo_forge_id(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        forge_repo_id: u64,
        read: ForgeIdRead,
    ) -> Result<Option<u64>, RegistryError>;

    /// Clear the unproven mark ([`ResolvedRepo::forge_repo_id_unproven`])
    /// of `repo` bound through `connection_id` while it records
    /// `forge_repo_id`: the connection's account became known by other
    /// proof and owns the repository. `true` when a mark was cleared.
    async fn prove_repo_forge_id(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        forge_repo_id: u64,
    ) -> Result<bool, RegistryError>;

    /// Every binding moved by an operator without reading the forge
    /// ([`ResolvedRepo::reach_unproven_from`]): its connection, the
    /// repository, the id it records and the connection it moved off. The
    /// hourly repository check proves each one's reach. A store that keeps
    /// no such mark has none.
    async fn repos_with_unproven_reach(&self) -> Result<Vec<UnprovenReach>, RegistryError> {
        Ok(Vec::new())
    }

    /// Clear the mark [`ResolvedRepo::reach_unproven_from`] of `repo`,
    /// bound through `connection_id` and recording `forge_repo_id`: that
    /// connection was just proven to reach the repository with that id.
    /// `true` when a mark was cleared.
    async fn prove_repo_reach(
        &self,
        _connection_id: &str,
        _repo: &RepoRef,
        _forge_repo_id: u64,
    ) -> Result<bool, RegistryError> {
        Ok(false)
    }

    /// The repos bound through a connection of `kind` whose recorded forge
    /// id is `forge_repo_id` ([`record_repo_forge_id`](Self::record_repo_forge_id)):
    /// what a delivery naming a repository nobody enabled is checked
    /// against, to say it was renamed on the forge. Ids are per forge host,
    /// so the caller keeps only those its endpoint reaches.
    async fn repos_with_forge_id(
        &self,
        kind: ForgeKind,
        forge_repo_id: u64,
    ) -> Result<Vec<RepoRef>, RegistryError>;

    /// The repos a connection owns, each with where its webhook posts.
    async fn repo_hooks(
        &self,
        connection_id: &str,
    ) -> Result<Vec<(RepoRef, Option<RepoHook>)>, RegistryError>;

    /// How many repos a connection owns: [`repos_of`](Self::repos_of)'s
    /// length, without the list. The connections list shows this count, and
    /// a connection can hold thousands of repos, so Postgres counts in SQL.
    async fn repo_count_of(&self, connection_id: &str) -> Result<u64, RegistryError> {
        Ok(self.repos_of(connection_id).await?.len() as u64)
    }

    /// The Project of `org` that `name` names, as the registry stores it
    /// (flow audit B16): matched by [`project_name_key`](crate::project_name_key),
    /// so `web-api` finds `Web-API`. `None` when `org` has no such Project.
    /// Should the registry hold two bindings whose names differ only in
    /// case (bound before the bind API refused a second spelling, or by
    /// two binds at once, or declared so in configuration), the one spelled
    /// exactly as `name` wins, then the first in byte order.
    ///
    /// The default walks every binding; Postgres asks in SQL.
    async fn project_named(&self, org: &str, name: &str) -> Result<Option<String>, RegistryError> {
        let key = crate::project_name_key(name);
        let mut found: Vec<String> = Vec::new();
        for conn in self.list_connections().await? {
            for repo in self.repos_of(&conn.id).await? {
                if let Some(resolved) = self.resolve(&repo).await? {
                    if resolved.org == org && crate::project_name_key(&resolved.project) == key {
                        found.push(resolved.project);
                    }
                }
            }
        }
        found.sort_by(|a, b| (a != name).cmp(&(b != name)).then_with(|| a.cmp(b)));
        Ok(found.into_iter().next())
    }

    /// Resolve a forge coordinate to its owning Project + serving connection —
    /// *which forge, which base URL, which credentials* (ADR-0046). `None` for
    /// an unregistered repo (its webhooks are dropped).
    async fn resolve(&self, repo: &RepoRef) -> Result<Option<ResolvedRepo>, RegistryError>;

    /// Begin a try of webhook delivery `delivery_id` of `forge` (ADR-0046,
    /// ADR-0083 §7), with the store's clock:
    ///
    /// * no row: insert it unfinished, leased for `lease_ms`, and answer
    ///   [`DeliveryTry::First`];
    /// * a finished row: [`DeliveryTry::Finished`] (a replay, acknowledged
    ///   without processing);
    /// * an unfinished row whose lease is free or expired: take the lease
    ///   and answer [`DeliveryTry::Again`] with what the first try pinned;
    /// * an unfinished row another try holds: [`DeliveryTry::Held`].
    async fn begin_delivery_try(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
        lease_ms: i64,
    ) -> Result<DeliveryTry, RegistryError>;

    /// Store what a delivery is pinned to (ADR-0083 §1, §5) unless a try
    /// stored it first, and answer what is stored. Every try reads
    /// `.scarab/` at the answered `config_sha`.
    async fn pin_delivery(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
        pins: &DeliveryPins,
    ) -> Result<DeliveryPins, RegistryError>;

    /// End a try begun with [`begin_delivery_try`](Self::begin_delivery_try):
    /// clear its lease, and mark the delivery finished when `finished` (every
    /// Pipeline decided). Only while `token` still names the lease: a try
    /// whose lease lapsed and was taken by a later try changes nothing, and
    /// the later try's lease stands. An unfinished delivery is processed
    /// again by its next redelivery.
    async fn end_delivery_try(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
        token: &str,
        finished: bool,
    ) -> Result<(), RegistryError>;

    /// Delivery `delivery_id` of `forge` as the store holds it: how long
    /// ago it arrived and whether it is finished; `None` when it is not
    /// recorded. Tells a copy of a Forgejo event sent to both hooks during a
    /// hook move, or a later try of one, from a later event with the same
    /// payload.
    async fn delivery_record(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
    ) -> Result<Option<DeliveryRecord>, RegistryError>;

    /// When the shared `/webhooks/forgejo` endpoint closes (flow audit M1):
    /// [`SHARED_HOOK_GRACE_MS`] after the migration that gave each Forgejo
    /// connection its own endpoint ran, by the store's clock. `None` when the
    /// store keeps no migration history (the in-memory test store): there
    /// the endpoint does not close.
    async fn shared_hook_cutoff(&self) -> Result<Option<SharedHookCutoff>, RegistryError> {
        Ok(None)
    }

    /// Unix-ms of the most recent delivery recorded for `forge` under one of
    /// `ids`, if any — a liveness signal for the Settings connection health
    /// readout (ADR-0060).
    ///
    /// Defaults to `None` = *unknown*, which is what a store that keeps no
    /// delivery history can say. `None` therefore never means "the
    /// webhook is broken"; the UI must render it as unknown, not as a fault.
    async fn last_delivery_at(
        &self,
        _forge: ForgeKind,
        _ids: &DeliveryIds,
    ) -> Result<Option<i64>, RegistryError> {
        Ok(None)
    }

    /// Every Org Scarab knows of, sorted (git-bug 19b0a45): the Org record
    /// that `/v1/me` and the connection routes authorize against.
    ///
    /// The default derives it from the registry (each connection's `org` and
    /// each binding's), which is what a store without an Org table can say.
    /// Postgres keeps an `orgs` table, so an Org outlives its last binding.
    async fn list_orgs(&self) -> Result<Vec<String>, RegistryError> {
        Ok(derived_orgs(self).await?.into_iter().collect())
    }

    /// Put `org` in the Org list (git-bug 19b0a45), before anything keyed by
    /// it is first written: a role binding, a secret, an Environment, a
    /// Policy, a Plugin or a library, an API token. An Org then exists as
    /// soon as anything in it does, so an installation of a same-named
    /// account cannot join it by name. A reserved (`_`-prefixed) or empty
    /// name is ignored. Idempotent.
    ///
    /// Defaults to a no-op: a store without an Org table derives its list.
    async fn record_org(&self, _org: &str) -> Result<(), RegistryError> {
        Ok(())
    }

    /// Record the forge account on connection `id`, from an installation
    /// delivery or from the forge: its login always (it may have been
    /// renamed), its id when known (a known id is never cleared). Leaves the
    /// other fields alone. No-op for a missing connection.
    async fn set_connection_account(
        &self,
        id: &str,
        account_id: Option<u64>,
        account_login: &str,
    ) -> Result<(), RegistryError> {
        if let Some(conn) = self.get_connection(id).await? {
            self.put_connection(&ForgeConnection {
                account_id: account_id.or(conn.account_id),
                account_login: Some(account_login.to_string()),
                ..conn
            })
            .await?;
        }
        Ok(())
    }

    /// Assign connection `id` to Org `org` if `decide` finds no reason
    /// against it (git-bug 19b0a45). `decide` is asked about an
    /// [`OrgAssignView`] read while the store holds the connection and the
    /// Org, and the write happens under the same hold: two assigns to one
    /// Org, or an assign and a bind through the connection or into the Org,
    /// run one after the other, so a check cannot pass against a state that
    /// is gone by the time of the write.
    ///
    /// The Org the connection served before loses what
    /// [`delete_connection`](Self::delete_connection) takes, when it was its
    /// last one.
    ///
    /// `Ok(Ok(conn))` = assigned (`conn` as written); `Ok(Err(reason))` =
    /// refused, nothing changed. A missing connection is a store error.
    ///
    /// The default reads and writes without holding anything, which is
    /// enough for a single-process store; Postgres overrides it.
    async fn assign_connection_org(
        &self,
        id: &str,
        org: &str,
        _change: ConnectionChange<'_>,
        decide: &(dyn for<'v> Fn(&'v OrgAssignView) -> Option<String> + Send + Sync),
    ) -> Result<Result<ForgeConnection, String>, RegistryError> {
        let conn = self
            .get_connection(id)
            .await?
            .ok_or_else(|| RegistryError::Store(format!("no connection `{id}`")))?;
        let mut bindings = Vec::new();
        for repo in self.repos_of(id).await? {
            let homed = self
                .resolve(&repo)
                .await?
                .map(|r| r.org)
                .unwrap_or_else(|| repo.owner.clone());
            bindings.push((repo, homed));
        }
        let mut servers = Vec::new();
        for c in self.list_connections().await? {
            if c.id == id {
                continue;
            }
            let serves = match c.org.as_deref() {
                Some(o) => o == org,
                None => {
                    let mut homed_here = false;
                    for repo in self.repos_of(&c.id).await? {
                        if let Some(r) = self.resolve(&repo).await? {
                            if r.org == org && r.connection.id == c.id {
                                homed_here = true;
                                break;
                            }
                        }
                    }
                    homed_here
                }
            };
            if serves {
                servers.push(c);
            }
        }
        let org_exists = self.list_orgs().await?.iter().any(|o| o == org);
        let view = OrgAssignView {
            conn,
            bindings,
            servers,
            org_exists,
        };
        if let Some(reason) = decide(&view) {
            return Ok(Err(reason));
        }
        let assigned = reassigned(view.conn, org);
        self.put_connection(&assigned).await?;
        self.record_org(org).await?;
        Ok(Ok(assigned))
    }

    /// The ids of connections currently owned by configuration (ADR-0060 part D)
    /// — the set the API renders read-only ("managed by configuration") and the
    /// set boot provisioning is allowed to overwrite.
    ///
    /// Defaults to empty: a store that keeps no ownership says "none are
    /// config-owned", so everything stays editable rather than silently frozen.
    async fn config_owned_connection_ids(&self) -> Result<Vec<String>, RegistryError> {
        Ok(Vec::new())
    }
}

// ---- GitHub Apps an Org registered, and the connections that name one ----
//
// GitHub Apps an Org registered for itself, and the connections that name
// one (git-bug 0765b19).
//
// A server has one GitHub App of its own (`SCARAB_GITHUB_APP_ID`), and any
// number of Apps its Orgs' admins registered. A registration belongs to one
// Org: the connections its installations become serve that Org and no
// other. A GitHub connection names its App in its `credential_ref`:
// `github-app:<app id>` ([`github_app_credential_ref`]) is the key of that
// registered App, resolved by the composition root from the App's id; any
// other handle is the server's App (or, with no server App, a token).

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

    /// Give up the claim [`claim_github_app_hook`](Self::claim_github_app_hook)
    /// took until `until`. A claim another rotation took since (a later
    /// `until`) stays.
    async fn release_github_app_hook(&self, app_id: u64, until: i64) -> Result<(), RegistryError>;

    /// Insert `conn`, a connection of a registered App, unless a connection
    /// with its id exists. `Ok(false)` when one does: nothing changes.
    async fn insert_app_connection(&self, conn: &ForgeConnection) -> Result<bool, RegistryError>;

    /// Delete connection `id` only while it serves no org and names App
    /// `app_id`: an installation of the App that nobody assigned yet.
    /// `false` when no such row was deleted.
    async fn delete_unassigned_app_connection(
        &self,
        id: &str,
        app_id: u64,
    ) -> Result<bool, RegistryError>;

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
    use super::RepoHook;

    /// The token Postgres stores reads back as the same hook, and no other
    /// text reads as one: an unknown token is not taken for either endpoint.
    #[test]
    fn a_repo_hook_reads_back_from_its_stored_token_and_from_nothing_else() {
        for hook in [RepoHook::Shared, RepoHook::Own] {
            assert_eq!(RepoHook::from_str_token(hook.as_str()), Some(hook));
        }
        for other in ["Own", "SHARED", "", "own "] {
            assert_eq!(RepoHook::from_str_token(other), None, "{other:?}");
        }
    }

    // GitHub Apps.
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
