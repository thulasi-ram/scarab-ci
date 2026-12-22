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
//! of the request but `If-None-Match`. Each mints its own request id. Their
//! refusals name no installation and no installation state: anyone can call
//! them. A static file has one refusal for every reason the installation
//! serves none (no such id, no page, killed, held, the plugin not reached):
//! 404, with the reason in the server log only.

use std::collections::BTreeMap;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_engine::{RunId, StepId};
use scarab_identity::Action;
use scarab_plugin::{
    PluginFrameSession, PluginInstallation, StoredInstallation, UiExtensionPoint,
    UiPageUnavailable, UiPath, DEFAULT_CONNECTION, FRAME_SESSION_IDLE_MS,
    FRAME_SESSION_MAX_LIFETIME_MS, MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION,
    PLUGIN_FRAME_CONTEXT_HEADER,
};

use crate::api::plugin::endpoint::refused;
use crate::auth::{authenticate, login_session_may};
use crate::base::error::ApiError;
use crate::base::run_facts::run_scope;
use crate::plugin::frame::{
    frame_context, frame_shows, passable_content_type, FrameCaching, FrameContextError,
    RunPluginGates, SessionRefusal, StaticRefusal, MAX_FRAME_RESPONSE_BYTES, PLUGIN_FRAMES_PATH,
};
use crate::plugin::state::PluginState;
use crate::plugin::store::plugin_store_api_error;
use crate::plugin::upstream::UpstreamAnswer;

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
    /// The installation's bound link slots: slot name to base URL
    /// (`https://host[:port][/prefix]`). The frame asks the page to open a
    /// slot and a path; the page opens the base URL with the path, for
    /// these slots only. A slot no admin bound is not here. A slot bound
    /// per connection is here on a `step_panel`, with the
    /// base URL of the connection its gate chose, and only when that one is
    /// bound; never on a `run_panel`.
    pub links: BTreeMap<String, String>,
    /// For a `run_panel`: each link slot bound per connection, by the
    /// connections the installation's gates in this Run chose, to that
    /// connection's base URL. The panel names the connection when it asks
    /// to open one. Absent for a `step_panel`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub connection_links: BTreeMap<String, BTreeMap<String, String>>,
}

/// What a frame's page may link to ([`MintPluginFrameResponse::links`] and
/// [`MintPluginFrameResponse::connection_links`]).
#[derive(Default)]
struct FrameLinks {
    links: BTreeMap<String, String>,
    connection_links: BTreeMap<String, BTreeMap<String, String>>,
}

/// Whose chosen connections a frame's links follow: its gate's, for a
/// `step_panel`; every gate's the installation releases in the Run, for a
/// `run_panel`. Each is the gate's stored choice (`step_runs.gate_connections`,
/// `None` for NULL), never anything the mint request says.
enum Panel<'a> {
    Step(Option<&'a BTreeMap<String, String>>),
    Run(Vec<Option<&'a BTreeMap<String, String>>>),
}

/// Why an installation shows no frame, as the mint answers it: to a signed-in
/// viewer of the Run, by name, and `plugin_held` apart from `plugin_killed`.
fn unavailable(why: UiPageUnavailable, installation: &PluginInstallation) -> ApiError {
    let name = &installation.name;
    match why {
        UiPageUnavailable::NoPage => ApiError::NotFoundWith(format!(
            "plugin installation `{name}` shows no page at that place"
        )),
        UiPageUnavailable::Killed => ApiError::Coded {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "plugin_killed",
            message: format!("plugin installation `{name}` is killed"),
        },
        UiPageUnavailable::Held => ApiError::Coded {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: "plugin_held",
            message: format!("plugin installation `{name}` is held by the plugin runtime"),
        },
    }
}

/// Why an installation shows no frame, as a data call, which holds a
/// session, gets it: one body whatever the cause, with no name and no
/// state. A killed or held installation is a 503, one with no page there a
/// 404.
fn frame_unavailable(why: UiPageUnavailable) -> Response {
    let status = match why {
        UiPageUnavailable::Killed | UiPageUnavailable::Held => StatusCode::SERVICE_UNAVAILABLE,
        UiPageUnavailable::NoPage => StatusCode::NOT_FOUND,
    };
    refused(
        status,
        "plugin_frame_unavailable",
        "no plugin page is served here now",
    )
}

/// The answer to a static file request an installation does not serve, as
/// anyone gets it: 404 with the body of [`frame_unavailable`], whatever the
/// reason.
fn static_not_found() -> Response {
    refused(
        StatusCode::NOT_FOUND,
        "plugin_frame_unavailable",
        "no plugin page is served here now",
    )
}

/// [`static_not_found`] for installation `installation_id`, which exists:
/// `reason` goes to the server log only.
fn no_static_file(installation_id: &str, reason: &str) -> Response {
    tracing::info!(installation = %installation_id, reason, "plugin frame: no static file served");
    static_not_found()
}

/// The base URL of each link slot of `installation` an admin bound, for
/// `panel`. Only slots its manifest declares now: a bind that raced an
/// upgrade dropping its slot is left out. A slot bound once opens its
/// binding (`default`); a slot bound per connection opens the binding of
/// the connection the gate chose, and none when that one is not bound
/// (never another connection's).
async fn frame_links(
    st: &PluginState,
    installation: &PluginInstallation,
    panel: &Panel<'_>,
) -> Result<FrameLinks, ApiError> {
    let Some(plugins) = st.plugins.as_deref() else {
        return Ok(FrameLinks::default());
    };
    let bound: BTreeMap<(String, String), String> = plugins
        .link_bindings(&installation.id)
        .await
        .map_err(plugin_store_api_error)?
        .into_iter()
        .map(|b| ((b.slot, b.connection), b.base_url))
        .collect();
    let url = |slot: &str, connection: &str| {
        bound
            .get(&(slot.to_string(), connection.to_string()))
            .cloned()
    };
    let mut out = FrameLinks::default();
    for (slot, def) in &installation.manifest.links {
        match (panel, def.per_connection_of.is_some()) {
            (Panel::Step(chosen), _) => {
                if let Some(u) = url(slot, def.connection_for(*chosen)) {
                    out.links.insert(slot.clone(), u);
                }
            }
            (Panel::Run(_), false) => {
                if let Some(u) = url(slot, DEFAULT_CONNECTION) {
                    out.links.insert(slot.clone(), u);
                }
            }
            (Panel::Run(gates), true) => {
                let by_connection: BTreeMap<String, String> = gates
                    .iter()
                    .map(|chosen| def.connection_for(*chosen))
                    .filter_map(|c| Some((c.to_string(), url(slot, c)?)))
                    .collect();
                if !by_connection.is_empty() {
                    out.connection_links.insert(slot.clone(), by_connection);
                }
            }
        }
    }
    Ok(out)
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
        (status = 404, description = "no such Run, no such installation in the Run's org, no page at that place, no gate of this Run the installation releases there, or frames cannot be minted on this server"),
        (status = 429, description = "the viewer's login session holds as many live frame sessions of this installation as it may (`plugin_frame_sessions_full`)"),
        (status = 503, description = "the installation is killed (`plugin_killed`) or held by the plugin runtime (`plugin_held`)")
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
    let (Some(plugins), true) = (st.plugins.as_deref(), st.frames.mintable()) else {
        return Err(ApiError::NotFound);
    };
    // The org first: another org's installation is not found, readable or not.
    let installation = match plugins
        .stored_installation_by_id(&body.installation_id)
        .await
        .map_err(plugin_store_api_error)?
    {
        Some(StoredInstallation::Readable(i)) if &i.org == org => *i,
        Some(StoredInstallation::Unreadable(u)) if &u.org == org => {
            return Err(plugin_store_api_error(u.into()))
        }
        _ => return Err(ApiError::NotFound),
    };
    let page = installation
        .ui_page(point)
        .map_err(|why| unavailable(why, &installation))?;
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
    let panel = match &step {
        Some(step) => Panel::Step(gates.chosen(step)),
        None => Panel::Run(
            gates
                .released_by(&installation.name)
                .iter()
                .map(|g| gates.chosen(&g.step))
                .collect(),
        ),
    };
    let links = frame_links(&st, &installation, &panel).await?;
    let now = st.clock.now().await.0;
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
    let Some(token) = st
        .frames
        .mint(&frame_session)
        .await
        .map_err(plugin_store_api_error)?
    else {
        return Err(ApiError::Coded {
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "plugin_frame_sessions_full",
            message: format!(
                "this sign-in holds {MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION} live frame \
                 sessions of this plugin; one ends 10 minutes after its last use"
            ),
        });
    };
    Ok(Json(MintPluginFrameResponse {
        frame_url: st.frames.origins().page_url(&installation.id, &page.entry),
        token,
        expires_at: (now + FRAME_SESSION_IDLE_MS).min(frame_session.expires_at),
        links: links.links,
        connection_links: links.connection_links,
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

/// The Plugin's answer as a frame answer, if a frame passes it on: a 2xx
/// (200 or 304 for a static file) or a 4xx, with a body only of a listed
/// media type (`application/json` only, for `data`), and only its
/// `content-type` and `etag`. A 4xx whose body a frame does not pass on
/// goes with a fixed `text/plain` body instead.
fn passed_on(answer: UpstreamAnswer, data: bool) -> Result<Response, String> {
    let status = answer.status();
    let status_ok = if data {
        status.is_success() || status.is_client_error()
    } else {
        matches!(status.as_u16(), 200 | 304) || status.is_client_error()
    };
    if !status_ok {
        return Err(format!(
            "the plugin answered {}, which a frame does not pass on",
            status.as_u16()
        ));
    }
    let content_type = answer.header("content-type");
    let typed = content_type
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| passable_content_type(ct, data));
    let etag = answer.header("etag").filter(|v| v.to_str().is_ok());
    let body = answer.into_body();
    if !body.is_empty() && !typed {
        if !status.is_client_error() {
            return Err("the plugin answered with a content type a frame does not pass on".into());
        }
        let mut resp = Response::new(Body::from(format!(
            "the plugin answered {}",
            status.as_u16()
        )));
        *resp.status_mut() = status;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        return Ok(resp);
    }
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    if let Some(ct) = content_type.filter(|_| typed) {
        h.insert(header::CONTENT_TYPE, ct);
    }
    if let Some(etag) = etag {
        h.insert(header::ETAG, etag);
    }
    Ok(resp)
}

/// Why a forwarded frame request has no answer to pass on. The cause names
/// the plugin's address inside the cluster: it is logged, never answered.
enum Unanswered {
    /// The plugin was not reached, or gave no whole answer.
    NotReached,
    /// The plugin answered with something a frame does not pass on.
    NotPassedOn,
}

/// The data call's answer when the plugin's is not passed on: 502.
fn unanswered() -> Response {
    refused(
        StatusCode::BAD_GATEWAY,
        "plugin_frame_unanswered",
        "the plugin could not be reached, or answered with something a frame does not pass on",
    )
}

/// Forward a frame request to `ui_path` (`ui/...`) of `installation_id`
/// with `headers` and a fresh request id, and the answer to pass on.
async fn forward(
    st: &PluginState,
    installation_id: &str,
    ui_path: &str,
    query: Option<&str>,
    mut headers: HeaderMap,
    data: bool,
) -> Result<Response, Unanswered> {
    let request_id = uuid::Uuid::new_v4().to_string();
    if let Ok(v) = HeaderValue::from_str(&request_id) {
        headers.insert("x-request-id", v);
    }
    let path_and_query = match query {
        Some(q) => format!("{ui_path}?{q}"),
        None => ui_path.to_string(),
    };
    let answer = st
        .upstream
        .call(
            Method::GET,
            installation_id,
            &path_and_query,
            headers,
            None,
            MAX_FRAME_RESPONSE_BYTES,
        )
        .await;
    let (error, why) = match answer {
        Err(e) => (e, Unanswered::NotReached),
        Ok(a) => match passed_on(a, data) {
            Ok(resp) => return Ok(resp),
            Err(e) => (e, Unanswered::NotPassedOn),
        },
    };
    tracing::warn!(installation = %installation_id, %request_id, %error, "plugin frame: no answer passed on");
    Err(why)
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

/// Does installation `installation_id` serve its static files now? `Err`
/// is the answer when it does not: one 404 whatever the reason.
async fn serves_static_files(st: &PluginState, installation_id: &str) -> Result<(), Response> {
    // Plugins off, or an id that names nothing: not logged, since anyone
    // can ask for any id.
    let Some(plugins) = st.plugins.as_deref() else {
        return Err(static_not_found());
    };
    let installation = match plugins.installation_by_id(installation_id).await {
        Ok(Some(i)) if !i.manifest.ui.is_empty() => i,
        Ok(Some(_)) => return Err(no_static_file(installation_id, "the plugin has no pages")),
        Ok(None) => return Err(static_not_found()),
        Err(e) if e.unreadable().is_some() => {
            return Err(no_static_file(
                installation_id,
                "this server cannot read the installation",
            ))
        }
        Err(e) => return Err(plugin_store_api_error(e).into_response()),
    };
    let shows_anywhere = UiExtensionPoint::ALL
        .into_iter()
        .map(|p| installation.ui_page(p))
        .find(|r| !matches!(r, Err(UiPageUnavailable::NoPage)));
    match shows_anywhere {
        None => Err(no_static_file(installation_id, "the plugin shows no page")),
        Some(Err(UiPageUnavailable::Killed)) => Err(no_static_file(
            installation_id,
            "the installation is killed",
        )),
        Some(Err(UiPageUnavailable::Held)) => Err(no_static_file(
            installation_id,
            "the plugin runtime holds the installation",
        )),
        Some(Err(UiPageUnavailable::NoPage)) | Some(Ok(_)) => Ok(()),
    }
}

/// A static file of `installation_id`'s `/ui/`: no credential, no context.
/// Counted against the client `address` before the installation is read,
/// then against the address and the installation once it is read
/// ([`crate::plugin::frame::Frames::admit_static_file`]). Every reason the
/// installation serves none is one 404 ([`no_static_file`]); an answer of
/// the plugin's a frame does not pass on is a 502.
async fn static_file(
    st: &PluginState,
    address: &str,
    installation_id: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    let admitted = st
        .frames
        .admit_static_file(address, installation_id, || {
            serves_static_files(st, installation_id)
        })
        .await;
    let _admitted = match admitted {
        Ok(a) => a,
        Err(StaticRefusal::Limited(why)) => return rate_limited(why),
        Err(StaticRefusal::NotServed(resp)) => return resp,
    };
    let mut forwarded = HeaderMap::new();
    if let Some(v) = headers
        .get(header::IF_NONE_MATCH)
        .filter(|v| v.len() <= MAX_IF_NONE_MATCH_CHARS && v.to_str().is_ok())
    {
        forwarded.insert(header::IF_NONE_MATCH, v.clone());
    }
    match forward(
        st,
        installation_id,
        &format!("ui{path}"),
        query,
        forwarded,
        false,
    )
    .await
    {
        Ok(resp) => resp,
        Err(Unanswered::NotReached) => {
            no_static_file(installation_id, "the plugin could not be reached")
        }
        Err(Unanswered::NotPassedOn) => unanswered(),
    }
}

/// A 401 for a data call whose token is missing or no longer good.
fn no_session() -> Response {
    refused(
        StatusCode::UNAUTHORIZED,
        "plugin_frame_session",
        "no live frame session for this plugin: the page mints a new one",
    )
}

/// What must still hold for a data call of `session` to `installation_id`,
/// besides the session itself: the viewer's login session is live and may
/// still read the Run, and the installation still shows a page there. The
/// context to send when it does.
async fn session_still_stands(
    st: &PluginState,
    installation_id: &str,
    session: PluginFrameSession,
) -> Result<String, Response> {
    let Some(plugins) = st.plugins.as_deref() else {
        return Err(no_session());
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
    if let Err(why) = installation.ui_page(session.point) {
        return Err(frame_unavailable(why));
    }
    match frame_context(st.db.as_ref(), &session, &installation).await {
        Ok(c) => Ok(c),
        Err(FrameContextError::Gone) => Err(no_session()),
        Err(FrameContextError::Db(e)) => Err(ApiError::from(e).into_response()),
        Err(FrameContextError::TooLarge) => Err(refused(
            StatusCode::BAD_GATEWAY,
            "plugin_frame_context_too_large",
            "this Run's frame context is larger than core sends, even without inputs",
        )),
    }
}

/// A data call: `Authorization: Bearer <frame session token>` only,
/// forwarded to the Plugin's `/ui/api/...` with the Run's context. Counted
/// against its session and installation, or against the client `address`
/// when it has no session ([`crate::plugin::frame::Frames::admit_data_call`]).
async fn data_call(
    st: &PluginState,
    address: &str,
    installation_id: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let now = st.clock.now().await.0;
    let admitted = match st
        .frames
        .admit_data_call(bearer, address, installation_id, now, |session| {
            session_still_stands(st, installation_id, session)
        })
        .await
    {
        Ok(c) => c,
        Err(SessionRefusal::NoSession) => return no_session(),
        Err(SessionRefusal::Limited(why)) => return rate_limited(why),
        Err(SessionRefusal::Store(e)) => return plugin_store_api_error(e).into_response(),
        Err(SessionRefusal::Check(resp)) => return resp,
    };
    let mut forwarded = HeaderMap::new();
    forwarded.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    match HeaderValue::from_str(admitted.context()) {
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
    .unwrap_or_else(|_| unanswered())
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
        (status = 404, description = "a static file: no such installation, no page, the installation is killed or held, or the plugin could not be reached, all with the same answer; a data call: the installation shows no page there"),
        (status = 429, description = "the client address, the frame or the installation is at its request limit"),
        (status = 502, description = "the plugin answered with something a frame does not pass on; for a data call, also: the plugin could not be reached"),
        (status = 503, description = "a data call: the installation is killed or held by the plugin runtime")
    )
)]
pub(crate) async fn plugin_frame(
    State(st): State<PluginState>,
    extensions: Extensions,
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
    let address = st.client_addresses.of(&headers, &extensions);
    let (mut resp, caching) =
        serve_frame(&st, &address, &installation_id, raw_path, &uri, &headers).await;
    let caching = if resp.status().is_success() || resp.status() == StatusCode::NOT_MODIFIED {
        caching
    } else {
        FrameCaching::NoStore
    };
    st.frames
        .origins()
        .set_headers(resp.headers_mut(), &installation_id, caching);
    resp
}

/// [`plugin_frame`] before core's headers are set, with how long a browser
/// may keep the answer.
async fn serve_frame(
    st: &PluginState,
    address: &str,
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
    // A path that reads two ways, or one a plugin server could take for a
    // data call though it is not exactly one (`/Api/...`, `/api./...`),
    // is refused: it would go out with no token.
    let path = match scarab_plugin::read_ui_path(raw_path) {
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
    match path {
        UiPath::Data(path) => (
            data_call(st, address, installation_id, &path, query, headers).await,
            FrameCaching::NoStore,
        ),
        UiPath::File(path) => (
            static_file(st, address, installation_id, &path, query, headers).await,
            FrameCaching::Revalidate,
        ),
    }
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
}
