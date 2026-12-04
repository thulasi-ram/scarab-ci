//! Link bindings: an org admin binds each link slot a plugin's manifest
//! declares (`links`) to a base URL. A plugin's page on the Run page asks
//! the page to open a slot and a path, and the page opens the bound base
//! URL with the path, only for a bound slot. A mint hands the page the
//! bound slots ([`crate::api::plugin::frame`]).
//!
//! Setting a slot that has no base URL, and clearing one, need no step-up:
//! a link opens a page in the viewer's own browser, and the plugin never
//! calls it. Changing the base URL of a slot that has one does (window): it
//! sends everyone who clicks the plugin's link somewhere else, and the
//! viewer cannot tell. Administer on the Org, as for the installation's
//! other settings. Every bind and clear is logged at WARN, as connection
//! binds are: the row keeps only the current binding.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_plugin::{LinkSlot, PluginInstallation, PluginLinkBinding, PluginStoreError};

use crate::base::error::ApiError;
use crate::plugin::state::PluginState;
use crate::plugin::store::plugin_store_api_error;
use crate::step_up::GuardCtx;

use super::{normalize_connection_base_url, org_admin, store};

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

fn link_dto(name: &str, slot: &LinkSlot, bound: Option<&PluginLinkBinding>) -> PluginLinkDto {
    PluginLinkDto {
        slot: name.to_string(),
        description: slot.description.clone(),
        prefill_from_connection: slot.prefill_from_connection.clone(),
        binding: bound.map(|b| PluginLinkBindingDto {
            base_url: b.base_url.clone(),
            updated_by: b.updated_by.clone(),
            updated_at: b.updated_at,
        }),
    }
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
    let bound = store(&st)?
        .link_bindings(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let dtos: Vec<PluginLinkDto> = installation
        .manifest
        .links
        .iter()
        .map(|(slot, def)| link_dto(slot, def, bound.iter().find(|b| &b.slot == slot)))
        .collect();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dtos).await,
    ))
}

/// Bind a link slot to a base URL, replacing any earlier one. Everyone who
/// views a Run with the plugin's page can then open links under it.
/// Administer on the Org.
///
/// Setting a slot that has no base URL, or saving the one it has (as
/// normalized), needs no step-up; changing it to another does (window). The
/// write lands only over the base URL this was decided against, so one that
/// changed meanwhile is 409.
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
        (status = 409, description = "the slot's base URL changed meanwhile")
    )
)]
pub(crate) async fn put_plugin_link(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
    Json(body): Json<PutPluginLinkRequest>,
) -> Result<Json<PluginLinkDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let installation = installation(&st, &org, &name).await?;
    let def = declared(&installation, &slot)?;
    let base_url = normalize_connection_base_url(&body.base_url)?;
    let store = store(&st)?;
    let current = store
        .link_bindings(&installation.id)
        .await
        .map_err(plugin_store_api_error)?
        .into_iter()
        .find(|b| b.slot == slot)
        .map(|b| b.base_url);
    match &current {
        None => guard.exempt("sets a link slot that has no base URL"),
        // Compared as normalized; a stored value that does not normalize
        // (written behind the API's back) counts as another URL.
        Some(was) if normalize_connection_base_url(was).ok().as_ref() == Some(&base_url) => {
            guard.exempt("unchanged")
        }
        Some(was) => {
            guard
                .require_noting(vec![format!("base_url was = {was}")])
                .await?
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
        .put_link_binding(&binding, current.as_deref())
        .await
        .map_err(|e| match e {
            PluginStoreError::Changed(_) => ApiError::Conflict(format!(
                "the `{slot}` link of plugin installation `{}` changed meanwhile; reload it \
                 and try again",
                installation.name
            )),
            e => plugin_store_api_error(e),
        })?;
    // WARN: the row keeps only the current binding, so this line is the only
    // record of an earlier one, and must survive `RUST_LOG=warn`.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot,
        base_url = %binding.base_url,
        by,
        "plugin link bound"
    );
    let dto = link_dto(&slot, def, Some(&binding));
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Clear a link slot's base URL: the plugin's page shows no link there from
/// the next mint on. A binding is cleared even when the manifest no longer
/// declares its slot, so a row left behind can always be removed. Administer
/// on the Org.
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
        (status = 404, description = "no such installation, or no binding for the slot, or plugins not configured")
    )
)]
pub(crate) async fn delete_plugin_link(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let installation = installation(&st, &org, &name).await?;
    store(&st)?
        .delete_link_binding(&installation.id, &slot)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or_else(|| {
            ApiError::NotFoundWith(format!(
                "plugin installation `{}` has no base URL set for link slot `{slot}`",
                installation.name
            ))
        })?;
    // WARN: the row is gone, so this line is the only record of who cleared
    // it.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot,
        by,
        "plugin link cleared"
    );
    Ok(StatusCode::NO_CONTENT)
}
