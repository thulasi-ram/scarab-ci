//! The top layer: what the process serves. The route list of the main API,
//! the CredentialBroker listener, and the drivers a converged server runs.

/// The boot steps the server binary runs: background loops, the broker's
/// listener, the sign-in wiring and the shutdown signal.
pub mod boot;
/// ADR-0072: the CredentialBroker's plugin-facing router — its own listener,
/// not part of the public API.
pub mod broker;
pub mod converged;
/// Forgejo hooks moved off the shared endpoint at startup (flow audit A1).
pub mod forgejo_hook_move;
pub mod openapi;
/// The hourly repository check: Diagnoses of repositories created again on
/// the forge, and config-declared Forgejo accounts (git-bug 38f1443, b8000e9).
pub mod repository_check;
pub mod router;
pub(crate) mod routes;

/// Serve the generated OpenAPI document.
///
/// It stays here, not beside [`ApiDoc`](openapi::ApiDoc): the document reads
/// the route table (the step-up responses come from each route's
/// classification) and the route list registers this handler, so
/// `serve/openapi.rs` and `serve/routes.rs` would use each other.
#[allow(clippy::unused_async)]
pub(crate) async fn openapi_document() -> axum::Json<utoipa::openapi::OpenApi> {
    use utoipa::OpenApi;
    axum::Json(openapi::ApiDoc::openapi())
}
