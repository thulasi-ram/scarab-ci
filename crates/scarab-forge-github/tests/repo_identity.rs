//! `repository_identity` and `repository_named_by_id` (git-bug 38f1443):
//! what GitHub says of the repository a name points at now, and the name a
//! repository id has now. A name or id GitHub does not know is `NotFound`,
//! told apart from an answer that failed, which says nothing about it.
//! Served over a real socket.

use axum::http::{StatusCode, Uri};
use axum::Json;
use scarab_forge::{ForgeError, ForgePort, RepoRef};
use scarab_forge_github::GithubForge;
use serde_json::json;

async fn serve() -> String {
    let app = axum::Router::new().fallback(|uri: Uri| async move {
        match uri.path() {
            "/repos/acme/app" => (
                StatusCode::OK,
                Json(json!({
                    "id": 11, "full_name": "acme/app", "name": "app",
                    "owner": { "id": 7, "login": "acme" },
                    "created_at": "2026-12-01T00:00:00Z",
                })),
            ),
            "/repositories/10" => (
                StatusCode::OK,
                Json(json!({ "id": 10, "full_name": "acme/app-old" })),
            ),
            "/repos/acme/broken" => (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "message": "upstream" })),
            ),
            _ => (
                StatusCode::NOT_FOUND,
                Json(json!({ "message": "Not Found" })),
            ),
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn repo(name: &str) -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: name.into(),
    }
}

#[tokio::test]
async fn identity_reports_the_owner_and_a_missing_name_is_not_found() {
    let forge = GithubForge::new("ghp_test").with_base_url(&serve().await);

    let read = forge.repository_identity(&repo("app")).await.unwrap();
    assert_eq!(read.id, 11);
    assert_eq!(read.owner_id, Some(7));
    assert_eq!(read.owner_login.as_deref(), Some("acme"));
    assert_eq!(read.created_at.as_deref(), Some("2026-12-01T00:00:00Z"));
    assert_eq!(forge.repository_id(&repo("app")).await.unwrap(), 11);

    assert!(matches!(
        forge.repository_identity(&repo("gone")).await,
        Err(ForgeError::NotFound(_))
    ));
    assert!(matches!(
        forge.repository_identity(&repo("broken")).await,
        Err(ForgeError::Api(_))
    ));
}

#[tokio::test]
async fn a_repository_id_names_its_repository_now() {
    let forge = GithubForge::new("ghp_test").with_base_url(&serve().await);

    assert_eq!(
        forge
            .repository_named_by_id(&repo("app"), 10)
            .await
            .unwrap(),
        repo("app-old")
    );
    assert!(matches!(
        forge.repository_named_by_id(&repo("app"), 12).await,
        Err(ForgeError::NotFound(_))
    ));
}
