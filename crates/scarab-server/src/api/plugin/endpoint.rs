//! The endpoint handler (ADR-0086 §1, §2): what core does with each
//! outside request to a Plugin's endpoint, steps 0 to 8 of
//! [`crate::plugin::endpoint`]'s notes.

use std::sync::Arc;
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};

use scarab_identity::{PluginEndpointTarget, PrincipalToken, PrincipalTokenKind};
use scarab_plugin::InstallationState;

use crate::base::error::ApiError;
use crate::plugin::endpoint::{
    matched_endpoint_operations, parse_json_without_duplicate_keys, HANDLE_HEARTBEAT_INTERVAL,
    MAX_ENDPOINT_REQUEST_BYTES, MAX_ENDPOINT_RESPONSE_BYTES,
};
use crate::plugin::endpoint_address::{endpoint_registration, granted_endpoint, EndpointResource};
use crate::plugin::state::PluginState;
use crate::plugin::store::installation_of_org;

/// A 401 naming where the caller learns how to get a token (RFC 9728).
fn unauthorized(metadata_url: &str, invalid_token: bool) -> Response {
    let value = if invalid_token {
        format!("Bearer error=\"invalid_token\", resource_metadata=\"{metadata_url}\"")
    } else {
        format!("Bearer resource_metadata=\"{metadata_url}\"")
    };
    let mut resp = StatusCode::UNAUTHORIZED.into_response();
    if let Ok(v) = HeaderValue::from_str(&value) {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, v);
    }
    resp
}

pub(super) fn refused(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
) -> Response {
    ApiError::Coded {
        status,
        code,
        message: message.into(),
    }
    .into_response()
}

/// The caller's `oauth` token, if the request presents a usable one for
/// `resource`, and the endpoint it was granted for. `Err` says whether one
/// was presented.
async fn endpoint_token(
    st: &PluginState,
    headers: &HeaderMap,
    resource: &EndpointResource,
) -> Result<(PrincipalToken, PluginEndpointTarget), bool> {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| t.starts_with(scarab_identity::OAUTH_ACCESS_TOKEN_PREFIX));
    let Some(presented) = presented else {
        return Err(false);
    };
    let Some(tokens) = st.api_tokens.as_ref() else {
        return Err(true);
    };
    let token = tokens
        .by_hash(
            &scarab_identity::api_token_hash(presented),
            &scarab_identity::restricted_api_token_hash(presented),
        )
        .await
        .map_err(|_| true)?
        .ok_or(true)?;
    let now = st.clock.now().await.0;
    let usable = token.is_live(now)
        && token.kind == PrincipalTokenKind::Oauth
        && token.audience.as_deref() == Some(&resource.url(&st.public_url))
        && token.scope.org() == resource.org();
    if !usable {
        return Err(true);
    }
    let target = granted_endpoint(st, &token.id, resource)
        .await
        .ok_or(true)?;
    // A token's first use is stored at once: the token endpoint refuses a
    // refresh retry, and revokes the grant, once the access token minted by
    // the rotation being retried has been used (oauth_server.rs). Later uses
    // are not recorded here.
    if token.last_used_at.is_none() {
        if let Err(e) = tokens.touch(&token.id, now, 1).await {
            tracing::warn!(token = %token.id, error = %e, "plugin endpoint: a token's first use was not stored");
        }
    }
    Ok((token, target))
}

/// Delete the handle when the request ends, however it ends (a dropped
/// connection included).
struct HandleCleanup {
    store: Option<Arc<dyn scarab_plugin::DelegatedCallStore>>,
    id: String,
}

impl Drop for HandleCleanup {
    fn drop(&mut self) {
        let (Some(store), Ok(rt)) = (self.store.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let id = std::mem::take(&mut self.id);
        rt.spawn(async move {
            if let Err(e) =
                scarab_plugin::DelegatedCallStore::delete_delegated_caller_handle(store.as_ref(), &id)
                    .await
            {
                tracing::warn!(handle = %id, error = %e, "plugin endpoint: a handle was not deleted");
            }
        });
    }
}

/// Forward one outside request to the endpoint `endpoint_path` of
/// installation `id` (module notes). Authenticated by the caller's `oauth`
/// token alone.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugin-installations/{id}/endpoints/{endpoint_path}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the installation's id"),
        ("endpoint_path" = String, Path, description = "a path the installation's manifest registers")
    ),
    summary = "Call a plugin's endpoint as yourself, with an OAuth token granted for it",
    request_body(content = Object, description = "one JSON value, in the form the plugin's endpoint takes"),
    responses(
        (status = 200, description = "the plugin's answer, passed on as data"),
        (status = 400, description = "a body that is not JSON, repeats a key, or matches no operation or more than one"),
        (status = 401, description = "no OAuth token for this endpoint, or one that is not usable here; `WWW-Authenticate` names the protected resource metadata"),
        (status = 404, description = "no such installation or endpoint in this org, or the OAuth authorization server is off"),
        (status = 413, description = "the body is too large"),
        (status = 415, description = "not `application/json`, or a `Content-Encoding`"),
        (status = 429, description = "the caller or the installation is at its request limit"),
        (status = 502, description = "the plugin could not be reached, or answered with something the endpoint does not pass on"),
        (status = 503, description = "the installation is killed, held by the plugin runtime, or its publisher is no longer trusted")
    )
)]
pub(crate) async fn plugin_endpoint(
    State(st): State<PluginState>,
    Path((org, installation_id, endpoint_path)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let target = PluginEndpointTarget {
        installation_id,
        endpoint_path,
    };
    let resource = EndpointResource::Installation { org, target };
    serve_endpoint(st, resource, headers, body).await
}

/// The same at a readable address: forward one outside request to the
/// endpoint that `label` of `org` points at now. Without a usable token the
/// answer is the same whether or not the org, the address or a plugin is
/// there.
#[utoipa::path(
    post,
    path = "/v1/plugins/{org}/{label}",
    params(
        ("org" = String, Path, description = "org"),
        ("label" = String, Path, description = "a label an org admin pointed at a plugin's endpoint")
    ),
    summary = "Call a plugin's endpoint at its readable address, with an OAuth token granted for it",
    request_body(content = Object, description = "one JSON value, in the form the plugin's endpoint takes"),
    responses(
        (status = 200, description = "the plugin's answer, passed on as data"),
        (status = 400, description = "a body that is not JSON, repeats a key, or matches no operation or more than one"),
        (status = 401, description = "no OAuth token for this address, or one that is not usable here, also when the address points nowhere; `WWW-Authenticate` names the protected resource metadata"),
        (status = 404, description = "an org or label that no address can have, the OAuth authorization server is off, or, with a usable token, the plugin no longer has the endpoint"),
        (status = 413, description = "the body is too large"),
        (status = 415, description = "not `application/json`, or a `Content-Encoding`"),
        (status = 429, description = "the caller or the installation is at its request limit"),
        (status = 502, description = "the plugin could not be reached, or answered with something the endpoint does not pass on"),
        (status = 503, description = "the installation is killed, held by the plugin runtime, or its publisher is no longer trusted")
    )
)]
pub(crate) async fn addressed_plugin_endpoint(
    State(st): State<PluginState>,
    Path((org, label)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match EndpointResource::address(&org, &label) {
        Some(resource) => serve_endpoint(st, resource, headers, body).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Steps 0 to 8 of the module notes, for the endpoint `resource` leads to.
async fn serve_endpoint(
    st: PluginState,
    resource: EndpointResource,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // 0. No OAuth server, no token for an endpoint: nothing is served.
    if !crate::api::plugin::oauth_server::server_on(&st) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // 1. The body's shape, before anything is read.
    if body.len() > MAX_ENDPOINT_REQUEST_BYTES {
        return refused(
            StatusCode::PAYLOAD_TOO_LARGE,
            "endpoint_body_too_large",
            format!("the endpoint takes at most {MAX_ENDPOINT_REQUEST_BYTES} bytes"),
        );
    }
    let json_content = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"));
    if !json_content || headers.contains_key(header::CONTENT_ENCODING) {
        return refused(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "endpoint_body_not_json",
            "the endpoint takes `application/json` with no `Content-Encoding`",
        );
    }
    // 2. The caller's token, for this URL and nothing else; its audience
    //    comes from the path alone, and what a readable address points at is
    //    read only for a token that names it.
    let (token, target) = match endpoint_token(&st, &headers, &resource).await {
        Ok(granted) => granted,
        Err(invalid) => return unauthorized(&resource.metadata_url(&st.public_url), invalid),
    };
    let endpoint_path = target.endpoint_path;
    // 3. The installation, read now.
    let Some(plugins) = st.plugins.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let installation =
        match installation_of_org(plugins, resource.org(), &target.installation_id).await {
            Ok(i) => i,
            Err(e) => return e.into_response(),
        };
    let Some(registration) = endpoint_registration(&installation, &endpoint_path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Killed, held or delisted: it may run again, and its grants stay.
    if installation.state != InstallationState::Enabled {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin_killed",
            format!("plugin installation `{}` is killed", installation.name),
        );
    }
    if installation.held_by_the_runtime() {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin_held",
            format!(
                "plugin installation `{}` is held by the plugin runtime",
                installation.name
            ),
        );
    }
    if crate::plugin::policy::check_trusted_service(
        &st.plugin_policy,
        &installation.manifest,
        &installation.image,
    )
    .is_err()
    {
        return refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "plugin_publisher_not_trusted",
            format!(
                "plugin installation `{}` is not from a publisher this server trusts now",
                installation.name
            ),
        );
    }
    // 4. The limits, held to the end of the request.
    let _admission = match st.plugin_endpoint_limits.admit(
        &installation.id,
        &token.owner_subject,
        Instant::now(),
    ) {
        Ok(a) => a,
        Err(why) => {
            let mut resp = refused(StatusCode::TOO_MANY_REQUESTS, "endpoint_rate_limited", why);
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
            return resp;
        }
    };
    // 5. Core's own parse, matched to the declared operations.
    let parsed = match parse_json_without_duplicate_keys(&body) {
        Ok(v) => v,
        Err(e) => {
            return refused(
                StatusCode::BAD_REQUEST,
                "endpoint_body_unreadable",
                format!("the body is not JSON the endpoint takes: {e}"),
            )
        }
    };
    let names = match matched_endpoint_operations(registration, &parsed) {
        Ok(names) => names,
        Err(e) => return refused(StatusCode::BAD_REQUEST, "endpoint_operation_unmatched", e),
    };
    let forwarded = match serde_json::to_vec(&parsed) {
        Ok(b) => b,
        Err(e) => return ApiError::Internal(e.to_string()).into_response(),
    };
    // 6. The handle, bound to this request.
    let name_refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let (handle_value, handle) = match crate::plugin::api::mint_delegated_caller_handle(
        st.delegated_calls.as_deref(),
        &st.plugin_policy,
        st.clock.as_ref(),
        &installation,
        &token,
        &name_refs,
    )
    .await
    {
        Ok(h) => h,
        Err(e) => return e.into_response(),
    };
    let _cleanup = HandleCleanup {
        store: st.delegated_calls.clone(),
        id: handle.id.clone(),
    };
    // 7. Forward, heartbeating the handle while the Plugin works.
    let request_id = uuid::Uuid::new_v4().to_string();
    let mut forwarded_headers = HeaderMap::new();
    forwarded_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    forwarded_headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    for (name, value) in [
        (
            scarab_plugin::PLUGIN_DELEGATED_CALLER_HANDLE_HEADER,
            handle_value.as_str(),
        ),
        ("x-request-id", request_id.as_str()),
    ] {
        match HeaderValue::from_str(value) {
            Ok(v) => {
                forwarded_headers.insert(name, v);
            }
            Err(e) => return ApiError::Internal(e.to_string()).into_response(),
        }
    }
    let call = st.upstream.call(
        Method::POST,
        &installation.id,
        &endpoint_path,
        forwarded_headers,
        Some(forwarded),
        MAX_ENDPOINT_RESPONSE_BYTES,
    );
    tokio::pin!(call);
    let mut heartbeat = tokio::time::interval(HANDLE_HEARTBEAT_INTERVAL);
    heartbeat.tick().await;
    let answer = loop {
        tokio::select! {
            answer = &mut call => break answer,
            _ = heartbeat.tick() => {
                if let Some(store) = st.delegated_calls.as_deref() {
                    let now = st.clock.now().await.0;
                    if let Err(e) = store.heartbeat_delegated_caller_handle(&handle.id, now).await {
                        tracing::warn!(error = %e, "plugin endpoint: a heartbeat failed");
                    }
                }
            }
        }
    };
    // 8. The answer, as data.
    let answer = match answer {
        Ok(a) => a,
        Err(e) => {
            // The cause names the plugin's address inside the cluster: it
            // stays in the log.
            tracing::warn!(installation = %installation.id, %request_id, error = %e, "plugin endpoint: no answer");
            return refused(
                StatusCode::BAD_GATEWAY,
                "plugin_unanswered",
                "the plugin could not be reached, or answered with more than the endpoint passes on",
            );
        }
    };
    let json = answer.is_media_type("application/json");
    let passable = (answer.status().is_success() || answer.status().is_client_error())
        && (answer.body().is_empty() || json);
    if !passable {
        tracing::warn!(
            installation = %installation.id,
            %request_id,
            status = answer.status().as_u16(),
            json,
            "plugin endpoint: an answer the endpoint does not pass on"
        );
        return refused(
            StatusCode::BAD_GATEWAY,
            "plugin_answer_refused",
            "the plugin answered with a status or content type the endpoint does not pass on",
        );
    }
    let status = answer.status();
    let body = answer.into_body();
    let has_body = !body.is_empty();
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    if has_body {
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
    );
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        h.insert("x-scarab-endpoint-request-id", v);
    }
    resp
}
