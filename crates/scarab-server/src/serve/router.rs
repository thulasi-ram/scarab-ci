//! The main API router: the route list under the step-up guard, the
//! request-id middleware, and the embedded web UI as the fallback.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use uuid::Uuid;

use crate::auth::access_log::RequestId;
use crate::serve::nul_text::refuse_nul;
use crate::serve::routes;
use crate::serve::routes::route_table;
use crate::state::AppState;
use crate::step_up;

/// Request-id middleware (ADR-0053): every response carries `x-request-id`
/// (honoring an inbound one), and a tracing span correlates the logs.
pub async fn request_id_middleware(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    req.extensions_mut().insert(RequestId(id.clone()));
    let span = tracing::info_span!("request", request_id = %id, method = %req.method(), path = %req.uri().path());
    // Entered on each poll only, not through a `span.enter()` guard held
    // across the await. A held guard keeps the span on the worker thread's
    // span stack while the request waits; the request can finish on another
    // worker, and the next span made on the first worker then takes the
    // closed span as its parent, which panics in tracing-subscriber's
    // registry ("tried to clone a span that already closed").
    let mut resp = tracing::Instrument::instrument(next.run(req), span).await;
    if let Ok(v) = axum::http::HeaderValue::from_str(&id) {
        resp.headers_mut().insert("x-request-id", v);
    }
    resp
}

/// Build the HTTP router bound to `state`.
pub fn router(state: AppState) -> Router {
    // One framed Plugin UI handle for every request: its check cache and
    // limits are shared. The server binary seals it at boot, where a bad
    // origin refuses to start.
    let state = match state.plugin_frames {
        Some(_) => state,
        None => state
            .seal_plugin_frames()
            .unwrap_or_else(|e| panic!("plugin frames: {e}")),
    };
    router_inner(state)
}

fn router_inner(state: AppState) -> Router {
    // The single route list lives in `routes.rs`, each route registered with
    // its ADR-0073 classification.
    routes::Routes::main_router()
        // ADR-0073: the step-up guard runs on every matched route, deciding
        // from the route's registered classification.
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            |State(st): State<AppState>,
             req: axum::extract::Request,
             next: axum::middleware::Next| {
                crate::api::step_up::guard::guard(route_table(), st, req, next)
            },
        ))
        // Outside the guard: a NUL asks for no passkey, and is in no
        // confirmation request.
        .route_layer(axum::middleware::from_fn(
            |req: axum::extract::Request, next: axum::middleware::Next| {
                refuse_nul(route_table(), req, next)
            },
        ))
        // The embedded web UI (ADR-0054): a GET or HEAD no API route claimed
        // falls through here — a real file from dist/, else index.html (SPA
        // client routing). Under `/v1`, `/webhooks` and `/.well-known`, and
        // for any other method, it answers a JSON 404 instead ([`serve_ui`]).
        // Same-origin by construction: no CORS anywhere.
        .fallback(serve_ui)
        // A confirmed step-up request replays through this same router.
        .layer(Extension(step_up::requests::ReplayRouter::new({
            let state = state.clone();
            move || router_inner(state.clone())
        })))
        // Request-id correlation on every route (ADR-0053).
        .layer(axum::middleware::from_fn(request_id_middleware))
        .with_state(state)
}

/// Serve the SPA (ADR-0054): a request for a real file under the dist dir
/// gets it; anything else (a client-side route like `/acme/web/runs/…`) gets
/// index.html. Path traversal is rejected by segment sanitization. With no
/// UI dir configured (dev API-only), non-API paths are plain 404s. A path
/// under an API prefix, or a method other than GET or HEAD, is a JSON 404
/// ([`no_api_route`]) whether or not a UI is configured.
///
/// Every answer forbids framing (`frame-ancestors 'none'`, `X-Frame-Options:
/// DENY`): the step-up confirm page is a human's last look at what a token
/// asked to run, and a framed one could be click-jacked (ADR-0073 §6). The
/// web UI itself frames Plugin pages only (`frame-src`).
async fn serve_ui(
    State(st): State<AppState>,
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> Response {
    let mut resp = if is_api_path(uri.path())
        || !matches!(method, axum::http::Method::GET | axum::http::Method::HEAD)
    {
        no_api_route(&method, &uri)
    } else {
        serve_ui_file(&st, &uri).await
    };
    // The web UI embeds Plugin frames, and nothing else: without
    // `frame-src`, a frame's script could navigate its own frame to any
    // site.
    let csp = format!(
        "frame-ancestors 'none'; frame-src {}",
        st.plugin_frames().origins().frame_src()
    );
    let headers = resp.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_SECURITY_POLICY,
        axum::http::HeaderValue::from_str(&csp).unwrap_or_else(|_| {
            axum::http::HeaderValue::from_static("frame-ancestors 'none'; frame-src 'none'")
        }),
    );
    headers.insert(
        axum::http::header::X_FRAME_OPTIONS,
        axum::http::HeaderValue::from_static("DENY"),
    );
    resp
}

/// Is `path` under a prefix only the API answers (`/v1`, `/webhooks`,
/// `/.well-known`)? No web UI route lives there, so the fallback must not
/// answer it with index.html.
fn is_api_path(path: &str) -> bool {
    ["/v1", "/webhooks", "/.well-known"]
        .iter()
        .any(|p| path == *p || path.starts_with(&format!("{p}/")))
}

/// The answer for a request no route matched under an API prefix, or with
/// a method other than GET or HEAD: a JSON 404, never the web UI. The web
/// UI's 200 used to answer these, so a client that sent a Step id with a
/// raw `/` in its URL (`/v1/runs/r/steps/amd64/image/results`) was told it
/// succeeded: the results sidecar logged "results posted" and nothing was
/// stored.
fn no_api_route(method: &axum::http::Method, uri: &axum::http::Uri) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({
            "code": "not_found",
            "message": format!(
                "no API route for {method} {}: name a step by its key, and \
                 percent-encode (`%2F`) a path segment that holds `/`",
                uri.path()
            ),
        })),
    )
        .into_response()
}

async fn serve_ui_file(st: &AppState, uri: &axum::http::Uri) -> Response {
    let Some(dir) = &st.ui_dir else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let rel = uri.path().trim_start_matches('/');
    let mut path = dir.clone();
    // Segment-wise join: never let `..` (or an absolute segment) escape dist.
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            continue;
        }
        path.push(seg);
    }
    let file = if path.is_file() {
        path
    } else {
        dir.join("index.html")
    };
    match tokio::fs::read(&file).await {
        Ok(bytes) => {
            let mime = match file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
            {
                "html" => "text/html; charset=utf-8",
                "js" => "application/javascript",
                "css" => "text/css",
                "svg" => "image/svg+xml",
                "png" => "image/png",
                "ico" => "image/x-icon",
                "json" => "application/json",
                "woff2" => "font/woff2",
                _ => "application/octet-stream",
            };
            let mut resp = bytes.into_response();
            resp.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static(mime),
            );
            resp
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
