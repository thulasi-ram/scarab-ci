//! GitHub Apps an Org admin registers for the Org (git-bug 0765b19):
//! `/v1/orgs/{org}/github-apps*`, moving a connection to another App
//! (`PUT /v1/connections/{id}/github-app`), and what an installation
//! delivery of a registered App does to the registry.
//!
//! A registration serves one Org. Its installations become that Org's
//! connections, named `github-install-<id>` as the server App's are, and
//! only after GitHub, asked with the App's own key, confirms the
//! installation is the App's: whoever holds an App's webhook secret can sign
//! any body, so nothing a delivery says about an installation is believed.
//! The App's key and webhook secret are kept in the secret store and never
//! returned.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use scarab_engine::DbError;
use scarab_forge::{
    github_app_credential_ref, github_app_of, ForgeConnection, ForgeConnectionStore, ForgeKind,
    GithubAppDelete, GithubAppStore, OrgAssignView, RegisteredGithubApp,
};
use scarab_forge_github::{AppCallError, AppInstallation, GithubAppClient};
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::{authorize_scoped_caller, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::connections_config;
use crate::base::forge::github_apps::{app_client, AppSecrets};
use crate::base::forge::installation_check::{server_app_client, ServerKeyError};
use crate::base::orgs::{
    note_org, refuse_reserved_org, secret_err, validate_org_name, GITHUB_APP_CREDENTIAL_REF,
};
use crate::state::AppState;

/// How long the previous webhook secret still verifies after a rotation
/// GitHub confirmed: deliveries GitHub signed before it took the new one.
const PREVIOUS_HOOK_SECRET_MS: i64 = 10 * 60 * 1000;

/// How long both webhook secrets verify after a rotation whose outcome is
/// not known (GitHub did not answer): a leaked old secret stops working
/// after a day even if no rotation is confirmed.
const UNCONFIRMED_HOOK_SECRET_MS: i64 = 24 * 60 * 60 * 1000;

fn registry(e: scarab_forge::RegistryError) -> ApiError {
    ApiError::Db(DbError::Other(e.to_string()))
}

/// What an admin who registers an App is told of `e`: GitHub's own answer
/// about their App or its key. A call with no answer, or a 5xx, says so; its
/// text is in the log.
fn call_words(e: AppCallError) -> String {
    match e {
        AppCallError::Unknown(why) => {
            tracing::warn!(error = %why, "a call to GitHub about a registered App has no answer");
            "GitHub did not answer, or answered with a server error".into()
        }
        answered => answered.to_string(),
    }
}

/// The answer for a GitHub call that failed: a key GitHub does not take or
/// a request it refused is the caller's to fix (400); no answer, or a 5xx,
/// is 502.
fn github_err(what: &str, e: AppCallError) -> ApiError {
    match e {
        AppCallError::Key(why) => ApiError::BadRequest(why),
        e @ AppCallError::Refused { .. } => {
            ApiError::BadRequest(format!("{what}: {}", call_words(e)))
        }
        e @ AppCallError::Unknown(_) => ApiError::BadGateway(format!("{what}: {}", call_words(e))),
    }
}

/// The URL every registered App's webhook posts to.
fn webhook_url(st: &AppState) -> String {
    format!("{}/webhooks/github", st.public_url.trim_end_matches('/'))
}

/// Why GitHub could not deliver to this server's public URL, or `None`.
fn unreachable_public_url(st: &AppState) -> Option<String> {
    let url = reqwest::Url::parse(&st.public_url).ok()?;
    let host = url.host_str().unwrap_or_default();
    let loopback = host == "localhost"
        || host.ends_with(".localhost")
        || host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified());
    loopback.then(|| {
        format!(
            "this server's public URL ({}) is a loopback address, so GitHub cannot deliver to \
             it; set SCARAB_PUBLIC_URL to the address GitHub reaches the server at",
            st.public_url
        )
    })
}

/// One registered GitHub App, as the org's Connections settings show it.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgGithubAppDto {
    /// GitHub's id of the App.
    pub app_id: u64,
    pub org: String,
    pub slug: String,
    pub name: String,
    /// The account that owns the App on GitHub.
    pub owner_login: String,
    /// The App's page on GitHub.
    pub html_url: String,
    /// Where an admin installs the App on an account.
    pub install_url: String,
    /// GitHub confirmed the App's webhook URL and secret. `false`: deliveries
    /// may be refused; rotate the webhook secret.
    pub webhook_confirmed: bool,
    pub registered_by: String,
    /// Unix ms.
    pub registered_at: i64,
    /// When the key was last replaced (unix ms).
    pub key_replaced_at: Option<i64>,
    /// The connections that mint with this App.
    pub connections: Vec<String>,
    /// The server's own App has this id, so the server's webhook secret
    /// verifies its deliveries, not this registration's.
    pub shadowed: bool,
}

/// `GET /v1/orgs/{org}/github-apps`.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgGithubAppsDto {
    pub apps: Vec<OrgGithubAppDto>,
    /// The URL an App's webhook must post to: enter it on GitHub, with the
    /// webhook active, when you create the App.
    pub webhook_url: String,
    /// This server runs a GitHub App of its own.
    pub server_app: bool,
}

/// `POST /v1/orgs/{org}/github-apps` body. A key it does not name is 400.
// No `Debug`: it carries a private key.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterGithubAppRequest {
    /// GitHub's id of the App (its settings page, "App ID").
    pub app_id: u64,
    /// One of the App's private keys (PEM). Write-only.
    pub private_key: String,
    /// Point the App's webhook at this server even when it posts somewhere
    /// else now. Without it, such an App is refused with 409 and the URL it
    /// posts to.
    #[serde(default)]
    pub replace_webhook_url: bool,
}

/// `PUT /v1/orgs/{org}/github-apps/{app_id}/key` body.
// No `Debug`: it carries a private key.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplaceGithubAppKeyRequest {
    /// A private key of the same App (PEM). Write-only.
    pub private_key: String,
}

/// What became of one of the App's installations.
#[derive(Debug, Serialize, ToSchema)]
pub struct AppInstallationResultDto {
    pub installation_id: u64,
    pub account_login: String,
    /// GitHub's id of the account the installation is on.
    pub account_id: u64,
    /// `registered` (a connection of the org now), `exists` (it was), `other_app`
    /// (its connection mints with another App: move it to this one),
    /// `needs_confirmation` (on an account known to be the org's only by its
    /// login: Find installations with `?confirm=<installation_id>` registers
    /// it), or `refused` (`reason` says why).
    pub outcome: String,
    pub connection: String,
    pub reason: Option<String>,
}

/// `POST /v1/orgs/{org}/github-apps` and `.../sync` answer.
#[derive(Debug, Serialize, ToSchema)]
pub struct GithubAppInstallationsDto {
    pub app: OrgGithubAppDto,
    pub installations: Vec<AppInstallationResultDto>,
    /// Why the installations could not be listed, when they could not.
    pub installations_unavailable: Option<String>,
}

/// `PUT /v1/connections/{id}/github-app` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetConnectionGithubAppRequest {
    /// A GitHub App the connection's org registered, or `null` for the
    /// server's own App.
    pub app_id: Option<u64>,
}

fn private_key_refusal(key: &str) -> Option<String> {
    key.trim()
        .is_empty()
        .then(|| "private_key is required".to_string())
}

impl crate::base::error::BodyRules for RegisterGithubAppRequest {
    fn refusal(&self) -> Option<String> {
        private_key_refusal(&self.private_key)
    }
}

impl crate::base::error::BodyRules for ReplaceGithubAppKeyRequest {
    fn refusal(&self) -> Option<String> {
        private_key_refusal(&self.private_key)
    }
}

impl crate::base::error::BodyRules for SetConnectionGithubAppRequest {}

/// The caller, refused unless it administers `org` (or holds the global
/// role), for a write to `org`'s Apps that does `what`: a reserved org
/// registers no App.
async fn org_admin_writing(
    st: &AppState,
    headers: &HeaderMap,
    org: &str,
    what: &str,
) -> Result<Caller, ApiError> {
    let scope = scarab_identity::Scope::Org(org.to_string());
    let caller = authorize_scoped_caller(st, headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_org(org, what)?;
    Ok(caller)
}

struct Stores<'a> {
    connections: &'a dyn ForgeConnectionStore,
    apps: &'a dyn GithubAppStore,
    secrets: &'a dyn scarab_secrets::SecretProvider,
}

fn stores(st: &AppState) -> Result<Stores<'_>, ApiError> {
    Ok(Stores {
        connections: st.connections.as_deref().ok_or(ApiError::NotFound)?,
        apps: st.github_apps.as_deref().ok_or(ApiError::NotFound)?,
        secrets: st.secrets.as_deref().ok_or(ApiError::NotFound)?,
    })
}

/// Org `org`'s App `app_id`; 404 when the org registered no such App.
async fn app_of_org(
    apps: &dyn GithubAppStore,
    org: &str,
    app_id: u64,
) -> Result<RegisteredGithubApp, ApiError> {
    apps.github_app(app_id)
        .await
        .map_err(registry)?
        .filter(|a| a.org == org)
        .ok_or(ApiError::NotFound)
}

async fn app_dto(
    st: &AppState,
    apps: &dyn GithubAppStore,
    app: RegisteredGithubApp,
) -> Result<OrgGithubAppDto, ApiError> {
    let connections = apps
        .connections_of_github_app(app.app_id)
        .await
        .map_err(registry)?;
    Ok(OrgGithubAppDto {
        install_url: format!("{}/installations/new", app.html_url.trim_end_matches('/')),
        shadowed: st.server_github_app_id == Some(app.app_id),
        app_id: app.app_id,
        org: app.org,
        slug: app.slug,
        name: app.name,
        owner_login: app.owner_login,
        html_url: app.html_url,
        webhook_confirmed: app.hook_confirmed,
        registered_by: app.registered_by,
        registered_at: app.registered_at,
        key_replaced_at: app.key_replaced_at,
        connections,
    })
}

/// Who asked for an installation to become a connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallationBy {
    /// An installation delivery: nobody saw the account.
    Delivery,
    /// An org admin, with a passkey (registration, Find installations).
    /// `confirmed` is the installation the admin confirmed after seeing its
    /// account (`?confirm=<installation_id>`).
    Admin { confirmed: Option<u64> },
}

/// Why installation `inst` of registered App `app` may not become
/// `view.conn`'s Org, or `None`: decided under the store's hold on the
/// connection and the Org, against the connections that serve the Org then.
/// The Org takes no connection to another forge or host. When a connection
/// serving it knows its GitHub account id, the installation must be on that
/// account. When none does, an installation on the account that owns the
/// App is taken (an id: a login can be renamed and taken by another
/// account). One on an account whose login is the Org's name is taken only
/// once an admin, shown the account, confirmed that installation (red team
/// B8): on a public App, an account that took the org's old login could
/// install it.
fn app_installation_refusal(
    view: &OrgAssignView,
    app: &RegisteredGithubApp,
    inst: &AppInstallation,
    by: InstallationBy,
) -> Option<Refusal> {
    let org = app.org.as_str();
    let same_forge = |c: &ForgeConnection| {
        c.kind == view.conn.kind
            && c.base_url.trim_end_matches('/') == view.conn.base_url.trim_end_matches('/')
    };
    if let Some(other) = view.servers.iter().find(|c| !same_forge(c)) {
        return Some(Refusal::Refused(format!(
            "org `{org}` has connection `{}` to {}, another forge or host",
            other.id, other.base_url
        )));
    }
    let known: Vec<u64> = view
        .servers
        .iter()
        .filter(|c| c.org.as_deref() == Some(org))
        .filter_map(|c| c.account_id)
        .collect();
    if known.contains(&inst.account_id) {
        return None;
    }
    if let Some(theirs) = known.first() {
        return Some(Refusal::Refused(format!(
            "org `{org}` is served by GitHub account {theirs}; the installation is on account \
             `{}` ({})",
            inst.account_login, inst.account_id
        )));
    }
    if inst.account_id == app.owner_id {
        return None;
    }
    let named_like_org = inst.account_login.eq_ignore_ascii_case(org);
    match by {
        InstallationBy::Admin { confirmed } if named_like_org => {
            (confirmed != Some(inst.id)).then_some(Refusal::NeedsConfirmation)
        }
        InstallationBy::Admin { .. } => Some(Refusal::Refused(format!(
            "the installation is on account `{}`, which neither owns the App nor is named \
             `{org}`",
            inst.account_login
        ))),
        InstallationBy::Delivery => Some(Refusal::Refused(format!(
            "the installation is on account `{}` ({}), not on the account that owns the App; \
             an org admin adds it with Find installations",
            inst.account_login, inst.account_id
        ))),
    }
}

/// Why an installation was not registered.
enum Refusal {
    Refused(String),
    /// On an account known to be the Org's only by its login: registered
    /// once an admin confirms it.
    NeedsConfirmation,
}

impl Refusal {
    fn reason(&self, inst: &AppInstallation) -> String {
        match self {
            Refusal::Refused(why) => why.clone(),
            Refusal::NeedsConfirmation => format!(
                "the installation is on account `{}` ({}), which is named like the org but \
                 neither owns the App nor serves the org yet; confirm it to register it",
                inst.account_login, inst.account_id
            ),
        }
    }
}

/// What [`register_installation_connection`] did.
pub(crate) enum InstallationOutcome {
    Registered(String),
    Exists(String),
    OtherApp(String),
    NeedsConfirmation(String, String),
    Refused(String, String),
}

impl InstallationOutcome {
    fn dto(self, inst: &AppInstallation) -> AppInstallationResultDto {
        let (outcome, connection, reason) = match self {
            InstallationOutcome::Registered(c) => ("registered", c, None),
            InstallationOutcome::Exists(c) => ("exists", c, None),
            InstallationOutcome::OtherApp(c) => ("other_app", c, None),
            InstallationOutcome::NeedsConfirmation(c, why) => ("needs_confirmation", c, Some(why)),
            InstallationOutcome::Refused(c, why) => ("refused", c, Some(why)),
        };
        AppInstallationResultDto {
            installation_id: inst.id,
            account_login: inst.account_login.clone(),
            account_id: inst.account_id,
            outcome: outcome.into(),
            connection,
            reason,
        }
    }
}

/// Make installation `inst` of registered App `app` a connection of the
/// App's Org. `inst` is what GitHub answered to the App's own key, never a
/// delivery's word. A connection of that installation that mints with
/// another App is left as it is (an admin moves it). The row is inserted
/// unassigned, only when no connection has its id, and then assigned under
/// the Org's lock ([`ForgeConnectionStore::assign_connection_org`]), which
/// decides [`app_installation_refusal`]; a refusal removes the row while it
/// is still unassigned and this App's, so a request that assigned it in the
/// meantime keeps it (red team B7). A row of this App left unassigned (a
/// registration that stopped between the two steps) is assigned again.
pub(crate) async fn register_installation_connection(
    st: &AppState,
    connections: &dyn ForgeConnectionStore,
    apps: &dyn GithubAppStore,
    app: &RegisteredGithubApp,
    inst: &AppInstallation,
    by: InstallationBy,
) -> Result<InstallationOutcome, ApiError> {
    let id = format!("github-install-{}", inst.id);
    let conn = match connections.get_connection(&id).await.map_err(registry)? {
        Some(conn) => conn,
        None => {
            let conn = ForgeConnection {
                id: id.clone(),
                kind: ForgeKind::GitHub,
                base_url: st.github_api_base.clone(),
                credential_ref: github_app_credential_ref(app.app_id),
                org: None,
                installation_id: Some(inst.id),
                account_id: Some(inst.account_id),
                account_login: Some(inst.account_login.clone()),
            };
            if apps.insert_app_connection(&conn).await.map_err(registry)? {
                conn
            } else {
                // Another request wrote it first: decide on what it wrote.
                connections
                    .get_connection(&id)
                    .await
                    .map_err(registry)?
                    .ok_or(ApiError::Conflict(format!(
                        "connection `{id}` changed while it was registered; try again"
                    )))?
            }
        }
    };
    if github_app_of(&conn) != Some(app.app_id) {
        return Ok(InstallationOutcome::OtherApp(id));
    }
    if conn.org.is_some() {
        return Ok(InstallationOutcome::Exists(id));
    }
    // The decision is made under the store's hold; whether it asked for a
    // confirmation is kept beside the reason it gives.
    let needs_confirmation = std::sync::atomic::AtomicBool::new(false);
    // It serves no Org yet, so no role ends with this.
    let change = scarab_forge::ConnectionChange {
        by: "server:github_app_installation",
        at: st.clock.now().await.0,
    };
    let assigned = connections
        .assign_connection_org(&id, &app.org, change, &|view| {
            let refusal = app_installation_refusal(view, app, inst, by)?;
            needs_confirmation.store(
                matches!(refusal, Refusal::NeedsConfirmation),
                std::sync::atomic::Ordering::Relaxed,
            );
            Some(refusal.reason(inst))
        })
        .await
        .map_err(registry)?;
    match assigned {
        Ok(_) => Ok(InstallationOutcome::Registered(id)),
        Err(reason) => {
            apps.delete_unassigned_app_connection(&id, app.app_id)
                .await
                .map_err(registry)?;
            if needs_confirmation.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(InstallationOutcome::NeedsConfirmation(id, reason));
            }
            tracing::warn!(
                app = app.app_id,
                installation = inst.id,
                account = %inst.account_login,
                org = %app.org,
                reason = %reason,
                "an installation of a registered GitHub App was not registered"
            );
            Ok(InstallationOutcome::Refused(id, reason))
        }
    }
}

/// Register every installation of `app` GitHub lists; each is decided as
/// [`register_installation_connection`] decides, for an admin who
/// confirmed installation `confirmed`, when one.
async fn register_installations(
    st: &AppState,
    s: &Stores<'_>,
    app: &RegisteredGithubApp,
    client: &GithubAppClient,
    confirmed: Option<u64>,
) -> (Vec<AppInstallationResultDto>, Option<String>) {
    let listed = match client.installations().await {
        Ok(listed) => listed,
        Err(e) => return (Vec::new(), Some(call_words(e))),
    };
    let mut out = Vec::new();
    for inst in &listed {
        match register_installation_connection(
            st,
            s.connections,
            s.apps,
            app,
            inst,
            InstallationBy::Admin { confirmed },
        )
        .await
        {
            Ok(outcome) => out.push(outcome.dto(inst)),
            Err(_) => {
                tracing::warn!(
                    app = app.app_id,
                    installation = inst.id,
                    "registering an installation of a registered GitHub App failed"
                );
                out.push(
                    InstallationOutcome::Refused(
                        format!("github-install-{}", inst.id),
                        "the registry could not be written; see the server log".into(),
                    )
                    .dto(inst),
                )
            }
        }
    }
    (out, None)
}

/// An installation delivery of registered App `app_id`, verified with its
/// secret. Of a connection that exists, only one that mints with this App
/// is changed: its repositories' reach. A new installation is registered
/// only after GitHub confirms, to the App's own key, that it is the App's;
/// the account is GitHub's answer, not the delivery's. An uninstall or a
/// suspension of an installation with no connection changes nothing.
pub(crate) async fn app_installation_delivery(
    st: &AppState,
    app_id: u64,
    sync: &scarab_forge_github::InstallationSync,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let ignored = |why: &str| Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": why }))));
    let Ok(s) = stores(st) else {
        return ignored("no registry configured");
    };
    let Some(app) = s.apps.github_app(app_id).await.map_err(registry)? else {
        return ignored("the GitHub App is not registered");
    };
    let id = format!("github-install-{}", sync.installation_id);
    let existing = s.connections.get_connection(&id).await.map_err(registry)?;
    let registered = match existing {
        Some(conn) if github_app_of(&conn) != Some(app_id) => {
            tracing::warn!(
                app = app_id,
                connection = %id,
                "an installation delivery of a registered GitHub App named an installation \
                 whose connection mints with another App; ignored"
            );
            return ignored("the installation's connection mints with another App");
        }
        Some(_) => false,
        None if sync.covers_nothing => return ignored("no connection of this installation"),
        None => {
            let client = AppSecrets::of(s.secrets, app_id)
                .client(&st.github_api_base)
                .await
                .map_err(secret_err)?;
            let Some(inst) = client
                .installation(sync.installation_id)
                .await
                .map_err(|e| github_err("reading the installation", e))?
            else {
                tracing::warn!(
                    app = app_id,
                    installation = sync.installation_id,
                    "an installation delivery of a registered GitHub App named an installation \
                     GitHub does not list for the App; ignored"
                );
                return ignored("the installation is not this App's");
            };
            match register_installation_connection(
                st,
                s.connections,
                s.apps,
                &app,
                &inst,
                InstallationBy::Delivery,
            )
            .await?
            {
                InstallationOutcome::Registered(_) | InstallationOutcome::Exists(_) => true,
                InstallationOutcome::OtherApp(_) => {
                    return ignored("the installation's connection mints with another App")
                }
                InstallationOutcome::NeedsConfirmation(_, reason)
                | InstallationOutcome::Refused(_, reason) => return ignored(&reason),
            }
        }
    };
    let now = st.clock.now().await.0;
    let reach = scarab_forge_github::apply_installation_reach(s.connections, &id, sync, now)
        .await
        .map_err(registry)?;
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "registered": {
                "connection": id,
                "new": registered,
                "available": sync.added.len(),
                "unreachable": reach.marked,
                "reachable_again": reach.cleared,
                "org": app.org,
            },
        })),
    ))
}

/// **The org's GitHub Apps**: what each is, where it is installed from, and
/// which connections mint with it. Never a key or a secret.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/github-apps",
    params(("org" = String, Path, description = "org")),
    summary = "The GitHub Apps an org registered",
    responses(
        (status = 200, body = OrgGithubAppsDto),
        (status = 403, description = "not a member of the org"),
        (status = 404, description = "this server keeps no registered Apps")
    )
)]
pub(crate) async fn list_github_apps(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<OrgGithubAppsDto>, ApiError> {
    let scope = scarab_identity::Scope::Org(org.clone());
    crate::auth::authorize_scoped_caller(&st, &headers, Action::Read, Some(&scope)).await?;
    let apps = st.github_apps.as_deref().ok_or(ApiError::NotFound)?;
    let mut out = Vec::new();
    for app in apps.github_apps_of(&org).await.map_err(registry)? {
        out.push(app_dto(&st, apps, app).await?);
    }
    Ok(Json(OrgGithubAppsDto {
        apps: out,
        webhook_url: webhook_url(&st),
        server_app: st.server_github_app_id.is_some(),
    }))
}

/// **Register a GitHub App for the org** (org admin, passkey). GitHub must
/// take the key as the App's (`GET /app`). The App's webhook is pointed at
/// this server with a secret Scarab makes; when it posts somewhere else now
/// the request is refused (409, with the URL) unless `replace_webhook_url`
/// says to change it. The App's installations GitHub lists are registered
/// as the org's connections when they are on the org's account.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/github-apps",
    params(("org" = String, Path, description = "org")),
    request_body = RegisterGithubAppRequest,
    summary = "Register a GitHub App for an org (admin; step-up)",
    responses(
        (status = 201, body = GithubAppInstallationsDto),
        (status = 400, description = "the key is not the App's, or the body is malformed"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "this server keeps no registered Apps"),
        (status = 409, description = "the App is the server's own or is registered already; the server's public URL is a loopback address; or the App's webhook posts to another URL (JSON `{code: \"webhook_url_differs\", current_url, message}`)"),
        (status = 502, description = "GitHub could not be asked")
    )
)]
pub(crate) async fn register_github_app(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<RegisterGithubAppRequest>,
) -> Result<Response, ApiError> {
    let caller = org_admin_writing(&st, &headers, &org, "register a GitHub App").await?;
    validate_org_name(&org)?;
    let s = stores(&st)?;
    let exists = s
        .connections
        .list_orgs()
        .await
        .map_err(registry)?
        .contains(&org);
    if !exists && !caller.may_globally(Action::Administer) {
        return Err(ApiError::Forbidden);
    }
    if let Some(why) = unreachable_public_url(&st) {
        return Err(ApiError::Conflict(why));
    }
    let app_id = req.app_id;
    let pem = req.private_key.trim().to_string();
    if pem.is_empty() {
        return Err(ApiError::BadRequest("private_key is required".into()));
    }
    let client = app_client(&st.github_api_base, app_id, pem.clone());
    let record = client
        .app()
        .await
        .map_err(|e| github_err(&format!("this key is not GitHub App {app_id}'s"), e))?;
    if record.id != app_id {
        return Err(ApiError::BadRequest(format!(
            "this key belongs to GitHub App {}, not {app_id}",
            record.id
        )));
    }
    // Only a caller who holds the App's key learns whether it is the
    // server's own or registered here already.
    if st.server_github_app_id == Some(app_id) {
        return Err(ApiError::Conflict(format!(
            "GitHub App {app_id} is this server's own App"
        )));
    }
    if s.apps.github_app(app_id).await.map_err(registry)?.is_some() {
        return Err(ApiError::Conflict(format!(
            "GitHub App {app_id} is registered on this server already"
        )));
    }
    // The owner's pick: an App whose webhook posts somewhere else keeps it
    // unless the admin says to change it.
    let url = webhook_url(&st);
    let current = match client.hook_url().await {
        Ok(current) => current,
        Err(AppCallError::Refused { status: 404, .. }) => String::new(),
        Err(e) => return Err(github_err("reading the App's webhook", e)),
    };
    let current = current.trim().trim_end_matches('/');
    if !current.is_empty() && current != url && !req.replace_webhook_url {
        return Ok((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "code": "webhook_url_differs",
                "current_url": current,
                "message": format!(
                    "GitHub App {app_id}'s webhook posts to {current}. Registering it here \
                     points it at {url}, and that URL stops getting its events. Confirm to \
                     replace it."
                ),
            })),
        )
            .into_response());
    }
    note_org(Some(s.connections), &org).await?;
    let now = st.clock.now().await.0;
    let app = RegisteredGithubApp {
        app_id,
        org: org.clone(),
        slug: record.slug,
        name: record.name,
        owner_login: record.owner_login,
        owner_id: record.owner_id,
        html_url: record.html_url,
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: false,
        registered_by: caller.principal.subject.clone(),
        registered_at: now,
        key_replaced_at: None,
    };
    // The row first: a second registration of the App is refused here,
    // before it could write over this one's secrets.
    if !s.apps.insert_github_app(&app).await.map_err(registry)? {
        return Err(ApiError::Conflict(format!(
            "GitHub App {app_id} is registered on this server already"
        )));
    }
    let app_secrets = AppSecrets::of(s.secrets, app_id);
    // A failed registration removes the secrets while it still holds the
    // row, so it cannot remove a later registration's.
    let secret = match app_secrets.store(&pem).await {
        Ok(secret) => secret,
        Err(e) => {
            let _ = app_secrets.delete().await;
            let _ = s.apps.delete_github_app(app_id).await;
            return Err(secret_err(e));
        }
    };
    st.app_hook_secrets.registered_here(app_id).await;
    // Then GitHub. A refusal leaves GitHub as it was: nothing is kept. No
    // answer may mean GitHub took the secret: the registration is kept, and
    // the admin rotates the secret.
    match client.set_hook(Some(&url), &secret).await {
        Ok(()) => s
            .apps
            .set_github_app_hook(app_id, None, true)
            .await
            .map_err(registry)?,
        Err(e @ (AppCallError::Refused { .. } | AppCallError::Key(_))) => {
            let _ = app_secrets.delete().await;
            let _ = s.apps.delete_github_app(app_id).await;
            st.app_hook_secrets.forget(app_id);
            return Err(github_err("GitHub refused the App's webhook settings", e));
        }
        Err(AppCallError::Unknown(why)) => tracing::warn!(
            app = app_id,
            error = %why,
            "registering a GitHub App: GitHub did not confirm its webhook settings; rotate the \
             webhook secret"
        ),
    }
    let app = s
        .apps
        .github_app(app_id)
        .await
        .map_err(registry)?
        .ok_or(ApiError::NotFound)?;
    let (installations, unavailable) = register_installations(&st, &s, &app, &client, None).await;
    Ok((
        StatusCode::CREATED,
        Json(GithubAppInstallationsDto {
            app: app_dto(&st, s.apps, app).await?,
            installations,
            installations_unavailable: unavailable,
        }),
    )
        .into_response())
}

/// **Replace a registered App's private key** (org admin, passkey). GitHub
/// must take the new key as the App's. Every replica builds its adapters
/// with it on their next call; delete the old key on GitHub afterwards.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/github-apps/{app_id}/key",
    params(("org" = String, Path, description = "org"), ("app_id" = u64, Path, description = "GitHub App id")),
    request_body = ReplaceGithubAppKeyRequest,
    summary = "Replace a registered GitHub App's private key (admin; step-up)",
    responses(
        (status = 204, description = "replaced"),
        (status = 400, description = "the key is not the App's"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "the org registered no such App"),
        (status = 502, description = "GitHub could not be asked")
    )
)]
pub(crate) async fn replace_github_app_key(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, app_id)): Path<(String, u64)>,
    StrictJson(req): StrictJson<ReplaceGithubAppKeyRequest>,
) -> Result<StatusCode, ApiError> {
    org_admin_writing(&st, &headers, &org, "replace a GitHub App's key").await?;
    let s = stores(&st)?;
    app_of_org(s.apps, &org, app_id).await?;
    let pem = req.private_key.trim().to_string();
    if pem.is_empty() {
        return Err(ApiError::BadRequest("private_key is required".into()));
    }
    let record = app_client(&st.github_api_base, app_id, pem.clone())
        .app()
        .await
        .map_err(|e| github_err(&format!("this key is not GitHub App {app_id}'s"), e))?;
    if record.id != app_id {
        return Err(ApiError::BadRequest(format!(
            "this key belongs to GitHub App {}, not {app_id}",
            record.id
        )));
    }
    // The key, then its version; the old key goes back when the version
    // cannot be raised, and the admin, told it failed, keeps the old key on
    // GitHub.
    let now = st.clock.now().await.0;
    let raised = AppSecrets::of(s.secrets, app_id)
        .replace_key(&pem, || s.apps.github_app_key_replaced(app_id, now))
        .await
        .map_err(secret_err)?;
    match raised.map_err(registry)? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::NotFound),
    }
}

/// **Rotate a registered App's webhook secret** (org admin, passkey).
/// Rotations of one App run one at a time on every replica (409 while one
/// runs). After a rotation whose outcome is not known, GitHub is first sent
/// the stored secret again; nothing changes until it confirms. Then the new
/// secret is stored, the old one kept as the previous one, and GitHub told.
/// Confirmed: the previous one verifies ten minutes more. Refused: the old
/// secret is put back. No answer: both verify for a day, or until a rotation
/// GitHub confirms.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/github-apps/{app_id}/webhook-secret",
    params(("org" = String, Path, description = "org"), ("app_id" = u64, Path, description = "GitHub App id")),
    summary = "Rotate a registered GitHub App's webhook secret (admin; step-up)",
    responses(
        (status = 204, description = "rotated and confirmed by GitHub"),
        (status = 400, description = "GitHub refused the new secret; the old one is kept"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "the org registered no such App"),
        (status = 409, description = "another rotation of this App is running"),
        (status = 502, description = "GitHub did not confirm; both secrets verify for a day or until a rotation it confirms")
    )
)]
pub(crate) async fn rotate_github_app_webhook_secret(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, app_id)): Path<(String, u64)>,
) -> Result<StatusCode, ApiError> {
    org_admin_writing(&st, &headers, &org, "rotate a GitHub App's webhook secret").await?;
    let s = stores(&st)?;
    app_of_org(s.apps, &org, app_id).await?;
    let client = AppSecrets::of(s.secrets, app_id)
        .client(&st.github_api_base)
        .await
        .map_err(secret_err)?;
    let now = st.clock.now().await.0;
    let until = now + ROTATION_CLAIM_MS;
    if !s
        .apps
        .claim_github_app_hook(app_id, now, until)
        .await
        .map_err(registry)?
    {
        return Err(ApiError::Conflict(format!(
            "another rotation of GitHub App {app_id}'s webhook secret is running; try again in \
             a minute"
        )));
    }
    // The work stops before the claim lapses: the App client backs off on
    // a rate limit for up to two minutes a call, and a PATCH of this
    // rotation that landed after the next one's would leave GitHub signing
    // with a secret the store no longer holds (round-2 N3).
    let rotated =
        match tokio::time::timeout(ROTATION_WORK, rotate_claimed(&st, &s, app_id, &client)).await {
            Ok(rotated) => rotated,
            Err(_) => Err(ApiError::BadGateway(format!(
                "GitHub did not answer within {} seconds. If a new webhook secret was stored, the \
             old and the new secret both verify deliveries for a day, or until a rotation \
             GitHub confirms",
                ROTATION_WORK.as_secs()
            ))),
        };
    // Only this rotation's claim: one that outlived it may have been taken
    // by the next rotation since (red team B9).
    if let Err(e) = s.apps.release_github_app_hook(app_id, until).await {
        tracing::warn!(app = app_id, error = %e, "a rotation's claim was not released; it lapses");
    }
    st.app_hook_secrets.forget(app_id);
    rotated
}

/// How long a rotation holds its claim at most: two calls to GitHub and a
/// few store writes.
const ROTATION_CLAIM_MS: i64 = 2 * 60 * 1000;

/// How long a rotation's work runs at most, inside its claim: the claim
/// less a margin for a request GitHub got just before the work stopped.
const ROTATION_WORK: std::time::Duration = std::time::Duration::from_secs(90);

/// A rotation, under the claim [`rotate_github_app_webhook_secret`] took.
async fn rotate_claimed(
    st: &AppState,
    s: &Stores<'_>,
    app_id: u64,
    client: &GithubAppClient,
) -> Result<StatusCode, ApiError> {
    let mut app = s
        .apps
        .github_app(app_id)
        .await
        .map_err(registry)?
        .ok_or(ApiError::NotFound)?;
    let app_secrets = AppSecrets::of(s.secrets, app_id);
    let (current, previous) = app_secrets.hooks().await.map_err(secret_err)?;
    let current = current.ok_or_else(|| {
        ApiError::Internal(format!("GitHub App {app_id} has no webhook secret stored"))
    })?;
    if !app.hook_confirmed {
        // GitHub may sign with the stored secret or the one before it. Send
        // the stored one again first: only on GitHub's answer is it the one.
        let stored = String::from_utf8_lossy(&current).into_owned();
        client
            .set_hook(Some(&webhook_url(st)), &stored)
            .await
            .map_err(|e| {
                ApiError::BadGateway(format!(
                    "GitHub did not confirm the stored webhook secret ({}); nothing changed, \
                     try again",
                    call_words(e)
                ))
            })?;
        let now = st.clock.now().await.0;
        app.previous_hook_secret_until = app
            .previous_hook_secret_until
            .map(|until| until.min(now + PREVIOUS_HOOK_SECRET_MS));
        app.hook_confirmed = true;
        s.apps
            .set_github_app_hook(app_id, app.previous_hook_secret_until, true)
            .await
            .map_err(registry)?;
    }
    // The row first, so a replica that reads the new secrets finds the old
    // one still verifying; then the secrets, then GitHub.
    let now = st.clock.now().await.0;
    s.apps
        .set_github_app_hook(app_id, Some(now + UNCONFIRMED_HOOK_SECRET_MS), false)
        .await
        .map_err(registry)?;
    let secret = app_secrets
        .put_new_hook(Some(&current))
        .await
        .map_err(secret_err)?;
    st.app_hook_secrets.forget(app_id);
    match client.set_hook(None, &secret).await {
        Ok(()) => {
            let now = st.clock.now().await.0;
            s.apps
                .set_github_app_hook(app_id, Some(now + PREVIOUS_HOOK_SECRET_MS), true)
                .await
                .map_err(registry)?;
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e @ (AppCallError::Refused { .. } | AppCallError::Key(_))) => {
            // GitHub applied nothing: the old secrets go back.
            app_secrets
                .put_hooks(&current, previous.as_deref())
                .await
                .map_err(secret_err)?;
            s.apps
                .set_github_app_hook(app_id, app.previous_hook_secret_until, true)
                .await
                .map_err(registry)?;
            Err(github_err("GitHub refused the new webhook secret", e))
        }
        Err(e @ AppCallError::Unknown(_)) => Err(ApiError::BadGateway(format!(
            "GitHub did not confirm the new webhook secret ({}); the old and the new secret \
             both verify deliveries for a day, or until a rotation GitHub confirms",
            call_words(e)
        ))),
    }
}

/// `POST /v1/orgs/{org}/github-apps/{app_id}/sync` query.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct SyncGithubAppQuery {
    /// An installation the answer listed as `needs_confirmation`: register
    /// it. The passkey confirmation names it.
    pub confirm: Option<u64>,
}

/// **Register the App's installations GitHub lists** (org admin, passkey):
/// for an installation whose delivery never arrived. Each is decided from
/// GitHub's answer to the App's own key. One on an account known to be the
/// org's only by its login is answered `needs_confirmation` and registered
/// only by a call that names it in `confirm`.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/github-apps/{app_id}/sync",
    params(("org" = String, Path, description = "org"), ("app_id" = u64, Path, description = "GitHub App id"), SyncGithubAppQuery),
    summary = "Register a GitHub App's installations on the org's account (admin; step-up)",
    responses(
        (status = 200, body = GithubAppInstallationsDto),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "the org registered no such App")
    )
)]
pub(crate) async fn sync_github_app(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, app_id)): Path<(String, u64)>,
    Query(query): Query<SyncGithubAppQuery>,
) -> Result<Json<GithubAppInstallationsDto>, ApiError> {
    org_admin_writing(&st, &headers, &org, "register a GitHub App's installations").await?;
    let s = stores(&st)?;
    let app = app_of_org(s.apps, &org, app_id).await?;
    let client = AppSecrets::of(s.secrets, app_id)
        .client(&st.github_api_base)
        .await
        .map_err(secret_err)?;
    let (installations, unavailable) =
        register_installations(&st, &s, &app, &client, query.confirm).await;
    Ok(Json(GithubAppInstallationsDto {
        app: app_dto(&st, s.apps, app).await?,
        installations,
        installations_unavailable: unavailable,
    }))
}

/// **Remove a registered App** (org admin, passkey), with its key and
/// webhook secret. Refused while a connection mints with it. The App stays
/// installed on GitHub. Secrets an earlier remove left behind are the
/// retention sweep's to remove, not this call's: any org's admin may name
/// any id here (red team B6).
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/github-apps/{app_id}",
    params(("org" = String, Path, description = "org"), ("app_id" = u64, Path, description = "GitHub App id")),
    summary = "Remove a registered GitHub App (admin; step-up)",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "the org registered no such App"),
        (status = 409, description = "connections mint with it (named)")
    )
)]
pub(crate) async fn delete_github_app(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, app_id)): Path<(String, u64)>,
) -> Result<StatusCode, ApiError> {
    org_admin_writing(&st, &headers, &org, "remove a GitHub App").await?;
    let s = stores(&st)?;
    app_of_org(s.apps, &org, app_id).await?;
    match s.apps.delete_github_app(app_id).await.map_err(registry)? {
        GithubAppDelete::Missing => Err(ApiError::NotFound),
        GithubAppDelete::InUse(ids) => Err(ApiError::Conflict(format!(
            "connections mint with GitHub App {app_id}: {}. Move them to another App or delete \
             them first",
            ids.join(", ")
        ))),
        GithubAppDelete::Deleted => {
            AppSecrets::of(s.secrets, app_id)
                .delete()
                .await
                .map_err(secret_err)?;
            st.app_hook_secrets.forget(app_id);
            Ok(StatusCode::NO_CONTENT)
        }
    }
}

/// **Move a GitHub connection to another App** of its org, or to the
/// server's own App (org admin, passkey). GitHub, asked with the target
/// App's key, must list the connection's installation as that App's, on
/// the connection's account. The connection keeps its id and its Projects.
#[utoipa::path(
    put,
    path = "/v1/connections/{id}/github-app",
    params(("id" = String, Path, description = "connection id")),
    request_body = SetConnectionGithubAppRequest,
    summary = "Move a GitHub connection to another App of its org (admin; step-up)",
    responses(
        (status = 204, description = "moved"),
        (status = 400, description = "not a GitHub installation connection"),
        (status = 403, description = "not an admin of the connection's org"),
        (status = 404, description = "no such connection, or the org registered no such App"),
        (status = 409, description = "the connection is managed by configuration, serves no org, or its installation is not the App's"),
        (status = 502, description = "GitHub could not be asked")
    )
)]
pub(crate) async fn set_connection_github_app(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    StrictJson(req): StrictJson<SetConnectionGithubAppRequest>,
) -> Result<StatusCode, ApiError> {
    let conn = crate::api::forge::connections::authorize_connection(&st, &headers, &id).await?;
    let s = stores(&st)?;
    let installation = conn
        .installation_id
        .or_else(|| scarab_forge::installation_id_of(&conn.id))
        .filter(|_| conn.kind == ForgeKind::GitHub)
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "connection `{id}` is not a GitHub App installation"
            ))
        })?;
    let Some(org) = conn.org.clone() else {
        return Err(ApiError::Conflict(format!(
            "connection `{id}` serves no org yet"
        )));
    };
    if connections_config::is_config_owned(s.connections, &id)
        .await
        .map_err(registry)?
    {
        return Err(ApiError::Conflict(format!(
            "connection `{id}` is managed by configuration; it uses the server's App"
        )));
    }
    if github_app_of(&conn) == req.app_id {
        return Ok(StatusCode::NO_CONTENT);
    }
    let client = match req.app_id {
        Some(app_id) => {
            app_of_org(s.apps, &org, app_id).await?;
            AppSecrets::of(s.secrets, app_id)
                .client(&st.github_api_base)
                .await
                .map_err(secret_err)?
        }
        None => {
            let server = st.server_github_app_id.ok_or_else(|| {
                ApiError::Conflict("this server runs no GitHub App of its own".into())
            })?;
            server_app_client(
                &st.credential_overrides,
                Some(s.secrets),
                &conn,
                &st.github_api_base,
                server,
            )
            .await
            .map_err(|e| match e {
                // A stored key that is not text is the admin's to replace (400).
                ServerKeyError::NotUtf8 => ApiError::BadRequest(e.to_string()),
                ServerKeyError::Secret(e) => secret_err(e),
            })?
        }
    };
    let target = req.app_id.map_or_else(
        || "the server's App".to_string(),
        |a| format!("GitHub App {a}"),
    );
    let inst = client
        .installation(installation)
        .await
        .map_err(|e| github_err("reading the installation", e))?
        .ok_or_else(|| {
            ApiError::Conflict(format!(
                "GitHub does not list installation {installation} for {target}"
            ))
        })?;
    let same_account = match conn.account_id {
        Some(known) => known == inst.account_id,
        None => inst.account_login.eq_ignore_ascii_case(&org),
    };
    if !same_account {
        return Err(ApiError::Conflict(format!(
            "installation {installation} of {target} is on account `{}`, not the connection's",
            inst.account_login
        )));
    }
    s.apps
        .set_connection_github_app(&id, req.app_id, GITHUB_APP_CREDENTIAL_REF)
        .await
        .map_err(registry)?;
    Ok(StatusCode::NO_CONTENT)
}
