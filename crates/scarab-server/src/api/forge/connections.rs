//! Forge connections: listing, creating, resyncing and deleting one, the
//! org it serves, its preflight, the GitHub App's details, and who may
//! administer one.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_forge::is_reserved_org;
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::api::auth::me::administrable_orgs;
use crate::api::forge::hooks::try_register_webhook;
use crate::api::forge::repo_identity::identity_ports;
use crate::auth::{authenticate, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::connections_config;
use crate::base::forge::connections_config::{
    adapter_or_reason, connection_adapter, remove_connection_secrets, resolve_connection_credential,
};
use crate::base::forge::installation_check::{
    self, minted_installation, InstallationCheck, InstallationReach,
};
use crate::base::forge::logged_call;
use crate::base::forge::webhook_secrets;
use crate::base::oauth::forge_account::{prove_unproven_ids, record_forgejo_account, AccountProof};
use crate::base::orgs::{secret_err, validate_org_name, FORGE_CREDENTIALS_ORG};
use crate::launch::repo_identity::pin_repo_identity;
use crate::state::AppState;

/// The forge WEB (html) base for a repo — what the UI appends `/commit/<sha>`
/// or `/pull/<n>` to. The connection's stored `base_url` is the API base, which
/// on GitHub differs from the web host (`api.github.com` vs `github.com`; a GHES
/// host carries an `/api/v3` suffix). Forgejo's `base_url` is already the web
/// host (its API lives under `/api/v1`).
pub(crate) fn web_repo_url(
    kind: scarab_forge::ForgeKind,
    base_url: &str,
    owner: &str,
    name: &str,
) -> String {
    format!("{}/{owner}/{name}", forge_web_host(kind, base_url))
}

/// The forge's **web** host derived from a connection's API `base_url` — what a
/// deep link out of the UI is built on (a repo page, or a GitHub App's
/// installation settings).
fn forge_web_host(kind: scarab_forge::ForgeKind, base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    match kind {
        scarab_forge::ForgeKind::GitHub => {
            if base.contains("api.github.com") {
                "https://github.com".to_string()
            } else {
                base.strip_suffix("/api/v3").unwrap_or(base).to_string()
            }
        }
        scarab_forge::ForgeKind::Forgejo => base.to_string(),
    }
}

/// Two connections reach the same forge: the same kind and API base URL.
fn same_forge(a: &scarab_forge::ForgeConnection, b: &scarab_forge::ForgeConnection) -> bool {
    a.kind == b.kind && a.base_url.trim_end_matches('/') == b.base_url.trim_end_matches('/')
}

/// The part of every Org assignment rule that is about the connection
/// itself and the Org's other connections (git-bug 19b0a45):
///
/// * every repo already bound through it is owned by `org` and homed there:
///   assigning a connection that holds another owner's Project would hand
///   that Project to `org`'s admins;
/// * no connection serving `org` reaches another forge or host: an account
///   of the same name there is not known to be the same account.
fn assign_base_refusal(view: &scarab_forge::OrgAssignView, org: &str) -> Option<String> {
    let conn = &view.conn;
    if let Some((repo, _)) = view
        .bindings
        .iter()
        .find(|(repo, homed)| repo.owner != org || homed != org)
    {
        return Some(format!(
            "`{}/{}` is bound through connection `{}` and is not `{org}`'s; unbind it or \
             bind it through a connection of its own org first",
            repo.owner, repo.name, conn.id
        ));
    }
    if let Some(other) = view.servers.iter().find(|c| !same_forge(c, conn)) {
        return Some(format!(
            "org `{org}` has connection `{}` to {}, another forge or host than {}; an \
             account of the same name there is not known to be the same account",
            other.id, other.base_url, conn.base_url
        ));
    }
    None
}

/// Why a global admin may **not** assign `view.conn` to `org`
/// (`PUT /v1/connections/{id}/org`), or `None` when they may: the base rule
/// ([`assign_base_refusal`]), and an Org that already exists must be served
/// by at least one connection (its bindings through this one count). An
/// Org whose connections are gone but whose secrets, members and policies
/// remain is not joined by name.
fn admin_assign_refusal(view: &scarab_forge::OrgAssignView, org: &str) -> Option<String> {
    if let Some(reason) = assign_base_refusal(view, org) {
        return Some(reason);
    }
    let served = !view.bindings.is_empty() || !view.servers.is_empty();
    if !served && view.org_exists {
        return Some(format!(
            "org `{org}` exists but no connection serves it, so nothing shows that the \
             account `{org}` on {} is the same account",
            view.conn.base_url
        ));
    }
    None
}

/// Why an installation delivery for account `org` (immutable id
/// `account_id`) may **not** assign `view.conn` to the Org of that name, or
/// `None` when it may: the base rule ([`assign_base_refusal`]), and an Org
/// that already exists is joined only when a connection already serving it
/// reaches the same forge with the same account id. A login can be renamed
/// and registered again by someone else; the id cannot. So an Org served
/// only by connections whose account id is unknown or different, by
/// another forge, or by none (its secrets, members or policies remain) is
/// not joined; the connection stays unassigned for a global admin. This
/// connection's own bindings prove nothing: an old re-sync could have put
/// them there.
pub(crate) fn delivery_assign_refusal(
    view: &scarab_forge::OrgAssignView,
    org: &str,
    account_id: Option<u64>,
) -> Option<String> {
    if let Some(reason) = assign_base_refusal(view, org) {
        return Some(reason);
    }
    if !view.org_exists && view.servers.is_empty() {
        return None;
    }
    let proven = account_id.is_some()
        && view.servers.iter().any(|c| {
            c.org.as_deref() == Some(org) && same_forge(c, &view.conn) && c.account_id == account_id
        });
    if proven {
        return None;
    }
    Some(format!(
        "org `{org}` exists and no connection serving it is to {} with the same account id \
         ({}), so nothing shows that this account `{org}` is the one the org was made for",
        view.conn.base_url,
        account_id.map_or_else(|| "unknown".to_string(), |id| id.to_string())
    ))
}

/// One registered forge connection, as global Settings renders it.
///
/// Carries the credential's **handle and whether it resolves** — never the
/// material. A connection is the unit an operator reasons about ("is my GitHub
/// App still wired up?"), so the DTO answers that without becoming a way to read
/// a secret back.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionDto {
    pub id: String,
    /// The Org this connection serves (git-bug 19b0a45); `null` = unassigned,
    /// visible to and editable by global admins only.
    pub org: Option<String>,
    /// `github` | `forgejo`.
    pub kind: String,
    /// The API base URL the adapter talks to (GHES / a self-hosted Forgejo).
    pub base_url: String,
    /// The forge's own web host, for deep links out of the UI.
    pub web_url: String,
    /// The `_forge`-scoped handle the credential lives under. An opaque name,
    /// not the secret.
    pub credential_ref: String,
    /// Does `credential_ref` actually resolve to material right now? The single
    /// most common breakage (a DB restored without its secrets, a reseed that
    /// never happened) is invisible until a run fails — this surfaces it.
    pub credential_present: bool,
    /// Unix-ms of the most recent webhook delivery recorded for this
    /// connection, if any. A GitHub connection of an App the Org registered
    /// shares it with that App's other installations; the server App's
    /// connections and token connections share one. A delivery to the shared
    /// `/webhooks/forgejo` endpoint counts for no connection.
    pub last_delivery_at: Option<i64>,
    /// How many repositories are enabled through this connection: its repo
    /// bindings, each a Project. A count, not the list: a
    /// connection can hold thousands. The org's repositories page
    /// (`GET /v1/orgs/{org}/repos?connection=`) lists them.
    pub enabled_repos: u64,
    /// Can the forge enumerate what this credential reaches? Gates the re-sync
    /// affordance: GitHub can, so a drifted registry is healable; an adapter that
    /// cannot should not offer a button that always errors.
    pub supports_resync: bool,
    /// Is this connection managed declaratively (config-owned) and therefore
    /// read-only here? A connection has exactly one owner —
    /// the `connections:` config or the database — and this says which, so the
    /// UI never offers an edit the next boot would silently revert.
    pub managed_by_config: bool,
    /// Can this connection's app configuration be checked against what Scarab
    /// needs (`GET …/preflight`)? Decided from the kind, like `supports_resync`
    /// and for the same reason: the check is a live forge round-trip, so the
    /// list must not perform one per row just to discover the button is
    /// pointless. The endpoint itself remains the authority.
    pub supports_preflight: bool,
    /// The GitHub App installation this connection is (`github-install-<n>`);
    /// `null` for every other kind.
    pub installation_id: Option<u64>,
    /// The forge's immutable id of the account the connection serves: a
    /// GitHub installation's `account.id`, recorded from its installation
    /// delivery, or the Forgejo org (or user) its org names, read from
    /// Forgejo with the connection's credential. `null` until recorded.
    pub account_id: Option<u64>,
    /// That account's login, for display: refreshed on every installation
    /// delivery, and each time a Forgejo connection reads its account, so a
    /// renamed account shows its current name. Never what decides which Org
    /// the connection may serve (`account_id` does). `null` until recorded.
    pub account_login: Option<String>,
    /// The id of the GitHub App an Org registered that this connection's
    /// installation belongs to; `null` for the server's own App and for
    /// every other kind.
    pub github_app_id: Option<u64>,
    /// The last answer to `GET /v1/connections/{id}/installation` this
    /// server replica has for the connection: whether the App it mints with
    /// reaches its installation. Not asked here: the list makes no GitHub
    /// call. `null` until the check ran on this replica, after a restart,
    /// and once the connection moved to another App.
    pub installation_check: Option<ConnectionInstallationDto>,
}

/// `POST /v1/connections` body (the manual path): the forge to
/// connect and the credential to reach it with.
///
/// `credential` is **write-only** — it is written through to `SecretProvider`
/// under a server-generated handle and never appears in any response. There is
/// deliberately no "update the credential" field on the read DTO: a secret you
/// can read back is a secret you have leaked. A key it does not name is 400.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateConnectionRequest {
    /// The Org the connection serves (git-bug 19b0a45): the forge owner whose
    /// repositories it binds. The caller must administer it; the first
    /// connection of an Org that does not exist yet needs a global admin.
    pub org: String,
    /// `forgejo`. GitHub is not creatable here — installing the App *is* its
    /// registration, so a create form for it could not work.
    pub kind: String,
    /// The instance root Scarab talks to (e.g. `https://codeberg.org`). A
    /// trailing slash is normalized away.
    pub base_url: String,
    /// The forge access token. Write-only (see the struct docs).
    pub credential: String,
}

/// `POST /v1/connections` response: the created connection's id and the
/// generated handle its credential now lives under. Not the credential.
#[derive(Debug, Serialize, ToSchema)]
pub struct CreatedConnectionDto {
    pub id: String,
    /// The server-generated `_forge`-scoped handle. Echoed so an operator can
    /// correlate the row with its secret; it is a name, not a value.
    pub credential_ref: String,
}

/// `GET /v1/connections` query. A key it does not name is 400 (flow audit
/// L31): a misspelt `org` listed every connection the caller administers.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ListConnectionsQuery {
    /// Only the connections serving this Org.
    #[serde(default)]
    pub org: Option<String>,
}

/// `POST /v1/connections/{id}/resync` body: what the forge reports, compared
/// with what is enabled.
#[derive(Debug, Serialize, ToSchema)]
pub struct ResyncResultDto {
    /// Repos of the connection's Org the forge reports that are not enabled.
    /// Re-sync does not enable them; an admin does, from the org's
    /// repositories page.
    pub available: Vec<String>,
    /// Repos that were already Projects, bound through a connection that does
    /// not serve their owner (unassigned, or another Org's), and now bound
    /// through this one with their Projects (git-bug 19b0a45).
    pub moved: Vec<String>,
    /// Repos the forge reports that are neither available nor moved: owned by
    /// another account than the connection's Org, already bound through
    /// another connection that serves an Org, or reported to a connection that
    /// serves no Org yet.
    pub skipped: Vec<String>,
    /// How many bindings the forge confirms. Reported rather than acted on:
    /// see the handler's note on why re-sync never unbinds.
    pub confirmed: usize,
}

/// The gate in front of every `/v1/connections*` endpoint: the caller must be
/// able to administer *some* Org (or hold the global role). A caller who
/// administers nothing is refused 403 here, before any connection is looked
/// at; which connections it may then see or act on is decided per
/// connection ([`authorize_connection`], git-bug 19b0a45).
///
/// Returns the caller and whether it administers globally. On a virgin
/// install no Org exists yet, so bootstrapping the first connection needs
/// the global role, the asymmetry `/v1/me` reports via `global_admin`.
async fn connection_caller(st: &AppState, headers: &HeaderMap) -> Result<(Caller, bool), ApiError> {
    let caller = authenticate(st, headers, Action::Administer).await?;
    let global = caller.may_globally(Action::Administer);
    if !global && administrable_orgs(st, &caller).await?.is_empty() {
        return Err(ApiError::Forbidden);
    }
    Ok((caller, global))
}

/// May `caller` administer connection `conn`? `Administer` on the Org the
/// connection serves; a global admin may act on any, and only a global
/// admin on an unassigned one (`org` NULL).
pub(crate) async fn may_administer_connection(
    st: &AppState,
    caller: &Caller,
    global: bool,
    conn: &scarab_forge::ForgeConnection,
) -> Result<bool, ApiError> {
    if global {
        return Ok(true);
    }
    match &conn.org {
        Some(org) => {
            caller
                .may(
                    st,
                    Action::Administer,
                    &scarab_identity::Scope::Org(org.clone()),
                )
                .await
        }
        None => Ok(false),
    }
}

/// Load connection `id` for a caller who must administer it (git-bug
/// 19b0a45): `Administer` on the connection's Org, or the global role.
///
/// A connection of an Org the caller does not administer answers **404**,
/// the same as one that does not exist: an org admin learns nothing about
/// another Org's connections, not even that the id is taken.
pub(crate) async fn authorize_connection(
    st: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<scarab_forge::ForgeConnection, ApiError> {
    Ok(connection_and_caller(st, headers, id).await?.0)
}

/// [`authorize_connection`], and who the caller is.
async fn connection_and_caller(
    st: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<(scarab_forge::ForgeConnection, Caller), ApiError> {
    let (caller, global) = connection_caller(st, headers).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let conn = connections
        .get_connection(id)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;
    if !may_administer_connection(st, &caller, global, &conn).await? {
        return Err(ApiError::NotFound);
    }
    Ok((conn, caller))
}

/// The registered forge connections and their health (ADR-0060 part C) — what
/// the global Settings **Connections** section renders.
///
/// Read-only, and per Org (git-bug 19b0a45): the caller sees the connections
/// of the Orgs it administers, and a global admin also sees the unassigned
/// ones. No credential material is ever returned — only whether the handle
/// resolves.
#[utoipa::path(
    get,
    path = "/v1/connections",
    summary = "List the forge connections, with their enabled repositories and health",
    params(("org" = Option<String>, Query, description = "only the connections serving this org")),
    responses(
        (status = 200, body = [ConnectionDto]),
        (status = 403, description = "requires Administer on an org"),
        (status = 404, description = "no connection registry wired")
    )
)]
pub(crate) async fn list_connections(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListConnectionsQuery>,
) -> Result<Json<Vec<ConnectionDto>>, ApiError> {
    let (caller, global) = connection_caller(&st, &headers).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;

    // Only the connections of Orgs the caller administers (git-bug 19b0a45);
    // an unassigned one only to a global admin.
    let mut conns = Vec::new();
    for conn in connections
        .list_connections()
        .await
        .map_err(ApiError::from)?
    {
        if let Some(org) = q.org.as_deref() {
            if conn.org.as_deref() != Some(org) {
                continue;
            }
        }
        if may_administer_connection(&st, &caller, global, &conn).await? {
            conns.push(conn);
        }
    }
    // Ownership (ADR-0060 part D), read once for the whole page: the durable
    // marker boot provisioning writes, not a guess.
    let config_owned: std::collections::BTreeSet<String> = connections
        .config_owned_connection_ids()
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .collect();
    let mut out = Vec::with_capacity(conns.len());
    for conn in conns {
        let enabled_repos = connections
            .repo_count_of(&conn.id)
            .await
            .map_err(ApiError::from)?;
        let credential_present = credential_present(&st, &conn).await;
        let last_delivery_at = connections
            .last_delivery_at(
                conn.kind,
                &crate::base::forge::delivery_ids::connection_delivery_ids(&conn),
            )
            .await
            .map_err(ApiError::from)?;
        // Which adapters implement `list_accessible_repos`. Decided from the kind
        // rather than probed: probing means a live forge round-trip per connection
        // on every render of the Settings page. This only decides whether a button
        // is offered — `POST …/resync` is the authority and answers 501 if an
        // adapter really cannot. Both shipped adapters can enumerate as of
        // ADR-0060 slice 5 (`/user/repos` on Forgejo), which is also what lets the
        // bind pick-list exist.
        // Listed per kind rather than as "anything wired", so a future adapter
        // that cannot enumerate has to be added here deliberately instead of
        // inheriting a button that always errors.
        //
        // A config-owned connection offers it to nobody regardless (ADR-0060
        // part D): re-sync WRITES bindings, and config declares the repos it
        // owns, so an extra binding from here would be a change with no home in
        // the source that is authoritative for it — drift by another name.
        let managed_by_config = config_owned.contains(&conn.id);
        let supports_resync = (st.forge.is_some() || st.forge_adapters.is_some())
            && matches!(
                conn.kind,
                scarab_forge::ForgeKind::GitHub | scarab_forge::ForgeKind::Forgejo
            )
            && !managed_by_config;
        // Only GitHub can be asked what it granted (`GET /app`), and only in App
        // mode — which is also the only forge with the failure this checks for:
        // an App whose event subscription or `statuses` grant is empty looks
        // perfectly healthy from every other angle.
        let supports_preflight = (st.forge.is_some() || st.forge_adapters.is_some())
            && conn.kind == scarab_forge::ForgeKind::GitHub;
        let installation_check = minted_installation(&conn, st.server_github_app_id)
            .and_then(|now| st.installation_checks.last(&conn.id, now))
            .map(|c| ConnectionInstallationDto::from(&c));
        out.push(ConnectionDto {
            installation_check,
            github_app_id: scarab_forge::github_app_of(&conn),
            web_url: forge_web_host(conn.kind, &conn.base_url),
            id: conn.id,
            org: conn.org,
            kind: conn.kind.as_str().to_string(),
            base_url: conn.base_url,
            credential_ref: conn.credential_ref,
            credential_present,
            last_delivery_at,
            enabled_repos,
            supports_resync,
            supports_preflight,
            managed_by_config,
            installation_id: conn.installation_id,
            account_id: conn.account_id,
            account_login: conn.account_login,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Json(out))
}

/// Does this connection's credential handle resolve to material right now?
///
/// Presence, not the value. A missing provider means we cannot tell, which reads
/// the same as absent here — either way the adapter cannot authenticate.
/// Resolution goes through the ONE path (ADR-0060 part D): a credential the
/// deployment supplies (`credential.env`/`file`, or the App PEM) is present even
/// though `SecretProvider` has never heard of it, and reporting it as MISSING
/// would be a lie that sends operators hunting a healthy connection.
async fn credential_present(st: &AppState, conn: &scarab_forge::ForgeConnection) -> bool {
    let secrets = st.secrets.as_deref();
    resolve_connection_credential(&st.credential_overrides, secrets, conn)
        .await
        .is_ok()
}

/// One capability Scarab needs of a forge app, as the preflight reports it
/// (`scarab_forge::preflight::ForgeRequirement` on the wire).
#[derive(Debug, Serialize, ToSchema)]
pub struct CapabilityRequirementDto {
    /// `permission` | `event`.
    pub kind: String,
    /// The forge's own name for it (`statuses`, `push`) — the label on the
    /// setting an operator has to go and change.
    pub name: String,
    /// Minimum level for a permission (`read`/`write`/`admin`); absent for an
    /// event, which is subscribed or not.
    pub level: Option<String>,
    /// `required` | `recommended`.
    pub severity: String,
    /// What silently breaks without it.
    pub why: String,
}

impl From<&scarab_forge::preflight::ForgeRequirement> for CapabilityRequirementDto {
    fn from(r: &scarab_forge::preflight::ForgeRequirement) -> Self {
        Self {
            kind: r.kind.as_str().to_string(),
            name: r.name.to_string(),
            level: r.level.map(str::to_string),
            severity: r.severity.as_str().to_string(),
            why: r.why.to_string(),
        }
    }
}

/// A permission the forge reports as granted.
#[derive(Debug, Serialize, ToSchema)]
pub struct GrantedPermissionDto {
    pub name: String,
    pub level: String,
}

/// The result of checking a connection's app configuration against what Scarab
/// needs (the preflight) — the deeper cut of the same question
/// `credential_present` answers on the list.
///
/// Carries **no credential material**: granted permissions are names and levels,
/// events are names. Nothing here can authenticate to anything.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionPreflightDto {
    pub id: String,
    pub kind: String,
    /// `ok` — every required capability is granted; `degraded` — at least one is
    /// missing (runs will silently not trigger, or checks will silently not
    /// post); `unknown` — the forge could not be asked. Three values, not two:
    /// "I could not look" must never render as "you are fine".
    pub status: String,
    /// Did the forge actually answer? `false` for every `unknown`.
    pub checked: bool,
    /// Why the check could not run, when it could not — an adapter that cannot
    /// introspect, a credential that does not resolve, a forge that errored.
    pub unavailable_reason: Option<String>,
    /// Everything Scarab needs from this forge, so the answer is legible even
    /// when nothing could be checked.
    pub required: Vec<CapabilityRequirementDto>,
    /// The subset of `required` the forge does not currently grant. Empty on
    /// `ok`, and (necessarily) empty on `unknown` — read `status`, not this.
    pub missing: Vec<CapabilityRequirementDto>,
    /// What the forge says the app *is* granted, including grants Scarab does
    /// not need — an operator comparing against the App settings page wants the
    /// whole picture, and an over-broad grant is worth seeing.
    pub granted_permissions: Vec<GrantedPermissionDto>,
    /// The webhook events the forge will deliver, as it reports them.
    pub subscribed_events: Vec<String>,
}

/// The "could not check" answer, in one place so every reason produces the same
/// shape: no gaps claimed, the requirement list still rendered, and a sentence
/// saying why. Kept honest by construction — a caller cannot accidentally report
/// `ok` for a connection nobody managed to ask.
fn preflight_unknown(
    conn: &scarab_forge::ForgeConnection,
    required: Vec<CapabilityRequirementDto>,
    reason: String,
) -> ConnectionPreflightDto {
    ConnectionPreflightDto {
        id: conn.id.clone(),
        kind: conn.kind.as_str().to_string(),
        status: "unknown".into(),
        checked: false,
        unavailable_reason: Some(reason),
        required,
        missing: Vec::new(),
        granted_permissions: Vec::new(),
        subscribed_events: Vec::new(),
    }
}

/// **Preflight a connection** (git-bug 90644c6): diff the forge app's *actual*
/// granted permissions and subscribed events against what Scarab needs, and
/// report the gap.
///
/// This exists because both halves of a misconfigured GitHub App fail
/// *silently*:
///
///  - **No events subscribed.** GitHub delivers `installation` /
///    `installation_repositories` regardless, so the connection registers
///    itself and `GET /v1/repos` looks healthy — while no push ever starts a
///    run. The operator's only signal is that nothing happens.
///  - **No `statuses:write`.** Every status post 403s while the run itself goes
///    green, so the forge simply never shows a check.
///
/// Until now the only defence was documentation. `GET /v1/connections` already
/// answers "does the credential resolve"; this is the same question one level
/// deeper — *and is it allowed to do the things Scarab will ask of it*.
///
/// A live forge round-trip, so it is its **own endpoint** rather than fields on
/// the list: rendering Settings must not fan out a call per connection
/// unasked-for (the same reasoning that made `supports_resync` kind-derived
/// rather than probed).
///
/// It answers **200 with `status: "unknown"`**, not 501, when the adapter cannot
/// introspect. "Unknown" is a real health state the UI must render next to the
/// credential line, and the requirement list is still worth showing; a 501 would
/// force every caller to invent that state itself.
///
/// Never returns credential material — only names, levels and event ids.
#[utoipa::path(
    get,
    path = "/v1/connections/{id}/preflight",
    summary = "Compare a connection's permissions and events with what Scarab needs",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = ConnectionPreflightDto),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired")
    )
)]
pub(crate) async fn connection_preflight(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConnectionPreflightDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;

    let required: Vec<CapabilityRequirementDto> = scarab_forge::preflight::required(conn.kind)
        .iter()
        .map(CapabilityRequirementDto::from)
        .collect();

    // No credential, no question to ask. Short-circuit BEFORE building an
    // adapter: the answer ("this connection cannot authenticate") is already
    // known, and the list's credential line is the place that says so.
    if !credential_present(&st, &conn).await {
        return Ok(Json(preflight_unknown(
            &conn,
            required,
            format!(
                "the credential `{}` does not resolve, so the forge cannot be asked",
                conn.credential_ref
            ),
        )));
    }

    // THIS connection's adapter, not the repo-routed port — the app's grants are
    // a connection-scoped fact, and a connection with nothing bound yet has no
    // repo to route through.
    let forge =
        match adapter_or_reason(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await {
            Ok(forge) => forge,
            Err(why) => return Ok(Json(preflight_unknown(&conn, required, why))),
        };

    let granted = match forge.describe_capabilities().await {
        Ok(caps) => caps,
        // The adapter cannot look at all (Forgejo, or GitHub on a fixed token).
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Ok(Json(preflight_unknown(
                &conn,
                required,
                format!(
                    "{} cannot report its granted permissions or subscribed events ({what})",
                    conn.kind.as_str()
                ),
            )))
        }
        // It could have worked and did not: a forge outage, a revoked key. Also
        // unknown; a refusal's status says what to fix.
        Err(e) => {
            let why = logged_call(&e, "read what the connection may do");
            return Ok(Json(preflight_unknown(&conn, required, why)));
        }
    };

    let missing: Vec<CapabilityRequirementDto> =
        scarab_forge::preflight::missing(conn.kind, &granted)
            .into_iter()
            .map(CapabilityRequirementDto::from)
            .collect();
    let degraded = scarab_forge::preflight::is_degraded(conn.kind, &granted);
    Ok(Json(ConnectionPreflightDto {
        id: conn.id.clone(),
        kind: conn.kind.as_str().to_string(),
        status: if degraded { "degraded" } else { "ok" }.into(),
        checked: true,
        unavailable_reason: None,
        required,
        missing,
        granted_permissions: granted
            .permissions
            .iter()
            .map(|(name, level)| GrantedPermissionDto {
                name: name.clone(),
                level: level.clone(),
            })
            .collect(),
        subscribed_events: granted.events.iter().cloned().collect(),
    }))
}

/// Whether the GitHub App a connection mints with reaches the installation
/// the connection names, as GitHub answered (git-bug 1a98a32).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ConnectionInstallationDto {
    /// `reachable`: GitHub lists the installation as the App's.
    /// `not_found`: GitHub answers 404 to the App, so the installation is
    /// another App's (or was removed) and every token request for this
    /// connection fails. `unknown`: GitHub could not be asked, or answered
    /// with another error; `detail` says why.
    pub status: String,
    pub installation_id: u64,
    /// The App asked: the one the connection mints with.
    pub app_id: u64,
    /// The App is the server's own, not one the org registered.
    pub server_app: bool,
    /// Why the status is `unknown`, as a fixed sentence per kind of failure
    /// (the private key could not be read, GitHub answered with a status,
    /// GitHub did not answer). The full error is in the server log.
    pub detail: Option<String>,
    /// When GitHub was asked (unix ms).
    pub checked_at: i64,
}

impl From<&InstallationCheck> for ConnectionInstallationDto {
    fn from(c: &InstallationCheck) -> Self {
        let (status, detail) = match &c.reach {
            InstallationReach::Reachable => ("reachable", None),
            InstallationReach::NotFound => ("not_found", None),
            InstallationReach::Unknown(why) => ("unknown", Some(why.clone())),
        };
        Self {
            status: status.into(),
            installation_id: c.asked.installation_id,
            app_id: c.asked.app_id,
            server_app: c.asked.server_app,
            detail,
            checked_at: c.checked_at,
        }
    }
}

/// **Can the connection's App reach its installation?** GitHub is asked,
/// with the JWT of the App the connection mints with, for the installation
/// the connection names (`GET /app/installations/{id}`). A connection whose
/// installation is another App's resolves its credential, yet every token
/// request fails; this is the check that shows it. The answer is kept on
/// this replica, and the connection list shows the last one.
///
/// A live GitHub call, except that an answer younger than a minute for the
/// same App and installation is returned again. A failed call is `unknown`,
/// not `not_found`, and its `detail` is a fixed sentence; the error text is
/// in the server log.
#[utoipa::path(
    get,
    path = "/v1/connections/{id}/installation",
    summary = "Ask GitHub whether a connection's App reaches its installation",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = ConnectionInstallationDto),
        (status = 400, description = "not a GitHub App installation connection"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired")
    )
)]
pub(crate) async fn connection_installation(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ConnectionInstallationDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let asked = minted_installation(&conn, st.server_github_app_id).ok_or_else(|| {
        ApiError::BadRequest(format!(
            "connection `{id}` is not a GitHub App installation"
        ))
    })?;
    // One GitHub call per connection at a time: a request that waited here
    // finds the answer the one before it recorded.
    let flight = st.installation_checks.flight(&conn.id);
    let _one_at_a_time = flight.lock().await;
    let now = st.clock.now().await.0;
    if let Some(recent) = st.installation_checks.recent(&conn.id, asked, now) {
        return Ok(Json(ConnectionInstallationDto::from(&recent)));
    }
    let check = InstallationCheck {
        asked,
        reach: installation_check::check(
            asked,
            &conn,
            &st.credential_overrides,
            st.secrets.as_deref(),
            &st.github_api_base,
        )
        .await,
        checked_at: now,
    };
    st.installation_checks.record(&conn.id, check.clone());
    Ok(Json(ConnectionInstallationDto::from(&check)))
}

/// How this server takes GitHub connections: whether it runs a GitHub App,
/// and the page that App is installed from.
#[derive(Debug, Serialize, ToSchema)]
pub struct GithubAppDto {
    /// The server runs in GitHub App mode (`SCARAB_GITHUB_APP_ID` is set), so
    /// installing the App on an account registers that account's connection.
    /// `false`: GitHub connections cannot be added from the web UI.
    pub app_mode: bool,
    /// Where an admin installs the App (`https://github.com/apps/<slug>/installations/new`).
    /// `None` when not in App mode, or when GitHub could not be asked.
    pub install_url: Option<String>,
    /// Why `install_url` is missing in App mode: the App key does not resolve,
    /// or GitHub answered with an error.
    pub unavailable_reason: Option<String>,
}

/// **The GitHub App's install page**, for the web UI's Add forge connection
/// dialog: a GitHub connection is added by installing the App, and the server
/// is the only one that can ask GitHub which App it is (`GET /app` with the
/// App's key returns its `html_url`).
///
/// A live GitHub call each time; it answers 200 with a reason, not an error,
/// when the call fails, so the dialog can still show its steps.
#[utoipa::path(
    get,
    path = "/v1/forges/github/app",
    summary = "The GitHub App this server runs and the page it is installed from",
    responses(
        (status = 200, body = GithubAppDto),
        (status = 403, description = "requires Administer on an org")
    )
)]
pub(crate) async fn github_app_info(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<GithubAppDto>, ApiError> {
    connection_caller(&st, &headers).await?;
    let none = |app_mode: bool, reason: Option<String>| GithubAppDto {
        app_mode,
        install_url: None,
        unavailable_reason: reason,
    };
    let Some(adapters) = st.forge_adapters.as_ref() else {
        return Ok(Json(none(false, None)));
    };
    let app = match adapters.github_app().await {
        Ok(Some(app)) => app,
        Ok(None) => return Ok(Json(none(false, None))),
        Err(e) => {
            return Ok(Json(none(
                true,
                Some(logged_call(&e, "read the GitHub App")),
            )))
        }
    };
    Ok(Json(match app.describe_capabilities().await {
        Ok(caps) => match caps.app_page {
            Some(page) => GithubAppDto {
                app_mode: true,
                install_url: Some(format!("{page}/installations/new")),
                unavailable_reason: None,
            },
            None => none(true, Some("GitHub did not return the App's page".into())),
        },
        Err(e) => none(true, Some(logged_call(&e, "read the GitHub App"))),
    }))
}

/// Re-sync a connection against the forge (ADR-0060 part C): ask the forge which
/// repos this credential reaches and report which of them are not enabled.
///
/// Enabling a repository is opt-in, so re-sync **creates no Project**. A repo
/// the forge reports that is not bound is listed in `available`; an admin
/// enables it from the org's repositories page (`POST
/// /v1/connections/{id}/repos`). A repo an admin disabled therefore stays
/// disabled.
///
/// The one change it makes is to an existing Project: a repo of this
/// connection's Org that is bound through a connection that does not serve
/// its owner (unassigned, or another Org's) moves to this one, with its
/// Project (git-bug 19b0a45). That is how an Org takes its repos back from a
/// legacy connection.
///
/// It **never unbinds**. Unbinding on a forge's say-so would let one failed
/// API page disable Projects and stop their Runs, so disabling stays an
/// explicit human act. `confirmed` reports the
/// overlap so a stale binding is still visible.
#[utoipa::path(
    post,
    path = "/v1/connections/{id}/resync",
    summary = "Re-sync a connection's repositories",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = ResyncResultDto),
        (status = 404, description = "no such connection, or no registry/forge wired"),
        (status = 409, description = "the connection is managed by configuration (read-only)"),
        (status = 501, description = "this forge adapter cannot enumerate repos")
    )
)]
pub(crate) async fn resync_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ResyncResultDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    // Config-owned connections are read-only here (ADR-0060 part D): their repo
    // bindings are declared in the `connections:` block, so a binding moved by
    // re-sync would live outside the source that is authoritative for them —
    // drift by another name. Refuse BEFORE talking to the forge, and say where
    // the change belongs.
    if connections_config::is_config_owned(connections.as_ref(), &id)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::Conflict(format!(
            "connection `{id}` is managed by configuration (ADR-0060 part D) — its repos are \
             declared in the `connections:` block. Add the repo there and redeploy."
        )));
    }
    // THIS connection's adapter, not the repo-routed port: enumeration is a
    // connection-scoped question, and a connection whose registry drifted to
    // empty has no repo left to route through.
    let forge = connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await?;
    // The account the connection serves, read again: a Forgejo org renamed
    // since shows its new login, under the id recorded. A first id must own
    // a bound repository: nobody named the account now.
    record_account_or_warn(&st, &conn, AccountProof::OwnsABoundRepository).await;

    let reported = match forge.list_accessible_repos().await {
        Ok(repos) => repos,
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Err(ApiError::NotImplemented(format!(
                "{} cannot enumerate repos ({what})",
                conn.kind.as_str()
            )))
        }
        Err(e) => {
            return Err(ApiError::BadRequest(logged_call(
                &e,
                "list the connection's repositories",
            )))
        }
    };
    let known: std::collections::BTreeSet<scarab_forge::RepoRef> = connections
        .repos_of(&id)
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .collect();

    let mut available = Vec::new();
    let mut moved = Vec::new();
    let mut skipped = Vec::new();
    let mut confirmed = 0usize;
    let mut reached = std::collections::BTreeSet::new();
    for repo in reported {
        let label = format!("{}/{}", repo.owner, repo.name);
        if known.contains(&repo) {
            // The forge reaches it, so a mark from an installation that
            // stopped covering it no longer holds.
            connections
                .clear_repo_unreachable(&id, &repo)
                .await
                .map_err(ApiError::from)?;
            confirmed += 1;
            reached.insert(repo);
            continue;
        }
        // A connection serves only its own Org's repos (git-bug 19b0a45). A
        // credential that reaches another owner's repo does not make it this
        // Org's. An unassigned connection serves none: a global admin
        // assigns it first.
        if conn.org.as_deref() != Some(repo.owner.as_str()) || is_reserved_org(&repo.owner) {
            skipped.push(label);
            continue;
        }
        let existing = connections.resolve(&repo).await.map_err(ApiError::from)?;
        match existing {
            // Not a Project: available to enable, and left alone.
            None => available.push(label),
            // A Project bound through a connection that does not serve its
            // owner moves here. Same mapping as every bind (Project = repo
            // name, Org = repo owner), so the Project is unchanged.
            Some(existing) if existing.connection.org.as_deref() != Some(repo.owner.as_str()) => {
                match connections
                    .bind_repo(&id, &repo, &repo.owner, &repo.name)
                    .await
                {
                    Ok(()) => {
                        // Its hook posts to the connection it left, whose
                        // endpoint now refuses it (flow audit A1).
                        if conn.kind == scarab_forge::ForgeKind::Forgejo {
                            let former = crate::base::forge::hooks::connection_webhook_url(
                                &st.public_url,
                                &existing.connection.id,
                            );
                            hook_or_warn(&st, &conn, &repo, vec![former]).await;
                        }
                        moved.push(label)
                    }
                    Err(scarab_forge::RegistryError::BoundElsewhere { .. }) => skipped.push(label),
                    Err(e) => return Err(ApiError::from(e)),
                }
            }
            // Bound through another connection of this Org: it stays there.
            Some(_) => skipped.push(label),
        }
    }
    // Which repository on the forge each Project is (flow audit B11): read
    // for every binding of this connection the forge reaches. One with no
    // id recorded yet (bound before ids were, or the forge could not be read
    // then) records it; one the server's start read with nobody acting is
    // marked read by an admin when the forge answers the same id
    // (pre-release verification 0.14.0 F2). A recorded id is never replaced:
    // another answer is a repository created again, which opens its
    // Diagnosis (git-bug 38f1443), and the recorded one closes an open one.
    let identity = identity_ports(&st, connections.as_ref());
    for repo in connections.repos_of(&id).await.map_err(ApiError::from)? {
        let label = format!("{}/{}", repo.owner, repo.name);
        if !(reached.contains(&repo) || moved.contains(&label)) {
            continue;
        }
        pin_repo_identity(
            identity,
            forge.as_ref(),
            &conn,
            &repo,
            scarab_forge::ForgeIdRead::ByAdmin,
        )
        .await;
    }
    // A hook still on the shared endpoint (its move at the server's start
    // failed) is moved now (flow audit A1). A repo with no hook recorded is
    // left alone: it may have been enabled without one.
    if conn.kind == scarab_forge::ForgeKind::Forgejo {
        let hooks = connections.repo_hooks(&id).await.map_err(ApiError::from)?;
        for (repo, hook) in hooks {
            if hook == Some(scarab_forge::RepoHook::Shared) && !moved_repo(&moved, &repo) {
                hook_or_warn(&st, &conn, &repo, Vec::new()).await;
            }
        }
    }
    Ok(Json(ResyncResultDto {
        available,
        moved,
        skipped,
        confirmed,
    }))
}

fn moved_repo(moved: &[String], repo: &scarab_forge::RepoRef) -> bool {
    moved.contains(&format!("{}/{}", repo.owner, repo.name))
}

/// Read the Forgejo account `conn` serves from the forge, with the
/// connection's own credential, and record its id and login
/// ([`record_forgejo_account`]), recording a first id on `proof`. A failure
/// is logged and changes nothing else: a sign-in that needs the id reads it
/// again.
async fn record_account_or_warn(
    st: &AppState,
    conn: &scarab_forge::ForgeConnection,
    proof: AccountProof,
) {
    if conn.kind != scarab_forge::ForgeKind::Forgejo {
        return;
    }
    let Some(connections) = st.connections.as_ref() else {
        return;
    };
    let Ok(adapter) =
        connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), conn).await
    else {
        tracing::warn!(connection = %conn.id, "no forge adapter to read the connection's Forgejo account with; a sign-in reads it later");
        return;
    };
    match record_forgejo_account(connections.as_ref(), adapter.as_ref(), conn, proof).await {
        Ok(Some(account)) => {
            prove_unproven_ids(connections.as_ref(), adapter.as_ref(), &conn.id, account).await
        }
        Ok(None) => {}
        Err(why) => {
            tracing::warn!(connection = %conn.id, org = ?conn.org, error = %why, "could not record the connection's Forgejo account; a sign-in reads it later");
        }
    }
}

/// Register `repo`'s hook during a re-sync; a failure is logged, and the
/// next re-sync or start tries again.
async fn hook_or_warn(
    st: &AppState,
    conn: &scarab_forge::ForgeConnection,
    repo: &scarab_forge::RepoRef,
    replaces: Vec<String>,
) {
    match try_register_webhook(st, conn, repo, replaces)
        .await
        .failure()
    {
        None => tracing::info!(
            connection = %conn.id,
            repo = %format!("{}/{}", repo.owner, repo.name),
            "re-sync: the hook posts to the connection's endpoint now"
        ),
        Some(e) => tracing::warn!(
            connection = %conn.id,
            repo = %format!("{}/{}", repo.owner, repo.name),
            error = %e,
            "re-sync: the hook could not be registered"
        ),
    }
}

/// Mint the ids for a manually-created connection: `(connection_id,
/// credential_ref)`.
///
/// Both are **server-generated** and correlated by construction, so a
/// connection can never be pointed at another connection's credential by an
/// operator typo — the handle is not an input. The random suffix keeps two
/// connections to the same host distinct (and their credentials separate),
/// which a host-derived name could not.
fn mint_connection_ids(kind: scarab_forge::ForgeKind) -> (String, String) {
    let suffix = Uuid::new_v4().simple().to_string();
    let id = format!("{}-{}", kind.as_str(), &suffix[..8]);
    let credential_ref = format!("{id}-credential");
    (id, credential_ref)
}

/// Create a forge connection with a **credential write-through** (ADR-0060 part
/// D): the token in the request body is stored in `SecretProvider` under a
/// server-generated handle in the reserved [`FORGE_CREDENTIALS_ORG`] scope, and
/// the connection row records only that handle.
///
/// This is the manual/UI half of part D and the reason Forgejo can be onboarded
/// at all: GitHub registers itself when the App is installed, but a Forgejo
/// instance has no such event, so without this endpoint its only route into the
/// registry was a hand-written database row.
///
/// The credential is **write-only** in the strong sense — it is written before
/// the connection row exists, never read back by any endpoint, and the response
/// carries only the generated handle. Order matters: writing the secret first
/// means a failure leaves an orphan secret (harmless, overwritten on retry)
/// rather than a connection whose credential never landed (a live row that
/// silently cannot authenticate).
#[utoipa::path(
    post,
    path = "/v1/connections",
    summary = "Create a forge connection, writing its credential through to the secret store",
    request_body = CreateConnectionRequest,
    responses(
        (status = 201, body = CreatedConnectionDto),
        (status = 400, description = "unknown kind, non-creatable kind, a malformed base URL, or a missing or reserved org"),
        (status = 403, description = "requires Administer on the org; a new org needs a global admin"),
        (status = 404, description = "no connection registry or secret store wired"),
        (status = 409, description = "the org already has a connection to that forge and base URL, or one to another forge or host")
    )
)]
pub(crate) async fn create_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    StrictJson(req): StrictJson<CreateConnectionRequest>,
) -> Result<(StatusCode, Json<CreatedConnectionDto>), ApiError> {
    let (caller, global) = connection_caller(&st, &headers).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    // The Org it serves (git-bug 19b0a45). An admin of that Org may add it;
    // an Org that does not exist yet needs a global admin, as the first
    // connection of a fresh install always has.
    let org = req.org.trim().to_string();
    validate_org_name(&org)?;
    if !global {
        let exists = connections
            .list_orgs()
            .await
            .map_err(ApiError::from)?
            .contains(&org);
        let administers = caller
            .may(
                &st,
                Action::Administer,
                &scarab_identity::Scope::Org(org.clone()),
            )
            .await?;
        if !exists || !administers {
            return Err(ApiError::Forbidden);
        }
    }
    // No secret store means no write-through target. Refusing is the only honest
    // answer: a connection row with an unresolvable credential is a row that
    // cannot serve a single call.
    let secrets = st.secrets.as_ref().ok_or(ApiError::NotFound)?;

    let kind = scarab_forge::ForgeKind::from_str_token(req.kind.trim())
        .ok_or_else(|| ApiError::BadRequest(format!("unknown forge kind `{}`", req.kind)))?;
    // GitHub's registration IS the App installation (ADR-0060 part C) — Scarab
    // cannot install an App, so a row created here would be a connection to an
    // installation that may not exist. Say so instead of accepting a lie.
    if kind == scarab_forge::ForgeKind::GitHub {
        return Err(ApiError::BadRequest(
            "GitHub connections register themselves when the Scarab App is installed — \
             install it on the account instead of creating a connection here"
                .into(),
        ));
    }
    let base_url =
        crate::base::config::forge_base_url(&req.base_url).map_err(ApiError::BadRequest)?;
    if req.credential.trim().is_empty() {
        return Err(ApiError::BadRequest("credential is required".into()));
    }

    // One connection per (org, kind, base URL). Two rows for one host in one
    // Org would each carry their own credential and each claim to serve it —
    // an ambiguity with no upside, and the shape an accidental double-submit
    // produces. Two Orgs on one host each have their own (git-bug 19b0a45).
    let existing = connections
        .list_connections()
        .await
        .map_err(ApiError::from)?;
    if let Some(dupe) = existing.iter().find(|c| {
        c.kind == kind && c.base_url == base_url && c.org.as_deref() == Some(org.as_str())
    }) {
        return Err(ApiError::Conflict(format!(
            "connection `{}` already serves {base_url} for org `{org}`",
            dupe.id
        )));
    }

    // The id carries 32 random bits and the row is written by id, so one
    // that names a connection already there is minted again rather than
    // written over it (flow audit 0.14.0 L32).
    let (id, credential_ref) = loop {
        let minted = mint_connection_ids(kind);
        if !existing.iter().any(|c| c.id == minted.0) {
            break minted;
        }
    };
    let connection = scarab_forge::ForgeConnection {
        id: id.clone(),
        kind,
        base_url,
        credential_ref: credential_ref.clone(),
        org: Some(org.clone()),
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    // The rule `PUT …/org` applies ([`assign_base_refusal`]): an Org served
    // by one forge or host takes no connection to another (flow audit C15).
    if let Some(other) = existing
        .iter()
        .find(|c| c.org.as_deref() == Some(org.as_str()) && !same_forge(c, &connection))
    {
        return Err(ApiError::Conflict(format!(
            "org `{org}` has connection `{}` to {}, another forge or host than {}; an \
             account of the same name there is not known to be the same account",
            other.id, other.base_url, connection.base_url
        )));
    }
    secrets
        .put(
            &scarab_secrets::SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.to_string(),
            },
            scarab_secrets::Secret {
                key: credential_ref.clone(),
                value: req.credential.trim().as_bytes().to_vec(),
            },
        )
        .await
        .map_err(secret_err)?;
    // The connection's own webhook secret (flow audit A1): its hooks are
    // signed with it, and only its endpoint verifies with it. Made before
    // the row, as the credential is; never returned.
    webhook_secrets::ensure_webhook_secret(secrets.as_ref(), &id)
        .await
        .map_err(secret_err)?;
    // The checks above read the list without a lock, so two creates for
    // one Org could both pass them (flow audit 0.14.0 L32). The row is
    // written unassigned and then assigned under the Org's lock, which
    // decides the same two rules again against the connections assigned to
    // the Org then; a refusal removes what this request wrote.
    let registry = |e: scarab_forge::RegistryError| ApiError::from(e);
    connections
        .put_connection(&scarab_forge::ForgeConnection {
            org: None,
            ..connection
        })
        .await
        .map_err(registry)?;
    let change = scarab_forge::ConnectionChange {
        by: &caller.principal.subject,
        at: st.clock.now().await.0,
    };
    let assigned = connections
        .assign_connection_org(&id, &org, change, &|view| {
            let assigned = || {
                view.servers
                    .iter()
                    .filter(|c| c.org.as_deref() == Some(org.as_str()))
            };
            if let Some(dupe) = assigned().find(|c| same_forge(c, &view.conn)) {
                return Some(format!(
                    "connection `{}` already serves {} for org `{org}`",
                    dupe.id, dupe.base_url
                ));
            }
            assigned().next().map(|other| {
                format!(
                    "org `{org}` has connection `{}` to {}, another forge or host than {}; an \
                     account of the same name there is not known to be the same account",
                    other.id, other.base_url, view.conn.base_url
                )
            })
        })
        .await;
    let refusal = match assigned {
        Ok(Ok(conn)) => {
            record_account_or_warn(&st, &conn, AccountProof::NamedNow).await;
            None
        }
        Ok(Err(reason)) => Some(ApiError::Conflict(reason)),
        Err(e) => Some(registry(e)),
    };
    if let Some(refusal) = refusal {
        connections
            .delete_connection(&id, change)
            .await
            .map_err(registry)?;
        remove_connection_secrets(secrets.as_ref(), &id, Some(&credential_ref))
            .await
            .map_err(secret_err)?;
        return Err(refusal);
    }
    Ok((
        StatusCode::CREATED,
        Json(CreatedConnectionDto { id, credential_ref }),
    ))
}

/// `PUT /v1/connections/{id}/org` body. A key it does not name is 400.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AssignConnectionOrgRequest {
    /// The Org the connection is to serve: the forge owner whose
    /// repositories it binds.
    pub org: String,
}

/// `PUT /v1/connections/{id}/org` result.
#[derive(Debug, Serialize, ToSchema)]
pub struct ConnectionOrgDto {
    pub id: String,
    pub org: String,
}

/// Assign a connection to an Org (git-bug 19b0a45): a global admin's
/// explicit act, the only way an unassigned connection gets an Org other
/// than its installation delivery.
///
/// Refused (409, with the reason) when a repo bound through the connection
/// is not the Org's, or when an Org of that name already exists and is
/// served by another forge or host, or by no connection at all: the same
/// rule the installation delivery applies.
///
/// When it was the last connection of the Org it served before, that Org loses
/// the roles its forge gave, as when the connection is deleted.
#[utoipa::path(
    put,
    path = "/v1/connections/{id}/org",
    summary = "Assign a forge connection to an org (global admins)",
    params(("id" = String, Path, description = "connection id")),
    request_body = AssignConnectionOrgRequest,
    responses(
        (status = 200, body = ConnectionOrgDto),
        (status = 400, description = "not an org name: empty, longer than 100 characters, containing `/`, spaces or control characters, `.` or `..`, `_`-prefixed, or one of the reserved names `settings`, `orgs`, `account`, `security`"),
        (status = 403, description = "requires a global admin"),
        (status = 404, description = "no such connection, or no registry wired"),
        (status = 409, description = "a bound repo is not the org's, the org is served by another forge or by no connection, or the connection is managed by configuration")
    )
)]
pub(crate) async fn assign_connection_org(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    StrictJson(req): StrictJson<AssignConnectionOrgRequest>,
) -> Result<Json<ConnectionOrgDto>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    if !caller.may_globally(Action::Administer) {
        return Err(ApiError::Forbidden);
    }
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let conn = connections
        .get_connection(&id)
        .await
        .map_err(ApiError::from)?
        .ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "the org it serves").await?;
    let org = req.org.trim().to_string();
    validate_org_name(&org)?;
    // A connection of a GitHub App an Org registered serves that Org only
    // (git-bug 0765b19).
    if let Some(app) = scarab_forge::github_app_of(&conn) {
        if conn.org.as_deref() != Some(org.as_str()) {
            return Err(ApiError::Conflict(format!(
                "connection `{id}` mints with GitHub App {app}, which org `{}` registered; it \
                 serves that org only",
                conn.org.as_deref().unwrap_or("")
            )));
        }
    }
    if conn.org.as_deref() != Some(org.as_str()) {
        // Decided and written under the store's hold on the connection and
        // the Org, so a concurrent assign or bind cannot slip in between.
        let change = scarab_forge::ConnectionChange {
            by: &caller.principal.subject,
            at: st.clock.now().await.0,
        };
        let outcome = connections
            .assign_connection_org(&id, &org, change, &|view| admin_assign_refusal(view, &org))
            .await
            .map_err(ApiError::from)?;
        match outcome {
            // A Forgejo connection serves the account its new org names.
            Ok(assigned) => record_account_or_warn(&st, &assigned, AccountProof::NamedNow).await,
            Err(reason) => {
                return Err(ApiError::Conflict(format!(
                    "connection `{id}` cannot serve org `{org}`: {reason}"
                )))
            }
        }
    }
    Ok(Json(ConnectionOrgDto { id, org }))
}

/// Query for [`delete_connection`]: the acknowledgement that removing a
/// connection disables the repositories it serves. A key it does not name is
/// 400.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteConnectionQuery {
    /// Confirm that the connection's repo bindings (its **Projects**) go with
    /// it, so those repositories stop running. Their overlays, privilege
    /// grants, secrets and role bindings are keyed by the Project's name and
    /// stay (flow audit M6). Without it, a connection that still has bindings
    /// is refused.
    #[serde(default)]
    pub unbind_repos: bool,
}

/// Delete a forge connection (ADR-0060 part D) and, when it is no longer
/// referenced, its write-through credential.
///
/// Two deliberate safeties:
///
///  1. **Bound repos block the delete** unless `unbind_repos=true`. A Project
///     *is* a repo binding, so deleting a connection disables its Projects,
///     as unbinding each would: the bindings go, and the overlays, privilege
///     grants, secrets and role bindings keyed by their names stay, and apply
///     again if a repo of that name is bound later (flow audit M6). The
///     forge-side hooks stay too.
///  2. **A shared credential survives.** Every GitHub App installation points at
///     the one `github-app` handle, so deleting one installation must not pull
///     the material out from under the others. The secret is removed only when
///     no remaining connection references that handle.
///
/// With an Org's last connection go the roles its forge gave there, each with
/// a `forge_role.ended` event: nobody would notice any more when one of those
/// people leaves the forge account. Roles an admin gave stay, and so do API
/// tokens and places on approver lists and in groups, which do nothing while
/// their person holds no role. `GET /v1/orgs/{org}/forge-roles` counts the
/// people beforehand.
#[utoipa::path(
    delete,
    path = "/v1/connections/{id}",
    summary = "Delete a forge connection and its unreferenced credential",
    params(
        ("id" = String, Path, description = "connection id"),
        ("unbind_repos" = Option<bool>, Query, description = "acknowledge that the connection's Projects are disabled with it; their settings are kept")
    ),
    responses(
        (status = 204, description = "connection deleted"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired"),
        (status = 409, description = "the connection still has bound repos (Projects), or holds a repo of another org")
    )
)]
pub(crate) async fn delete_connection(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<DeleteConnectionQuery>,
) -> Result<StatusCode, ApiError> {
    let (conn, caller) = connection_and_caller(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "the connection itself").await?;

    let bound = connections.repos_of(&id).await.map_err(ApiError::from)?;
    // A connection that serves an Org takes only that Org's Projects with
    // it. A binding of another owner (left by an old re-sync, or by a
    // config whose `org:` changed) is not its admins' to remove: unbinding
    // it would delete another Org's Project (git-bug 19b0a45).
    if let Some(org) = conn.org.as_deref() {
        let mut foreign = Vec::new();
        for repo in &bound {
            let homed = connections
                .resolve(repo)
                .await
                .map_err(ApiError::from)?
                .map(|r| r.org);
            if repo.owner != org || homed.as_deref().is_some_and(|h| h != org) {
                foreign.push(format!("{}/{}", repo.owner, repo.name));
            }
        }
        if !foreign.is_empty() {
            return Err(ApiError::Conflict(format!(
                "connection `{id}` serves org `{org}` but also holds {} of another org: {}. \
                 It cannot be removed while it does. Move them first: their own org re-syncs \
                 or adds them on its connection",
                foreign.len(),
                foreign.join(", ")
            )));
        }
    }
    if !bound.is_empty() && !q.unbind_repos {
        let names: Vec<String> = bound
            .iter()
            .map(|r| format!("{}/{}", r.owner, r.name))
            .collect();
        return Err(ApiError::Conflict(format!(
            "connection `{id}` still serves {} project(s): {} — pass unbind_repos=true to disable them with it (their settings are kept)",
            names.len(),
            names.join(", ")
        )));
    }

    let change = scarab_forge::ConnectionChange {
        by: &caller.principal.subject,
        at: st.clock.now().await.0,
    };
    connections
        .delete_connection(&id, change)
        .await
        .map_err(ApiError::from)?;
    // Its Projects went with it: their open Diagnoses close now, not at the
    // next repository check.
    crate::api::forge::repo_identity::sweep_diagnoses(&st).await;

    // The credential outlives the row only if something else still points at
    // it — any connection, in any Org: the App credential is shared.
    if let Some(secrets) = st.secrets.as_ref() {
        let still_referenced = connections
            .list_connections()
            .await
            .map_err(ApiError::from)?
            .iter()
            .any(|c| c.credential_ref == conn.credential_ref);
        let credential_ref = (!still_referenced).then_some(conn.credential_ref.as_str());
        remove_connection_secrets(secrets.as_ref(), &id, credential_ref)
            .await
            .map_err(secret_err)?;
    }
    st.hook_secrets.forget(&id);
    Ok(StatusCode::NO_CONTENT)
}

/// Refuse a write to a connection that **configuration owns** (ADR-0060 part D).
///
/// A config-declared connection is authoritative and read-only in-product: its
/// `base_url`, credential and repo bindings are whatever the `connections:` block
/// says at boot. A UI write here would either be reverted on the next deploy or
/// silently diverge from the source of truth — the config-vs-DB dual-write drift
/// part D exists to prevent. So the answer is 409 plus *where the change belongs*,
/// not a quiet no-op.
///
/// Read paths (`GET`, `available-repos`) stay open: seeing a config-owned
/// connection is exactly how an admin confirms the deploy took effect.
pub(crate) async fn deny_if_config_owned(
    connections: &Arc<dyn scarab_forge::ForgeConnectionStore>,
    id: &str,
    what: &str,
) -> Result<(), ApiError> {
    if connections_config::is_config_owned(connections.as_ref(), id)
        .await
        .map_err(ApiError::from)?
    {
        return Err(ApiError::Conflict(format!(
            "connection `{id}` is managed by configuration (ADR-0060 part D) — {what} is \
             declared in the `connections:` block. Change it there and redeploy."
        )));
    }
    Ok(())
}
