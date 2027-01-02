//! `/metrics` on a port of its own (`SCARAB_METRICS_ADDR`), for a server whose
//! API port is open to people who should not read it. The API port then answers
//! 404 for it.

use axum::extract::{Request, State};
use axum::http::Method;
use axum::response::{IntoResponse, Response};
use axum::Router;

use crate::api::system::exposition;
use crate::base::error::ApiError;
use crate::state::AppState;

/// What that port answers: `/metrics`, and 404 for everything else. It asks for
/// no credential, as `/metrics` never did, so nothing else may be added here.
///
/// A fallback and no route: the API's routes are listed in `serve/routes.rs`,
/// each with its step-up classification, and this is none of them.
pub fn metrics_router(state: AppState) -> Router {
    Router::new().fallback(answer).with_state(state)
}

async fn answer(State(st): State<AppState>, req: Request) -> Response {
    let reads = matches!(*req.method(), Method::GET | Method::HEAD);
    if !reads || req.uri().path() != "/metrics" {
        return ApiError::NotFound.into_response();
    }
    exposition(&st).await.into_response()
}

/// Bind `addr` and serve until the process ends. It goes on through the drain,
/// so what happens then is still counted. An address that cannot be bound is an
/// error: a server nobody can watch must not look as if it started well.
pub async fn serve_metrics(state: &AppState, addr: &str) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| std::io::Error::new(e.kind(), format!("SCARAB_METRICS_ADDR {addr}: {e}")))?;
    println!("metrics listening on {addr}");
    let router = metrics_router(state.clone());
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::error!(error = %e, "metrics listener failed");
        }
    });
    Ok(())
}
