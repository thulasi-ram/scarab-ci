//! The framed Plugin UI handlers: the web UI mints a frame session for one
//! Run, and the frame's own requests are forwarded to the Plugin
//! ([`crate::plugin::frame`]'s notes).
//!
//! - `POST /v1/runs/{id}/plugin-frames` mints a session: a browser session
//!   only, for a Run the viewer can read, an installation of the Run's org
//!   that may show a page there now. The token is in the answer's body,
//!   never in a URL.
//! - `GET|HEAD /v1/plugin-frames/{installation_id}/{*path}` serves a static
//!   file of the Plugin's `/ui/` with no credential, or, under `api/`, a
//!   data call authenticated by the session's token as
//!   `Authorization: Bearer`, forwarded with the Run's context.
//! - `OPTIONS` on the same path answers the browser's CORS preflight for a
//!   data call.
//!
//! Neither frame route reads a cookie, logs a header, or passes on a header
//! of the request but `If-None-Match`. Each mints its own request id.

use std::time::Instant;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_engine::{RunId, StepId};
use scarab_identity::Action;
use scarab_plugin::{
    PluginFrameSession, PluginInstallation, UiExtensionPoint, FRAME_SESSION_IDLE_MS,
    FRAME_SESSION_MAX_LIFETIME_MS, PLUGIN_FRAME_CONTEXT_HEADER,
};

use crate::api::plugin::endpoint::{refused, upstream_client, upstream_url};
use crate::auth::{authenticate, login_session_may};
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::plugin::endpoint::RequestLimit;
use crate::plugin::frame::{
    frame_context, frame_shows, frame_token_hash, new_frame_token, page_at, passable_content_type,
    CheckedFrame, FrameCaching, FrameContextError, FrameUnavailable, RunPluginGates,
    FRAME_INSTALLATION_CONCURRENT_REQUESTS, FRAME_INSTALLATION_REQUESTS_PER_MINUTE,
    FRAME_SESSION_CONCURRENT_REQUESTS, FRAME_SESSION_REQUESTS_PER_MINUTE, MAX_FRAME_RESPONSE_BYTES,
    PLUGIN_FRAMES_PATH,
};
use crate::plugin::state::PluginState;
use crate::plugin::store::plugin_store_api_error;

/// The longest `If-None-Match` passed on to the Plugin.
const MAX_IF_NONE_MATCH_CHARS: usize = 1024;

// ---------------------------------------------------------------------------
// Mint
// ---------------------------------------------------------------------------

/// `POST /v1/runs/{id}/plugin-frames`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MintPluginFrameRequest {
    pub installation_id: String,
    /// `step_panel` or `run_panel`.
    pub point: String,
    /// The gate step (its key or id), for `step_panel`; absent for
    /// `run_panel`.
    #[serde(default)]
    pub step: Option<String>,
}

/// A frame session: the page to load, and the token its data calls carry.
#[derive(Debug, Serialize, ToSchema)]
pub struct MintPluginFrameResponse {
    /// The frame's page. Holds no credential.
    pub frame_url: String,
    /// The session's token, for the frame's data calls as
    /// `Authorization: Bearer`. Shown here only.
    pub token: String,
    /// When the token stops answering if no data call uses it (Unix ms):
    /// each use moves this on, up to the session's whole life. Mint again
    /// before then.
    pub expires_at: i64,
    /// The origins (`https://host[:port]`) of the installation's
    /// connections: the frame may ask the page to open a link to these
    /// only.
    pub link_origins: Vec<String>,
}

/// Why an installation shows no frame, as the API answers it.
fn unavailable(why: FrameUnavailable, installation: &PluginInstallation) -> ApiError {
    let name = &installation.name;
    match why {
        FrameUnavailable::NoPage => ApiError::NotFoundWith(format!(
            "plugin installation `{name}` shows no page at that place"
        )),
        FrameUnavailable::Killed => ApiError::Ceremony {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "plugin_killed",
            message: format!("plugin installation `{name}` is killed"),
        },
        FrameUnavailable::Held => ApiError::Ceremony {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "plugin_held",
            message: format!("plugin installation `{name}` is held by the plugin runtime"),
        },
    }
}

/// The origins of `installation_id`'s connections, each once.
async fn link_origins(st: &PluginState, installation_id: &str) -> Result<Vec<String>, ApiError> {
    let Some(plugins) = st.plugins.as_deref() else {
        return Ok(Vec::new());
    };
    let mut origins: Vec<String> = Vec::new();
    for connection in plugins
        .connections(installation_id)
        .await
        .map_err(plugin_store_api_error)?
    {
        let Ok(url) = reqwest::Url::parse(&connection.base_url) else {
            continue;
        };
        if !matches!(url.scheme(), "http" | "https") {
            continue;
        }
        let origin = url.origin().ascii_serialization();
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    Ok(origins)
}

/// Mint a frame session for the viewer's browser: the page of one
/// installation at one place of Run `id`.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/plugin-frames",
    params(("id" = String, Path, description = "run id")),
    request_body = MintPluginFrameRequest,
    summary = "Mint a session for a plugin's page on a Run page (web UI only)",
    responses(
        (status = 200, body = MintPluginFrameResponse),
        (status = 400, description = "an unknown place, or a step given for `run_panel` or missing for `step_panel`"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not a browser session, or the viewer cannot read the Run"),
        (status = 404, description = "no such Run, no such installation in the Run's org, no page at that place, or no gate of this Run the installation releases there"),
        (status = 503, description = "the installation is killed or held by the plugin runtime")
    )
)]
pub(crate) async fn mint_plugin_frame(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<MintPluginFrameRequest>,
) -> Result<Json<MintPluginFrameResponse>, ApiError> {
    // A mutation for CSRF's sake: the cookie must come with its token.
    let caller = authenticate(&st, &headers, Action::Write).await?;
    let session = match (&caller.session, caller.is_browser_session()) {
        (Some(session), true) => session.id_hash.clone(),
        _ => {
            return Err(ApiError::Denied(
                "a plugin frame is for the web UI: only a browser session may mint one".into(),
            ))
        }
    };
    let run = RunId(id);
    let Some(scope) = run_scope(st.db.as_ref(), &run).await else {
        return Err(ApiError::NotFound);
    };
    if !caller.may(&st, Action::Read, &scope).await? {
        return Err(ApiError::Forbidden);
    }
    let scarab_identity::Scope::Project { org, .. } = &scope else {
        return Err(ApiError::NotFound);
    };
    let point = UiExtensionPoint::parse(&body.point).ok_or_else(|| {
        ApiError::BadRequest(format!(
            "`point` must be `step_panel` or `run_panel`, got {:?}",
            body.point
        ))
    })?;
    let (Some(plugins), Some(sessions)) = (st.plugins.as_deref(), st.frame_sessions.as_deref())
    else {
        return Err(ApiError::NotFound);
    };
    let installation = match plugins
        .installation_by_id(&body.installation_id)
        .await
        .map_err(plugin_store_api_error)?
    {
        Some(i) if &i.org == org => i,
        _ => return Err(ApiError::NotFound),
    };
    let page = page_at(&installation, point).map_err(|why| unavailable(why, &installation))?;
    let steps = st.db.steps_of_run(&run).await?;
    let step = match (point, body.step) {
        (UiExtensionPoint::StepPanel, Some(step)) => {
            Some(crate::state::step_path::resolve_step(st.db.as_ref(), &run, step).await?)
        }
        (UiExtensionPoint::StepPanel, None) => {
            return Err(ApiError::BadRequest(
                "a `step_panel` frame names its gate `step`".into(),
            ))
        }
        (UiExtensionPoint::RunPanel, Some(_)) => {
            return Err(ApiError::BadRequest(
                "a `run_panel` frame names no `step`".into(),
            ))
        }
        (UiExtensionPoint::RunPanel, None) => None,
    };
    let gates = RunPluginGates::read(st.db.as_ref(), &run, &steps).await?;
    if !frame_shows(point, &gates.released_by(&installation.name), step.as_ref()) {
        return Err(ApiError::NotFoundWith(format!(
            "plugin installation `{}` releases no gate of this Run there",
            installation.name
        )));
    }
    let now = st.clock.now().await.0;
    let token = new_frame_token();
    let frame_session = PluginFrameSession {
        installation_id: installation.id.clone(),
        org: org.clone(),
        run_id: run.0.clone(),
        step: step.map(|StepId(s)| s),
        point,
        principal: caller.principal.subject.clone(),
        browser_session: session,
        created_at: now,
        last_used_at: now,
        expires_at: now + FRAME_SESSION_MAX_LIFETIME_MS,
    };
    sessions
        .put_frame_session(&frame_session, &frame_token_hash(&token))
        .await
        .map_err(plugin_store_api_error)?;
    Ok(Json(MintPluginFrameResponse {
        frame_url: st.frame_origins.page_url(&installation.id, &page.entry),
        token,
        expires_at: (now + FRAME_SESSION_IDLE_MS).min(frame_session.expires_at),
        link_origins: link_origins(&st, &installation.id).await?,
    }))
}

// ---------------------------------------------------------------------------
// The frame's requests
// ---------------------------------------------------------------------------

/// The installation id and the rest of a frame request's raw path (still
/// percent-encoded, with its leading `/`), read from the URI itself: never
/// from a decoded path parameter.
fn frame_path(uri: &Uri) -> Option<(&str, &str)> {
    let rest = uri
        .path()
        .strip_prefix(PLUGIN_FRAMES_PATH)?
        .strip_prefix('/')?;
    let (id, path) = rest.split_at(rest.find('/')?);
    scarab_plugin::is_installation_id(id).then_some((id, path))
}

/// The request's query, if it is one core passes on: printable ASCII, no
/// longer than the broker takes. `Err` refuses the request.
fn passable_query(uri: &Uri) -> Result<Option<&str>, Response> {
    match uri.query() {
        None | Some("") => Ok(None),
        Some(q)
            if q.len() <= scarab_plugin::MAX_PROXY_QUERY_CHARS
                && q.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(Some(q))
        }
        Some(_) => Err(refused(
            StatusCode::BAD_REQUEST,
            "plugin_frame_query_refused",
            "the query must be printable ASCII and short",
        )),
    }
}

/// What the Plugin answered a frame request, read within the cap.
struct FrameAnswer {
    status: StatusCode,
    content_type: Option<HeaderValue>,
    etag: Option<HeaderValue>,
    body: Vec<u8>,
}

/// GET `url` with `headers` and read the answer within
/// [`MAX_FRAME_RESPONSE_BYTES`].
async fn fetch(url: &str, headers: HeaderMap) -> Result<FrameAnswer, String> {
    let client = upstream_client()?;
    let mut resp = client
        .get(url)
        .headers(headers)
        .send()
        .await
        .map_err(|e| format!("the plugin could not be reached: {e}"))?;
    let too_large = || "the plugin's answer is larger than a frame passes on".to_string();
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_FRAME_RESPONSE_BYTES as u64)
    {
        return Err(too_large());
    }
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let kept = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok())
    };
    let content_type = kept("content-type");
    let etag = kept("etag");
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("reading the plugin's answer: {e}"))?
    {
        if body.len() + chunk.len() > MAX_FRAME_RESPONSE_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(FrameAnswer {
        status,
        content_type,
        etag,
        body,
    })
}

/// The Plugin's answer as a frame answer, if a frame passes it on: a 2xx
/// (200 or 304 for a static file) or a 4xx, with a body only of a listed
/// media type (`application/json` only, for `data`), and only its
/// `content-type` and `etag`.
fn passed_on(answer: FrameAnswer, data: bool) -> Result<Response, String> {
    let status_ok = if data {
        answer.status.is_success() || answer.status.is_client_error()
    } else {
        matches!(answer.status.as_u16(), 200 | 304) || answer.status.is_client_error()
    };
    if !status_ok {
        return Err(format!(
            "the plugin answered {}, which a frame does not pass on",
            answer.status.as_u16()
        ));
    }
    let typed = answer
        .content_type
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| passable_content_type(ct, data));
    if !answer.body.is_empty() && !typed {
        return Err("the plugin answered with a content type a frame does not pass on".into());
    }
    let mut resp = Response::new(Body::from(answer.body));
    *resp.status_mut() = answer.status;
    let h = resp.headers_mut();
    if typed {
        if let Some(ct) = answer.content_type {
            h.insert(header::CONTENT_TYPE, ct);
        }
    }
    if let Some(etag) = answer.etag.filter(|v| v.to_str().is_ok()) {
        h.insert(header::ETAG, etag);
    }
    Ok(resp)
}

/// Forward a frame request to `ui_path` (`ui/...`) of `installation_id`
/// with `headers` and a fresh request id, and pass the answer on (502 when
/// a frame does not pass it on).
async fn forward(
    st: &PluginState,
    installation_id: &str,
    ui_path: &str,
    query: Option<&str>,
    mut headers: HeaderMap,
    data: bool,
) -> Response {
    let request_id = uuid::Uuid::new_v4().to_string();
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        headers.insert("x-request-id", v);
    }
    let mut url = upstream_url(st, installation_id, ui_path);
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    match fetch(&url, headers).await.and_then(|a| passed_on(a, data)) {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(installation = %installation_id, %request_id, error = %e, "plugin frame: no answer passed on");
            // The cause names the plugin's address inside the cluster: it
            // stays in the log.
            refused(
                StatusCode::BAD_GATEWAY,
                "plugin_frame_unanswered",
                "the plugin could not be reached, or answered with something a frame does \
                 not pass on",
            )
        }
    }
}

/// A limit refusal: 429 with `Retry-After`.
fn rate_limited(why: &'static str) -> Response {
    let mut resp = refused(
        StatusCode::TOO_MANY_REQUESTS,
        "plugin_frame_rate_limited",
        why,
    );
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
    resp
}

/// The installation-wide limit of frame requests.
fn installation_limit(installation_id: &str) -> RequestLimit {
    RequestLimit::new(
        format!("frame-installation:{installation_id}"),
        FRAME_INSTALLATION_REQUESTS_PER_MINUTE,
        FRAME_INSTALLATION_CONCURRENT_REQUESTS,
        "the plugin's frames are at their request limit",
    )
}

/// A static file of `installation_id`'s `/ui/`: no credential, no context.
async fn static_file(
    st: &PluginState,
    installation_id: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    let Some(plugins) = st.plugins.as_deref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let installation = match plugins.installation_by_id(installation_id).await {
        Ok(Some(i)) if !i.manifest.ui.is_empty() => i,
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => return plugin_store_api_error(e).into_response(),
    };
    let shows_anywhere = UiExtensionPoint::ALL
        .into_iter()
        .map(|p| page_at(&installation, p))
        .find(|r| !matches!(r, Err(FrameUnavailable::NoPage)));
    match shows_anywhere {
        None => return StatusCode::NOT_FOUND.into_response(),
        Some(Err(why)) => return unavailable(why, &installation).into_response(),
        Some(Ok(_)) => {}
    }
    let _admission = match st
        .plugin_endpoint_limits
        .admit_all(&[installation_limit(installation_id)], Instant::now())
    {
        Ok(a) => a,
        Err(why) => return rate_limited(why),
    };
    let mut forwarded = HeaderMap::new();
    if let Some(v) = headers
        .get(header::IF_NONE_MATCH)
        .filter(|v| v.len() <= MAX_IF_NONE_MATCH_CHARS && v.to_str().is_ok())
    {
        forwarded.insert(header::IF_NONE_MATCH, v.clone());
    }
    forward(
        st,
        installation_id,
        &format!("ui{path}"),
        query,
        forwarded,
        false,
    )
    .await
}

/// A 401 for a data call whose token is missing or no longer good.
fn no_session() -> Response {
    refused(
        StatusCode::UNAUTHORIZED,
        "plugin_frame_session",
        "no live frame session for this plugin: the page mints a new one",
    )
}

/// The checks of a data call of the session whose token hashes to
/// `token_hash`, for `installation_id`: the session is live, the viewer's
/// login session is live and may still read the Run, the installation still
/// shows a page there. Made at most every [`crate::plugin::frame::FRAME_CHECK_TTL_MS`]
/// per session; each check slides the session's idle expiry.
async fn checked_session(
    st: &PluginState,
    installation_id: &str,
    token_hash: &str,
) -> Result<CheckedFrame, Response> {
    let now = st.clock.now().await.0;
    if let Some(checked) = st.frame_checks.fresh(token_hash, now) {
        if checked.session.installation_id == installation_id {
            return Ok(checked);
        }
        return Err(no_session());
    }
    let (Some(sessions), Some(plugins)) = (st.frame_sessions.as_deref(), st.plugins.as_deref())
    else {
        return Err(no_session());
    };
    let session = match sessions.frame_session(token_hash).await {
        Ok(Some(s)) if s.installation_id == installation_id && s.is_live(now) => s,
        Ok(_) => return Err(no_session()),
        Err(e) => return Err(plugin_store_api_error(e).into_response()),
    };
    let run = RunId(session.run_id.clone());
    let Some(scope) = run_scope(st.db.as_ref(), &run).await else {
        return Err(no_session());
    };
    match login_session_may(st, &session.browser_session, Action::Read, &scope).await {
        Ok(true) => {}
        Ok(false) => return Err(no_session()),
        Err(e) => return Err(e.into_response()),
    }
    let installation = match plugins.installation_by_id(installation_id).await {
        Ok(Some(i)) if i.org == session.org => i,
        Ok(_) => return Err(no_session()),
        Err(e) => return Err(plugin_store_api_error(e).into_response()),
    };
    if let Err(why) = page_at(&installation, session.point) {
        return Err(unavailable(why, &installation).into_response());
    }
    let context = match frame_context(st.db.as_ref(), &session, &installation.name).await {
        Ok(c) => c,
        Err(FrameContextError::Gone) => return Err(no_session()),
        Err(FrameContextError::Db(e)) => return Err(ApiError::from(e).into_response()),
        Err(FrameContextError::TooLarge) => {
            return Err(refused(
                StatusCode::BAD_GATEWAY,
                "plugin_frame_context_too_large",
                "this Run's frame context is larger than core sends, even without inputs",
            ))
        }
    };
    match sessions.touch_frame_session(token_hash, now).await {
        Ok(true) => {}
        Ok(false) => return Err(no_session()),
        Err(e) => return Err(plugin_store_api_error(e).into_response()),
    }
    let checked = CheckedFrame { session, context };
    st.frame_checks.keep(token_hash, now, checked.clone());
    Ok(checked)
}

/// A data call: `Authorization: Bearer <frame session token>` only,
/// forwarded to the Plugin's `/ui/api/...` with the Run's context.
async fn data_call(
    st: &PluginState,
    installation_id: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    let Some(token) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|t| !t.is_empty())
    else {
        return no_session();
    };
    let token_hash = frame_token_hash(token);
    let checked = match checked_session(st, installation_id, &token_hash).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let _admission = match st.plugin_endpoint_limits.admit_all(
        &[
            installation_limit(installation_id),
            RequestLimit::new(
                format!("frame-session:{token_hash}"),
                FRAME_SESSION_REQUESTS_PER_MINUTE,
                FRAME_SESSION_CONCURRENT_REQUESTS,
                "this frame is at its request limit",
            ),
        ],
        Instant::now(),
    ) {
        Ok(a) => a,
        Err(why) => return rate_limited(why),
    };
    let mut forwarded = HeaderMap::new();
    forwarded.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    match HeaderValue::from_str(&checked.context) {
        Ok(v) => {
            forwarded.insert(PLUGIN_FRAME_CONTEXT_HEADER, v);
        }
        Err(e) => return ApiError::Internal(e.to_string()).into_response(),
    }
    forward(
        st,
        installation_id,
        &format!("ui{path}"),
        query,
        forwarded,
        true,
    )
    .await
}

/// A frame request: a static file of the Plugin's `/ui/`, or, under
/// `api/`, a data call.
#[utoipa::path(
    get,
    path = "/v1/plugin-frames/{installation_id}/{path}",
    params(
        ("installation_id" = String, Path, description = "the installation's id"),
        ("path" = String, Path, description = "a file of the plugin's `/ui/`, or `api/...` for a data call")
    ),
    summary = "A plugin's framed page: its static files, and its data calls with a frame session's token",
    responses(
        (status = 200, description = "the plugin's answer, passed on"),
        (status = 304, description = "a static file the browser holds is unchanged"),
        (status = 400, description = "a path or query that cannot be read one way only"),
        (status = 401, description = "a data call without a live frame session for this installation"),
        (status = 403, description = "loaded as a page of its own (`Sec-Fetch-Dest: document`), not in a frame"),
        (status = 404, description = "no such installation, or it shows no page"),
        (status = 429, description = "the frame or the installation is at its request limit"),
        (status = 502, description = "the plugin could not be reached, or answered with something a frame does not pass on"),
        (status = 503, description = "the installation is killed or held by the plugin runtime")
    )
)]
pub(crate) async fn plugin_frame(
    State(st): State<PluginState>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let Some((installation_id, raw_path)) = frame_path(&uri) else {
        // No installation to build a CSP for; the frame can still read it.
        let mut resp = StatusCode::NOT_FOUND.into_response();
        resp.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    };
    let installation_id = installation_id.to_string();
    let (mut resp, caching) = serve_frame(&st, &installation_id, raw_path, &uri, &headers).await;
    let caching = if resp.status().is_success() || resp.status() == StatusCode::NOT_MODIFIED {
        caching
    } else {
        FrameCaching::NoStore
    };
    st.frame_origins
        .set_headers(resp.headers_mut(), &installation_id, caching);
    resp
}

/// [`plugin_frame`] before core's headers are set, with how long a browser
/// may keep the answer.
async fn serve_frame(
    st: &PluginState,
    installation_id: &str,
    raw_path: &str,
    uri: &Uri,
    headers: &HeaderMap,
) -> (Response, FrameCaching) {
    let refusal = |resp: Response| (resp, FrameCaching::NoStore);
    // Only ever inside a frame: a page of its own would run with the
    // frame's script in a window of the viewer's.
    if headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|d| d.eq_ignore_ascii_case("document"))
    {
        return refusal(refused(
            StatusCode::FORBIDDEN,
            "plugin_frame_not_framed",
            "a plugin's page loads only in its frame on a Run page",
        ));
    }
    let path = match scarab_plugin::canonical_forward_path(raw_path) {
        Ok(p) => p,
        Err(e) => {
            return refusal(refused(
                StatusCode::BAD_REQUEST,
                "plugin_frame_path_refused",
                e.to_string(),
            ))
        }
    };
    let query = match passable_query(uri) {
        Ok(q) => q,
        Err(resp) => return refusal(resp),
    };
    if is_data_path(&path) {
        (
            data_call(st, installation_id, &path, query, headers).await,
            FrameCaching::NoStore,
        )
    } else if names_data_path(&path) {
        // `/Api/...` or `/api;x/...` goes out with no token, and a plugin
        // server that routes without case or strips `;` parameters would
        // take it for a data call.
        refusal(refused(
            StatusCode::BAD_REQUEST,
            "plugin_frame_path_refused",
            "a data call's path starts with `api/`, exactly",
        ))
    } else {
        (
            static_file(st, installation_id, &path, query, headers).await,
            FrameCaching::Revalidate,
        )
    }
}

/// Is canonical `path` a data call's: `/api` or under `/api/`?
fn is_data_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// Could a plugin server read canonical `path` as a data call's: its first
/// segment, cut at a `;` parameter, is `api` in any case?
fn names_data_path(path: &str) -> bool {
    path.trim_start_matches('/')
        .split('/')
        .next()
        .and_then(|first| first.split(';').next())
        .is_some_and(|first| first.eq_ignore_ascii_case("api"))
}

/// The browser's CORS preflight for a frame's data call: any origin, the
/// `Authorization` header, GET only, never credentials.
#[utoipa::path(
    options,
    path = "/v1/plugin-frames/{installation_id}/{path}",
    params(
        ("installation_id" = String, Path, description = "the installation's id"),
        ("path" = String, Path, description = "the path the data call will ask for")
    ),
    summary = "The CORS preflight of a plugin frame's data call",
    responses((status = 204, description = "what a frame's data call may send"))
)]
pub(crate) async fn plugin_frame_preflight() -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("authorization"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET"),
    );
    h.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installation_and_raw_path_come_from_the_uri() {
        let uri: Uri = "/v1/plugin-frames/0000000001/api/%64ata?x=1"
            .parse()
            .unwrap();
        assert_eq!(frame_path(&uri), Some(("0000000001", "/api/%64ata")));
        let uri: Uri = "/v1/plugin-frames/0000000001".parse().unwrap();
        assert_eq!(frame_path(&uri), None);
        let uri: Uri = "/v1/plugin-frames/NOT-AN-ID/step.html".parse().unwrap();
        assert_eq!(frame_path(&uri), None);
    }

    #[test]
    fn only_an_exact_api_prefix_is_a_data_call_and_a_near_one_is_neither() {
        assert!(is_data_path("/api/data"));
        assert!(is_data_path("/api"));
        assert!(!is_data_path("/apis/x"));
        for near in ["/Api/data", "/API", "/api;x/data", "/aPi;v=1"] {
            assert!(!is_data_path(near) && names_data_path(near), "{near}");
        }
        assert!(!names_data_path("/apis/x"));
        assert!(!names_data_path("/step.html"));
    }
}
