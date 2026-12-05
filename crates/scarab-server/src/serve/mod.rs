//! The top layer: what the process serves. The route list of the main API,
//! the CredentialBroker listener, and the drivers a converged server runs.

/// ADR-0072: the CredentialBroker's plugin-facing router — its own listener,
/// not part of the public API.
pub mod broker;
pub mod converged;
/// Forgejo hooks moved off the shared endpoint at startup (flow audit A1).
pub mod forgejo_hook_move;
pub mod openapi;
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
