//! Link bindings: an org admin binds each link slot a plugin's manifest
//! declares (`links`) to a base URL. A plugin's page on the Run page asks
//! the page to open a slot and a path, and the page opens the bound base
//! URL with the path, only for a bound slot. A mint hands the page the
//! bound slots ([`crate::api::plugin::frame`]).
//!
//! Setting a base URL other than the one a slot has, or had last, needs a
//! step-up of its own (action), as a connection's destination does: it
//! sends everyone who clicks the plugin's link somewhere else, and the
//! viewer cannot tell. A clear, and an upgrade that drops the slot, keep its
//! last base URL ([`LinkSlotState::Cleared`]), so clearing and setting again
//! is a change too, and so is the first base URL set on a slot that was
//! never set. Setting a slot to the base URL it has or had last, and
//! clearing it, need none. Administer on the
//! Org, as for the installation's other settings. Every bind and clear is
//! logged at WARN with the base URL, as connection binds are.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_plugin::{
    LinkSlot, LinkSlotState, PluginInstallation, PluginLinkBinding, PluginStoreError,
};

use crate::base::error::{ApiError, StrictJson};
use crate::plugin::state::PluginState;
use crate::plugin::store::plugin_store_api_error;
use crate::step_up::ops::url_lines;
use crate::step_up::GuardCtx;

use super::connections::normalize_connection_base_url;
use super::{org_admin, store};

/// One link slot of an installation and the base URL bound to it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginLinkDto {
    /// The manifest's slot name: what the plugin's page names in
    /// `scarab:open-link`.
    pub slot: String,
    /// What the link opens, as the manifest says.
    pub description: String,
    /// A connection slot whose base URL the bind form offers as the value.
    /// Nothing is bound from it.
    pub prefill_from_connection: Option<String>,
    /// The binding; `null` until an org admin binds the slot, and the
    /// plugin's page shows no link there until then.
    pub binding: Option<PluginLinkBindingDto>,
    /// The base URL the slot had last, when it has none now: it was
    /// cleared, or an upgrade dropped the slot. Setting it to this one again
    /// needs no step-up; any other base URL does. `null` when the slot is
    /// set, or was never set.
    pub last_base_url: Option<String>,
}

/// A link slot's base URL, and who bound it when.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginLinkBindingDto {
    /// `https://host[:port][/prefix]`: the page opens this with the path
    /// the plugin's page sends.
    pub base_url: String,
    pub updated_by: String,
    /// Unix ms.
    pub updated_at: i64,
}

/// `PUT /v1/orgs/{org}/plugins/{name}/links/{slot}`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutPluginLinkRequest {
    /// `https://host[:port][/prefix]` (or `http://`): no user, password,
    /// query or fragment. A trailing `/` is dropped.
    pub base_url: String,
}

fn link_dto(name: &str, slot: &LinkSlot, state: Option<&LinkSlotState>) -> PluginLinkDto {
    let (binding, last_base_url) = match state {
        Some(LinkSlotState::Set(b)) => (Some(b), None),
        Some(LinkSlotState::Cleared { last_base_url }) => (None, Some(last_base_url.clone())),
        Some(LinkSlotState::NeverSet) | None => (None, None),
    };
    PluginLinkDto {
        slot: name.to_string(),
        description: slot.description.clone(),
        prefill_from_connection: slot.prefill_from_connection.clone(),
        binding: binding.map(|b| PluginLinkBindingDto {
            base_url: b.base_url.clone(),
            updated_by: b.updated_by.clone(),
            updated_at: b.updated_at,
        }),
        last_base_url,
    }
}

/// What the human confirms for a change of a slot's base URL: the new one
/// with its host, then the one it replaces with its host (`was`, or `was
/// (cleared)` for a slot that has none now), each rendered the same way.
fn change_lines(base_url: &str, state: &LinkSlotState) -> Vec<String> {
    let mut lines = url_lines("base_url", base_url);
    match state {
        LinkSlotState::Set(b) => lines.extend(url_lines("was", &b.base_url)),
        LinkSlotState::Cleared { last_base_url } => {
            lines.extend(url_lines("was (cleared)", last_base_url))
        }
        LinkSlotState::NeverSet => {}
    }
    lines
}

impl crate::base::people::ShowsPeople for PluginLinkDto {
    fn refs(&self) -> Vec<&str> {
        self.binding
            .as_ref()
            .map(|b| b.updated_by.as_str())
            .into_iter()
            .collect()
    }
    fn show(&mut self, people: &crate::base::people::People) {
        if let Some(b) = &mut self.binding {
            people.show_one(&mut b.updated_by);
        }
    }
}

/// The installation `name` in `org`, or 404.
async fn installation(
    st: &PluginState,
    org: &str,
    name: &str,
) -> Result<PluginInstallation, ApiError> {
    store(st)?
        .installation(org, name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)
}

/// The link slot `slot` its manifest declares, or 404.
fn declared<'a>(
    installation: &'a PluginInstallation,
    slot: &str,
) -> Result<&'a LinkSlot, ApiError> {
    installation.manifest.links.get(slot).ok_or_else(|| {
        ApiError::NotFoundWith(format!(
            "plugin installation `{}` declares no link slot `{slot}`",
            installation.name
        ))
    })
}

/// An installation's link slots, in name order, each with its binding or
/// `null`. Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugins/{name}/links",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "A plugin's link slots and their base URLs",
    responses(
        (status = 200, body = [PluginLinkDto]),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn list_plugin_links(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<Vec<PluginLinkDto>>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let installation = installation(&st, &org, &name).await?;
    let states = store(&st)?
        .link_slot_states(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let dtos: Vec<PluginLinkDto> = installation
        .manifest
        .links
        .iter()
        .map(|(slot, def)| link_dto(slot, def, states.get(slot)))
        .collect();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dtos).await,
    ))
}

/// Bind a link slot to a base URL, replacing any earlier one. Everyone who
/// views a Run with the plugin's page can then open links under it.
/// Administer on the Org.
///
/// Setting a slot to the base URL it has or had last (compared as
/// normalized) needs no step-up; any other base URL, the first one set on a
/// slot included, needs one of its own (action). Saving the base URL a slot
/// has writes nothing. The
/// write lands only over the slot as this request read it, so a slot set,
/// changed or cleared between the server's check and its write is 409.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/plugins/{name}/links/{slot}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's link slot")
    ),
    request_body = PutPluginLinkRequest,
    summary = "Bind a plugin link slot to a base URL",
    responses(
        (status = 200, body = PluginLinkDto),
        (status = 400, description = "a malformed base URL"),
        (status = 403, description = "not an org admin, or a step-up is required"),
        (status = 404, description = "no such installation or link slot, or plugins not configured"),
        (status = 409, description = "the slot was set, changed or cleared between the server's check and its write")
    )
)]
pub(crate) async fn put_plugin_link(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
    StrictJson(body): StrictJson<PutPluginLinkRequest>,
) -> Result<Json<PluginLinkDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let installation = installation(&st, &org, &name).await?;
    let def = declared(&installation, &slot)?;
    let base_url = normalize_connection_base_url(&body.base_url)?;
    let store = store(&st)?;
    let state = store
        .link_slot_states(&installation.id)
        .await
        .map_err(plugin_store_api_error)?
        .remove(&slot)
        .unwrap_or(LinkSlotState::NeverSet);
    // Compared as normalized; a stored value that no longer normalizes
    // (written behind the API's back, or by an older rule) counts as
    // another URL.
    let same = state
        .last_base_url()
        .is_some_and(|last| normalize_connection_base_url(last).ok().as_ref() == Some(&base_url));
    match &state {
        LinkSlotState::Set(_) if same => {
            // Nothing changes, so nothing is written: who set it, and when,
            // stay as they are.
            guard.exempt("unchanged");
            let dto = link_dto(&slot, def, Some(&state));
            return Ok(Json(
                crate::base::people::shown(st.identities.as_deref(), dto).await,
            ));
        }
        LinkSlotState::Cleared { .. } if same => {
            guard.exempt("sets a cleared link slot to its last base URL")
        }
        // A slot never set asks too (flow audit C19): its first base URL
        // is where every viewer who clicks the link goes, as much as a
        // later one is.
        LinkSlotState::NeverSet | LinkSlotState::Set(_) | LinkSlotState::Cleared { .. } => {
            guard.require(change_lines(&base_url, &state)).await?
        }
    }
    let binding = PluginLinkBinding {
        installation_id: installation.id.clone(),
        slot: slot.clone(),
        base_url,
        updated_by: by.clone(),
        updated_at: st.clock.now().await.0,
    };
    store
        .put_link_binding(&binding, &state)
        .await
        .map_err(|e| match e {
            PluginStoreError::Changed(_) => ApiError::Conflict(format!(
                "the `{slot}` link of plugin installation `{}` was set, changed or cleared \
                 by someone else after this request read it; nothing was saved. Read the \
                 links again before you save",
                installation.name
            )),
            e => plugin_store_api_error(e),
        })?;
    // WARN: the rows keep only the current and the last base URL, so this
    // line is the only record of earlier ones, and must survive
    // `RUST_LOG=warn`.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot,
        base_url = %binding.base_url,
        was = state.last_base_url().unwrap_or("(never set)"),
        by,
        "plugin link bound"
    );
    let dto = link_dto(&slot, def, Some(&LinkSlotState::Set(binding)));
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// The code of the 404 a clear answers when the slot has no base URL.
const LINK_NOT_SET: &str = "link_not_set";

/// Clear a link slot's base URL: the plugin's page shows no link there from
/// the next mint on. The slot keeps the base URL as its last, so setting it
/// to another later needs a step-up. A binding is cleared even when the
/// manifest no longer declares its slot, so a row left behind can always be
/// removed. Administer on the Org; no step-up.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/plugins/{name}/links/{slot}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's link slot")
    ),
    summary = "Clear a plugin link slot's base URL",
    responses(
        (status = 204, description = "cleared"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured; or `{code: \"link_not_set\", message}` when the slot has no base URL to clear")
    )
)]
pub(crate) async fn delete_plugin_link(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let installation = installation(&st, &org, &name).await?;
    let removed = store(&st)?
        .delete_link_binding(&installation.id, &slot)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or_else(|| ApiError::Coded {
            // Coded, so a client can tell "someone cleared it first" from
            // "no such installation", which is a plain 404.
            status: StatusCode::NOT_FOUND,
            code: LINK_NOT_SET,
            message: format!(
                "plugin installation `{}` has no base URL set for link slot `{slot}`",
                installation.name
            ),
        })?;
    // WARN: the binding is gone, so this line is the only record of who
    // cleared it.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot,
        base_url = %removed.base_url,
        by,
        "plugin link cleared"
    );
    Ok(StatusCode::NO_CONTENT)
}
