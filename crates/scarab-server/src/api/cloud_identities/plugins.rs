//! The plugins a `certificate` identity can name, for whoever may write one
//! (ADR-0090). Listing the org's plugin installations is an org admin's,
//! and a Project admin may write a Project-scope identity, so this read
//! gives each caller who may write an identity at a scope what the form
//! needs and nothing more: each installation that provides step
//! credentials, by name, with whether it can serve now and the settings its
//! manifest declares. No image, config, connection or exchange request.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use scarab_plugin::InstallationState;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::IdentityAccess;
use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::orgs::stored_project_name;
use crate::exec::step_credential::{withheld, Withheld};
use crate::plugin::store::plugin_store_api_error;
use crate::state::AppState;

/// `GET /v1/orgs/{org}/cloud-identities/plugins` query: the scope the
/// caller defines or changes an identity at. Another key is 400, naming it.
#[derive(Debug, Default, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct CloudIdentityPluginsQuery {
    /// The Project (matched ignoring ASCII case).
    #[serde(default)]
    pub project: Option<String>,
    /// The Environment.
    #[serde(default)]
    pub environment: Option<String>,
}

/// Whether a plugin installation can serve a credential now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CloudIdentityPluginStateDto {
    /// It serves the identities that name it.
    Serving,
    /// An org admin killed it: Steps get no credential from it.
    Killed,
    /// The plugin runtime holds it (its isolation probe failed, or the
    /// runtime refused to run it): Steps get no credential from it.
    Held,
    /// The connection its exchange uses is not bound, or is bound with a
    /// credential: until an org admin binds it as passthrough, Steps get no
    /// credential from it.
    ConnectionNotPassthrough,
    /// The connection its exchange uses is bound to a host its manifest no
    /// longer declares, since an upgrade: until an org admin binds it
    /// again, Steps get no credential from it.
    ConnectionHostChanged,
    /// This server cannot read the installation (a newer Scarab stored it),
    /// so neither its settings: Steps get no credential from it here.
    Unreadable,
}

impl CloudIdentityPluginStateDto {
    /// The state of an installation, from why it serves no identity now
    /// ([`withheld`]); `None` for one not approved to provide step
    /// credentials, which no identity can name.
    fn of(withheld: Option<&Withheld>) -> Option<Self> {
        match withheld {
            None => Some(Self::Serving),
            Some(Withheld::Killed) => Some(Self::Killed),
            Some(Withheld::Held) => Some(Self::Held),
            Some(Withheld::ConnectionHasCredential { .. } | Withheld::ConnectionUnbound { .. }) => {
                Some(Self::ConnectionNotPassthrough)
            }
            Some(Withheld::ConnectionHostChanged { .. }) => Some(Self::ConnectionHostChanged),
            Some(Withheld::NotApproved) => None,
        }
    }
}

/// One setting a plugin's manifest declares for the identities that name
/// it.
#[derive(Debug, Serialize, ToSchema)]
pub struct CloudIdentityPluginSettingDto {
    pub name: String,
    /// The pattern a value must match whole.
    pub pattern: String,
    pub optional: bool,
}

/// A plugin installation a `certificate` identity can name.
#[derive(Debug, Serialize, ToSchema)]
pub struct CloudIdentityPluginDto {
    /// The installation's name: what an identity's `plugin` names.
    pub name: String,
    /// The plugin's own name, from its manifest.
    pub plugin: String,
    pub state: CloudIdentityPluginStateDto,
    /// Why this server cannot read it, naming the version it needs when its
    /// manifest says one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The settings an identity that names it holds, by name. Empty for one
    /// this server cannot read.
    pub settings: Vec<CloudIdentityPluginSettingDto>,
}

/// **The plugins a certificate identity can name**: each of the org's
/// installations approved to provide step credentials, with whether it
/// serves now and the settings its manifest declares. One that serves
/// nothing now (killed, held, or its exchange connection not bound as
/// passthrough or to be bound again) is listed: an identity may still name
/// it. So is one this server cannot read, with why and no settings. Needs what
/// defining an identity at the scope given needs: Administer on the
/// Project for Project scope, or on the Org for any other.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/cloud-identities/plugins",
    params(("org" = String, Path, description = "org"), CloudIdentityPluginsQuery),
    summary = "The plugins a certificate cloud identity can name, with their settings",
    responses(
        (status = 200, body = Vec<CloudIdentityPluginDto>),
        (status = 403, description = "no Administer where an identity at that scope is written")
    )
)]
pub(crate) async fn list_cloud_identity_plugins(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<CloudIdentityPluginsQuery>,
) -> Result<Json<Vec<CloudIdentityPluginDto>>, ApiError> {
    // Authorized on the Project as stored, as the write is.
    let project = match q.project {
        Some(typed) => Some(
            stored_project_name(st.connections.as_deref(), &org, &typed)
                .await?
                .unwrap_or(typed),
        ),
        None => None,
    };
    let scope = IdentityAccess::Write.rbac_scope(&org, project.as_deref(), q.environment.is_some());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let Some(plugins) = st.plugins.as_deref() else {
        return Ok(Json(Vec::new()));
    };
    let installations = plugins
        .installations(&org)
        .await
        .map_err(plugin_store_api_error)?;
    let mut out = Vec::new();
    // Whether it provides step credentials cannot be told: an identity may
    // name it, so it is listed.
    for unreadable in &installations.unreadable {
        out.push(CloudIdentityPluginDto {
            name: unreadable.name.clone(),
            plugin: unreadable.plugin.clone(),
            state: match unreadable.state {
                Some(InstallationState::Killed) => CloudIdentityPluginStateDto::Killed,
                _ => CloudIdentityPluginStateDto::Unreadable,
            },
            reason: Some(unreadable.reason()),
            settings: Vec::new(),
        });
    }
    for installation in &installations.readable {
        if !installation.manifest.provides_step_credentials() {
            continue;
        }
        let (state, reason) = match withheld(plugins, installation).await {
            Ok(why) => (CloudIdentityPluginStateDto::of(why.as_ref()), None),
            // Its connection, not the installation: listed all the same.
            Err(e) => match e.unreadable() {
                Some(why) => (Some(CloudIdentityPluginStateDto::Unreadable), Some(why)),
                None => return Err(plugin_store_api_error(e)),
            },
        };
        let (Some(state), Some(registration)) = (state, installation.manifest.step_credential())
        else {
            continue;
        };
        out.push(CloudIdentityPluginDto {
            name: installation.name.clone(),
            plugin: installation.plugin.clone(),
            state,
            reason,
            settings: registration
                .settings
                .iter()
                .map(|(name, rule)| CloudIdentityPluginSettingDto {
                    name: name.clone(),
                    pattern: rule.pattern.clone(),
                    optional: rule.optional,
                })
                .collect(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(out))
}
