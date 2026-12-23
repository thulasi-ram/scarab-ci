//! The org-admin API of PluginEndpointAddresses (ADR-0102): the addresses an
//! org has, pointing one at a Plugin's endpoint, and no longer using one.
//! Each change asks for a passkey of its own and writes its security event
//! with the change. What answers at an address is [`super::endpoint`].

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_engine::DbError;
use scarab_identity::security_event_kind as kind;
use scarab_identity::{
    Action, PluginEndpointAddress, PluginEndpointAddressChange, PluginEndpointAddressError,
    PluginEndpointAddressStore, PluginEndpointTarget, SecurityEvent,
};
use scarab_plugin::{PluginInstallation, PluginManifest};

use crate::auth::{authorize_scoped_caller, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::People;
use crate::plugin::endpoint_address::{
    address_path, address_url_prefix, endpoint_registration, is_address_label, is_address_org,
};
use crate::plugin::state::PluginState;
use crate::plugin::store::installation_of_org;
use crate::step_up::ops::{self, Op};
use crate::step_up::GuardCtx;

/// The addresses of an org.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginEndpointAddressesDto {
    /// What each address starts with; its label follows.
    pub url_prefix: String,
    /// Why the org cannot have another address. Absent when it can.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_new_address: Option<String>,
    /// By label.
    pub addresses: Vec<PluginEndpointAddressDto>,
}

/// A readable address of a plugin endpoint.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginEndpointAddressDto {
    pub label: String,
    pub url: String,
    /// The installation it points at, or last pointed at once `ended_at` is
    /// set, by id and by name.
    pub installation_id: String,
    pub installation_name: String,
    pub endpoint_path: String,
    /// Counts its changes: a change names the version it was judged against.
    pub version: i64,
    /// The handle of the admin who pointed it there.
    pub set_by: String,
    /// Unix-ms.
    pub set_at: i64,
    /// Since when it answers nothing (Unix-ms): an admin stopped using it, or
    /// its plugin was uninstalled. Absent while it is in use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    /// How many different people are connected through it; once it ended, how
    /// many were.
    pub people: i64,
}

/// `PUT /v1/orgs/{org}/plugin-addresses/{label}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetPluginEndpointAddressRequest {
    pub installation_id: String,
    /// The endpoint's path, as the plugin's manifest registers it.
    pub endpoint_path: String,
    /// The address's `version` as listed; 0 for an address the org does not
    /// have yet.
    pub version: i64,
}

/// `POST /v1/orgs/{org}/plugin-addresses/{label}/stop`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StopPluginEndpointAddressRequest {
    /// The address's `version` as listed.
    pub version: i64,
}

impl From<PluginEndpointAddressError> for ApiError {
    fn from(e: PluginEndpointAddressError) -> Self {
        match e {
            PluginEndpointAddressError::NoSuchEndpoint => ApiError::NotFound,
            e @ (PluginEndpointAddressError::Changed
            | PluginEndpointAddressError::EndpointHasOne(_)
            | PluginEndpointAddressError::NotInUse) => ApiError::Conflict(e.to_string()),
            PluginEndpointAddressError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
    }
}

/// The store, or 404: no endpoint is served without the OAuth server.
fn store(st: &PluginState) -> Result<&dyn PluginEndpointAddressStore, ApiError> {
    st.plugin_endpoint_addresses
        .as_deref()
        .filter(|_| super::oauth_server::server_on(st))
        .ok_or(ApiError::NotFound)
}

/// The caller, who administers `org`.
async fn org_admin(st: &PluginState, headers: &HeaderMap, org: &str) -> Result<Caller, ApiError> {
    let scope = rbac_scope(org, None);
    authorize_scoped_caller(st, headers, Action::Administer, Some(&scope)).await
}

/// `org`'s addresses as they are now.
async fn listed(st: &PluginState, org: &str) -> Result<Vec<PluginEndpointAddress>, ApiError> {
    let now = st.clock.now().await.0;
    let prefix = address_url_prefix(&st.public_url, org);
    Ok(store(st)?.addresses(org, &prefix, now).await?)
}

/// The URLs in use that point at an endpoint of `current` which `new` does
/// not register. None while the OAuth server is off.
pub(super) async fn left_without_endpoint(
    st: &PluginState,
    current: &PluginInstallation,
    new: &PluginManifest,
) -> Result<Vec<String>, ApiError> {
    if store(st).is_err() {
        return Ok(Vec::new());
    }
    let prefix = address_url_prefix(&st.public_url, &current.org);
    let of_current =
        |a: &PluginEndpointAddress| a.ended_at.is_none() && a.target.installation_id == current.id;
    let gone =
        |a: &PluginEndpointAddress| !new.endpoints().any(|e| e.path == a.target.endpoint_path);
    Ok(listed(st, &current.org)
        .await?
        .into_iter()
        .filter(|a| of_current(a) && gone(a))
        .map(|a| format!("{prefix}{}", a.label))
        .collect())
}

/// Why `org` cannot have a new address: its name would need escaping in a
/// URL, or another org's name differs from it only in case, so two addresses
/// would look the same to a person. Addresses it has are not affected.
async fn no_new_address(st: &PluginState, org: &str) -> Result<Option<String>, ApiError> {
    if !is_address_org(org) {
        return Ok(Some(format!(
            "`{org}` has a character that a readable address cannot have: only letters, digits, \
             `.`, `_` and `-` can be in it"
        )));
    }
    let Some(connections) = st.connections.as_deref() else {
        return Ok(None);
    };
    let known = connections
        .list_orgs()
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    let twin = known
        .iter()
        .any(|o| o != org && o.eq_ignore_ascii_case(org));
    Ok(twin.then(|| {
        format!(
            "another org on this server has the name `{org}` in other upper or lower case, so \
             their addresses could be confused"
        )
    }))
}

async fn shown(
    st: &PluginState,
    org: &str,
    addresses: Vec<PluginEndpointAddress>,
) -> Vec<PluginEndpointAddressDto> {
    let by = addresses.iter().map(|a| a.set_by.as_str());
    let people = People::lookup(st.identities.as_deref(), by).await;
    let prefix = address_url_prefix(&st.public_url, org);
    addresses
        .into_iter()
        .map(|a| PluginEndpointAddressDto {
            url: format!("{prefix}{}", a.label),
            label: a.label,
            installation_id: a.target.installation_id,
            installation_name: a.installation_name,
            endpoint_path: a.target.endpoint_path,
            version: a.version,
            set_by: people.handle(&a.set_by),
            set_at: a.set_at,
            ended_at: a.ended_at,
            people: a.people,
        })
        .collect()
}

/// `org`'s address `label` as the API shows it now.
async fn answer(
    st: &PluginState,
    org: &str,
    label: &str,
) -> Result<Json<PluginEndpointAddressDto>, ApiError> {
    let mut found = listed(st, org).await?;
    found.retain(|a| a.label == label);
    let shown = shown(st, org, found).await.pop();
    shown.map(Json).ok_or(ApiError::NotFound)
}

/// The security event of `caller`'s change to the address `url`.
fn change_event(
    guard: &GuardCtx,
    caller: &Caller,
    (kind, op): (&str, &Op),
    (org, url): (&str, &str),
    now: i64,
    detail: serde_json::Value,
) -> SecurityEvent {
    let who = &caller.principal.subject;
    let label = caller.event_label();
    let mut event = crate::step_up::event(kind, who, label, Some(org.to_string()), now);
    event.op = Some(op.id.to_string());
    event.target = Some(url.to_string());
    event.confirmation_id = guard.confirmation_id();
    event.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    event.detail = detail;
    event
}

/// How an event names what an address points at.
fn target_detail(installation: &str, target: &PluginEndpointTarget) -> serde_json::Value {
    serde_json::json!({
        "installation": installation,
        "installation_id": target.installation_id,
        "endpoint_path": target.endpoint_path,
    })
}

/// The readable addresses of an org's plugin endpoints, those that answer
/// nothing now included, each with how many people are connected through it.
/// Administer on the org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugin-addresses",
    params(("org" = String, Path, description = "org")),
    summary = "Readable addresses of an org's plugin endpoints",
    responses(
        (status = 200, body = PluginEndpointAddressesDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "plugins not configured, or the OAuth authorization server is off")
    )
)]
pub(crate) async fn list_plugin_addresses(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<PluginEndpointAddressesDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let addresses = listed(&st, &org).await?;
    Ok(Json(PluginEndpointAddressesDto {
        url_prefix: address_url_prefix(&st.public_url, &org),
        no_new_address: no_new_address(&st, &org).await?,
        addresses: shown(&st, &org, addresses).await,
    }))
}

/// Give a plugin's endpoint a readable address, or point an address the org
/// has at another endpoint. Org admin, with a passkey each time. Everything
/// granted at the address is revoked in the same transaction, so everybody
/// connected through it authorizes again. Recorded in the org's security
/// events (`plugin_address.set`).
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/plugin-addresses/{label}",
    params(
        ("org" = String, Path, description = "org"),
        ("label" = String, Path, description = "the address's last part: 1 to 63 lowercase letters, digits or `-`, starting and ending with a letter or digit")
    ),
    request_body = SetPluginEndpointAddressRequest,
    summary = "Point a readable address at a plugin's endpoint",
    responses(
        (status = 200, body = PluginEndpointAddressDto),
        (status = 400, description = "a label that is not one"),
        (status = 403, description = "not an org admin, or `step_up_required`"),
        (status = 404, description = "no such installation or endpoint in this org, or the OAuth authorization server is off"),
        (status = 409, description = "the address changed since it was listed, the endpoint has one already, or the org can have no new address")
    )
)]
pub(crate) async fn set_plugin_address(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, label)): Path<(String, String)>,
    StrictJson(body): StrictJson<SetPluginEndpointAddressRequest>,
) -> Result<Json<PluginEndpointAddressDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    if !is_address_label(&label) {
        return Err(ApiError::BadRequest(format!(
            "`{label}` cannot end an address: use 1 to 63 lowercase letters, digits or `-`, \
             starting and ending with a letter or digit"
        )));
    }
    let plugins = st.plugins.as_deref().ok_or(ApiError::NotFound)?;
    let installation = installation_of_org(plugins, &org, &body.installation_id).await?;
    if endpoint_registration(&installation, &body.endpoint_path).is_none() {
        return Err(ApiError::NotFound);
    }
    let target = PluginEndpointTarget {
        installation_id: body.installation_id,
        endpoint_path: body.endpoint_path,
    };
    // The store checks these again under its locks; here a request that
    // cannot be done costs no passkey.
    let addresses = listed(&st, &org).await?;
    let now_at = addresses.iter().find(|a| a.label == label);
    if now_at.map_or(0, |a| a.version) != body.version {
        return Err(PluginEndpointAddressError::Changed.into());
    }
    let in_use = |a: &&PluginEndpointAddress| a.ended_at.is_none() && a.target == target;
    if let Some(a) = addresses.iter().find(in_use) {
        return Err(PluginEndpointAddressError::EndpointHasOne(a.label.clone()).into());
    }
    if now_at.is_none() {
        if let Some(why) = no_new_address(&st, &org).await? {
            return Err(ApiError::Conflict(why));
        }
    }
    let url = format!("{}{label}", address_url_prefix(&st.public_url, &org));
    let points_at = |name: &str, t: &PluginEndpointTarget| {
        format!(
            "{name} ({}), endpoint {}",
            t.installation_id, t.endpoint_path
        )
    };
    let mut notes = vec![
        format!("address = {url}"),
        format!("plugin = {}", points_at(&installation.name, &target)),
    ];
    let mut detail = target_detail(&installation.name, &target);
    if let Some(a) = now_at {
        let was = points_at(&a.installation_name, &a.target);
        notes.push(format!("was plugin = {was}"));
        detail["was"] = target_detail(&a.installation_name, &a.target);
    }
    guard.require_noting(notes).await?;
    let now = st.clock.now().await.0;
    let what = (kind::PLUGIN_ADDRESS_SET, &ops::PLUGIN_ADDRESS_SET);
    let event = change_event(&guard, &caller, what, (&org, &url), now, detail);
    let change = PluginEndpointAddressChange {
        org: &org,
        label: &label,
        expected_version: body.version,
        url_path: &address_path(&org, &label),
    };
    store.set_address(change, &target, &event).await?;
    answer(&st, &org, &label).await
}

/// No longer use a readable address: it answers nothing until an admin points
/// it at a plugin again, and stays the org's. Org admin, with a passkey each
/// time. Everything granted at it is revoked in the same transaction.
/// Recorded in the org's security events (`plugin_address.stopped`).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugin-addresses/{label}/stop",
    params(
        ("org" = String, Path, description = "org"),
        ("label" = String, Path, description = "the address's last part")
    ),
    request_body = StopPluginEndpointAddressRequest,
    summary = "Stop using a readable address of a plugin's endpoint",
    responses(
        (status = 200, body = PluginEndpointAddressDto),
        (status = 403, description = "not an org admin, or `step_up_required`"),
        (status = 404, description = "the org has no such address, or the OAuth authorization server is off"),
        (status = 409, description = "the address changed since it was listed, or answers nothing already")
    )
)]
pub(crate) async fn stop_plugin_address(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, label)): Path<(String, String)>,
    StrictJson(body): StrictJson<StopPluginEndpointAddressRequest>,
) -> Result<Json<PluginEndpointAddressDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    let addresses = listed(&st, &org).await?;
    let address = addresses
        .iter()
        .find(|a| a.label == label)
        .ok_or(ApiError::NotFound)?;
    if address.version != body.version {
        return Err(PluginEndpointAddressError::Changed.into());
    }
    if address.ended_at.is_some() {
        return Err(PluginEndpointAddressError::NotInUse.into());
    }
    let url = format!("{}{label}", address_url_prefix(&st.public_url, &org));
    let notes = vec![
        format!("address = {url}"),
        format!("plugin = {}", address.installation_name),
    ];
    guard.require_noting(notes).await?;
    let now = st.clock.now().await.0;
    let what = (kind::PLUGIN_ADDRESS_STOPPED, &ops::PLUGIN_ADDRESS_STOP);
    let detail = target_detail(&address.installation_name, &address.target);
    let event = change_event(&guard, &caller, what, (&org, &url), now, detail);
    let change = PluginEndpointAddressChange {
        org: &org,
        label: &label,
        expected_version: body.version,
        url_path: &address_path(&org, &label),
    };
    store.stop_address(change, &event).await?;
    answer(&st, &org, &label).await
}
