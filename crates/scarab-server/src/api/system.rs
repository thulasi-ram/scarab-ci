//! What the server says about itself: health and readiness probes,
//! metrics, the OIDC discovery documents, and the About page.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::auth::authenticate;
use crate::base::error::ApiError;
use crate::state::AppState;

/// The git commit the server binary was built from, when the build recorded
/// one: image.yml passes `SCARAB_GIT_SHA` to the image build. A local build
/// has none.
const BUILD_COMMIT: Option<&str> = option_env!("SCARAB_GIT_SHA");

/// The server's version and how this deployment runs, for the web UI's About
/// page. Names what is configured, never a secret or a URL with credentials.
#[derive(Debug, Serialize, ToSchema)]
pub struct AboutDto {
    /// The server's version, e.g. `0.3.2`.
    pub version: String,
    /// The git commit the server was built from. `None` for a build that did
    /// not record one (a local build).
    pub commit: Option<String>,
    /// When this server process started, in unix milliseconds.
    pub started_at: i64,
    /// Which part of Scarab this process runs: `converged` (all of it), `api`,
    /// `scheduler` or `executor`.
    pub role: Option<String>,
    /// Where steps run: `k8s` (one Pod per step) or `local` (host processes).
    pub executor: Option<String>,
    /// People sign in through an OAuth/OIDC provider.
    pub login: bool,
    /// The server runs a GitHub App (`SCARAB_GITHUB_APP_ID` is set).
    pub github_app: bool,
    /// The plugin system is on.
    pub plugins: bool,
}

/// **This server's version and how it runs**: the web UI's About page. Any
/// signed-in caller may read it.
#[utoipa::path(
    get,
    path = "/v1/about",
    summary = "The server's version, build commit and how this deployment runs",
    responses(
        (status = 200, body = AboutDto),
        (status = 401, description = "not signed in")
    )
)]
pub(crate) async fn about(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AboutDto>, ApiError> {
    authenticate(&st, &headers, Action::Read).await?;
    let github_app = match st.forge_adapters.as_ref() {
        Some(adapters) => !matches!(adapters.github_app().await, Ok(None)),
        None => false,
    };
    let facts = &st.server_facts;
    Ok(Json(AboutDto {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit: BUILD_COMMIT.filter(|c| !c.is_empty()).map(str::to_string),
        started_at: facts.started_at,
        role: facts.role.clone(),
        executor: facts.executor.clone(),
        login: st.auth.is_some(),
        github_app,
        plugins: st.plugins.is_some(),
    }))
}

/// The JWKS a cloud fetches to verify Scarab-issued OIDC tokens (ADR-0015).
#[utoipa::path(get, path = "/.well-known/jwks.json", summary = "OIDC issuer JWKS", responses((status = 200, description = "the signing keys"), (status = 404, description = "issuer disabled")))]
pub(crate) async fn jwks(State(st): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let issuer = st.oidc.as_ref().ok_or(ApiError::NotFound)?;
    Ok(Json(issuer.jwks()))
}

/// The OIDC discovery document.
#[utoipa::path(get, path = "/.well-known/openid-configuration", summary = "OIDC discovery", responses((status = 200, description = "the discovery document"), (status = 404, description = "issuer disabled")))]
pub(crate) async fn openid_configuration(
    State(st): State<AppState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let issuer = st.oidc.as_ref().ok_or(ApiError::NotFound)?;
    Ok(Json(issuer.discovery()))
}

/// `GET /metrics` (ADR-0053): Prometheus text exposition of the key gauges —
/// runs by status and outbox backlog, read live from the durable store on
/// each scrape (pull-model, always consistent, no in-process drift) — plus the
/// process-lifetime counters from [`crate::metrics`] for failures the store
/// cannot distinguish after the fact.
#[utoipa::path(get, path = "/metrics", summary = "Prometheus gauges", responses((status = 200, description = "Prometheus text exposition")))]
pub(crate) async fn metrics(State(st): State<AppState>) -> Result<Response, ApiError> {
    let mut out = String::new();
    out.push_str(
        "# HELP scarab_runs Current run count by status.
# TYPE scarab_runs gauge
",
    );
    for (status, n) in st.db.run_status_counts().await? {
        out.push_str(&format!(
            "scarab_runs{{status=\"{status}\"}} {n}
"
        ));
    }
    out.push_str(
        "# HELP scarab_outbox_depth Undispatched outbox messages.
# TYPE scarab_outbox_depth gauge
",
    );
    out.push_str(&format!(
        "scarab_outbox_depth {}
",
        st.db.outbox_depth().await?
    ));
    // Process-lifetime counters for failures that leave no distinguishing state
    // in the store — a rejected commit-status post looks like an untried one
    // (ba921db). See `crate::metrics`.
    crate::base::metrics::render(&mut out);
    let mut resp = out.into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    Ok(resp)
}

/// `GET /readyz` (ADR-0053): readiness = can this replica actually serve —
/// DB and object store reachable. Distinct from `/healthz` (liveness =
/// process up): a server with a dead DB must leave rotation, not restart.
#[utoipa::path(get, path = "/readyz", summary = "Readiness: DB + object store reachable", responses((status = 200, description = "ready"), (status = 503, description = "a dependency is unreachable")))]
pub(crate) async fn readyz(State(st): State<AppState>) -> Response {
    if let Err(e) = st.db.run_status_counts().await {
        return (StatusCode::SERVICE_UNAVAILABLE, format!("db: {e}")).into_response();
    }
    if let Some(store) = &st.artifact_store {
        // NotFound = reachable; only a backend error is unready.
        if let Err(scarab_storage::StorageError::Backend(e)) = store.get("readyz/probe").await {
            return (StatusCode::SERVICE_UNAVAILABLE, format!("store: {e}")).into_response();
        }
    }
    "ready".into_response()
}

#[utoipa::path(get, path = "/healthz", summary = "Liveness: process up", responses((status = 200, description = "alive")))]
pub(crate) async fn healthz() -> &'static str {
    "ok"
}

/// `GET /livez` (git-bug afa9f07): `/healthz`, and also 503 when this
/// replica's converged driver has made no progress for its stalled-after
/// limit (`SCARAB_DRIVER_STALLED_AFTER_SECS`, default 90 seconds), whether
/// or not it holds the scheduler lease. Runs then wait with nothing logged,
/// or a replica waiting to take over could not, and a restart is what
/// clears it, so the chart's liveness probe asks here. No database call: a
/// database that answers with errors does not fail it.
#[utoipa::path(get, path = "/livez", summary = "Liveness: process up and its scheduler driver not stalled", responses((status = 200, description = "alive"), (status = 503, description = "this replica's scheduler driver has made no progress for its stalled-after limit (default 90 seconds)")))]
pub(crate) async fn livez(State(st): State<AppState>) -> Response {
    if let Some(driver) = &st.driver_health {
        if let Some(why) = driver.stalled(driver.stalled_after()) {
            tracing::warn!(why = %why, "/livez: the scheduler driver is stalled");
            return (StatusCode::SERVICE_UNAVAILABLE, why).into_response();
        }
    }
    (StatusCode::OK, "ok").into_response()
}
