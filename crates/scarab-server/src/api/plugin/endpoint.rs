//! The endpoint handler (ADR-0086 §1, §2): what core does with each
//! outside request to a Plugin's endpoint, steps 0 to 8 of
//! [`crate::plugin::endpoint`]'s notes.

use std::sync::{Arc, OnceLock};
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use scarab_identity::{PrincipalToken, PrincipalTokenKind};
use scarab_plugin::InstallationState;

use crate::base::error::ApiError;
use crate::plugin::endpoint::{
    matched_endpoint_operations, parse_json_without_duplicate_keys,
    protected_resource_metadata_url, ENDPOINT_CONNECT_TIMEOUT, ENDPOINT_REQUEST_TIMEOUT,
    HANDLE_HEARTBEAT_INTERVAL, MAX_ENDPOINT_REQUEST_BYTES, MAX_ENDPOINT_RESPONSE_BYTES,
};
use crate::plugin::endpoint_address::{canonical_endpoint_url, endpoint_registration};
use crate::plugin::state::PluginState;

/// The client every endpoint and frame request goes through: no redirects,
/// no proxy, bounded connect and request time.
pub(super) fn upstream_client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(ENDPOINT_CONNECT_TIMEOUT)
                .timeout(ENDPOINT_REQUEST_TIMEOUT)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| format!("the endpoint client could not be built: {e}"))
}

/// Where the installation's endpoint `path` (a frame's `ui/...` path
/// included) is reached: its Service in the plugin namespace, or, in a
/// test, the base URL it set.
pub(super) fn upstream_url(st: &PluginState, installation_id: &str, path: &str) -> String {
    match &st.plugin_endpoint_upstream_override {
        Some(base) => format!("{}/{path}", base.trim_end_matches('/')),
        None => format!(
            "http://{}.{}.svc:{}/{path}",
            scarab_plugin_k8s::objects::endpoint_service_name(installation_id),
            st.plugin_policy.namespace,
            scarab_plugin::PLUGIN_ENDPOINT_PORT
        ),
    }
}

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
    ApiError::Ceremony {
        status,
        code,
        message: message.into(),
    }
    .into_response()
}

/// The caller's `oauth` token, if the request presents a usable one for
/// this endpoint.
async fn endpoint_token(
    st: &PluginState,
    headers: &HeaderMap,
    org: &str,
    audience: &str,
) -> Result<PrincipalToken, bool> {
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
        && token.audience.as_deref() == Some(audience)
        && token.scope.org() == org;
    if !usable {
        return Err(true);
    }
    // A token's first use is stored at once: the token endpoint refuses a
    // refresh retry, and revokes the grant, once the access token minted by
    // the rotation being retried has been used (oauth_server.rs). Later uses
    // are not recorded here.
    if token.last_used_at.is_none() {
        if let Err(e) = tokens.touch(&token.id, now, 1).await {
            tracing::warn!(token = %token.id, error = %e, "plugin endpoint: a token's first use was not stored");
        }
    }
    Ok(token)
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

/// What the Plugin answered, read within the caps.
struct PluginAnswer {
    status: StatusCode,
    json: bool,
    body: Vec<u8>,
}

/// POST `body` to `url` with the handle and read the answer within the caps.
async fn forward(
    url: &str,
    handle_value: &str,
    request_id: &str,
    body: Vec<u8>,
) -> Result<PluginAnswer, String> {
    let client = upstream_client()?;
    let mut resp = client
        .post(url)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json")
        .header(
            scarab_plugin::PLUGIN_DELEGATED_CALLER_HANDLE_HEADER,
            handle_value,
        )
        .header("x-request-id", request_id)
        .body(body)
        .send()
        .await
        .map_err(|e| format!("the plugin could not be reached: {e}"))?;
    let status = resp.status();
    let json = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"));
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_ENDPOINT_RESPONSE_BYTES as u64)
    {
        return Err("the plugin's answer is larger than the endpoint passes on".into());
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("reading the plugin's answer: {e}"))?
    {
        if out.len() + chunk.len() > MAX_ENDPOINT_RESPONSE_BYTES {
            return Err("the plugin's answer is larger than the endpoint passes on".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(PluginAnswer {
        status: StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
        json,
        body: out,
    })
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
    Path((org, id, endpoint_path)): Path<(String, String, String)>,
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
    // 2. The caller's token, for this endpoint and nothing else; its
    //    audience comes from the path alone.
    let audience = canonical_endpoint_url(&st.public_url, &org, &id, &endpoint_path);
    let metadata_url = protected_resource_metadata_url(&st.public_url, &org, &id, &endpoint_path);
    let token = match endpoint_token(&st, &headers, &org, &audience).await {
        Ok(t) => t,
        Err(invalid) => return unauthorized(&metadata_url, invalid),
    };
    // 3. The installation, read now.
    let Some(plugins) = st.plugins.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let installation = match plugins.installation_by_id(&id).await {
        Ok(Some(i)) if i.org == org => i,
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return crate::plugin::store::plugin_store_api_error(e).into_response(),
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
    let url = upstream_url(&st, &installation.id, &endpoint_path);
    let call = forward(&url, &handle_value, &request_id, forwarded);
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
            tracing::warn!(installation = %installation.id, %request_id, error = %e, "plugin endpoint: no answer");
            return refused(StatusCode::BAD_GATEWAY, "plugin_unanswered", e);
        }
    };
    let passable = (answer.status.is_success() || answer.status.is_client_error())
        && (answer.body.is_empty() || answer.json);
    if !passable {
        tracing::warn!(
            installation = %installation.id,
            %request_id,
            status = answer.status.as_u16(),
            json = answer.json,
            "plugin endpoint: an answer the endpoint does not pass on"
        );
        return refused(
            StatusCode::BAD_GATEWAY,
            "plugin_answer_refused",
            "the plugin answered with a status or content type the endpoint does not pass on",
        );
    }
    let mut resp = Response::new(Body::from(answer.body.clone()));
    *resp.status_mut() = answer.status;
    let h = resp.headers_mut();
    if !answer.body.is_empty() {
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
