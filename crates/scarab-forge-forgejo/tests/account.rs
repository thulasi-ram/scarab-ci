//! `account` against a stub Forgejo served over real HTTP, the forge being
//! the one true external: the account a connection records as the one it
//! serves.
//!
//! An org renamed on Forgejo answers its old name with a redirect to the
//! new one; the answer names the org by its new name, under the same id. A
//! user is read from `/users/{name}` when `/orgs/{name}` says 404. Only the
//! connection's own token is answered.

use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use scarab_forge::{ForgeAccount, ForgePort};
use scarab_forge_forgejo::ForgejoForge;
use serde_json::json;

fn authorized(headers: &HeaderMap) -> bool {
    headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("token bot")
}

async fn serve() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/api/v1/orgs/{name}",
            get(|Path(name): Path<String>, headers: HeaderMap| async move {
                if !authorized(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                match name.as_str() {
                    "acme" => (
                        StatusCode::MOVED_PERMANENTLY,
                        [("location", "/api/v1/orgs/acme-labs")],
                    )
                        .into_response(),
                    "acme-labs" => {
                        Json(json!({ "id": 500, "name": "acme-labs", "username": "acme-labs" }))
                            .into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/api/v1/users/{name}",
            get(|Path(name): Path<String>, headers: HeaderMap| async move {
                if !authorized(&headers) {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                if name == "ada" {
                    Json(json!({ "id": 11, "login": "ada", "full_name": "Ada" })).into_response()
                } else {
                    StatusCode::NOT_FOUND.into_response()
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn a_renamed_org_is_read_by_its_old_name_and_a_user_after_the_orgs_404() {
    let forge = ForgejoForge::new(serve().await, "bot");
    assert_eq!(
        forge.account("acme").await.unwrap(),
        ForgeAccount {
            id: 500,
            login: "acme-labs".into()
        }
    );
    assert_eq!(
        forge.account("ada").await.unwrap(),
        ForgeAccount {
            id: 11,
            login: "ada".into()
        }
    );
    assert!(forge.account("nobody").await.is_err());
}
