//! Which installation a `scarab-api` token proves (ADR-0076 §7, ADR-0086
//! §4): the gate API a plugin calls (`api::plugin::gates`) and PluginApi
//! (`api::plugin::api`) both start from it.

use axum::http::HeaderMap;
use scarab_plugin::{installation_id_of_service_account, InstallationState, PluginInstallation};

use crate::base::error::ApiError;
use crate::plugin::state::PluginState;

/// The installation a `scarab-api` token proves, read from the store on
/// this request and enabled. 401 for a token that proves nothing (or with
/// no verifier wired); 403 for a killed installation. What it may do is the
/// caller's check: the gate API asks for `resolve_gates`, PluginApi for an
/// endpoint registration and a DelegatedCallerHandle.
pub(crate) async fn api_token_installation(
    st: &PluginState,
    headers: &HeaderMap,
) -> Result<PluginInstallation, ApiError> {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
        .ok_or(ApiError::Unauthorized)?;
    let verifier = st.plugin_api_tokens.as_deref().ok_or_else(|| {
        tracing::warn!("gate api: no plugin api token verifier configured; refusing the call");
        ApiError::Unauthorized
    })?;
    let sa = verifier.verify(token).await.map_err(|e| {
        tracing::info!(error = %e, "gate api: plugin token rejected");
        ApiError::Unauthorized
    })?;
    if sa.namespace != st.plugin_policy.namespace {
        tracing::warn!(namespace = %sa.namespace, "gate api: token from outside the plugin namespace");
        return Err(ApiError::Unauthorized);
    }
    let id =
        installation_id_of_service_account(&sa.service_account).ok_or(ApiError::Unauthorized)?;
    let store = st.plugins.as_deref().ok_or(ApiError::Unauthorized)?;
    let installation = store
        .installation_by_id(id)
        .await
        .map_err(crate::plugin::store::plugin_store_api_error)?
        .ok_or(ApiError::Unauthorized)?;
    if installation.state == InstallationState::Killed {
        return Err(ApiError::Denied(format!(
            "plugin installation `{}` is killed (ADR-0072 §10)",
            installation.name
        )));
    }
    Ok(installation)
}
