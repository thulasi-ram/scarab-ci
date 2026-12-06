//! A GitHub delivery from a repository deleted and created again under an
//! enabled repository's name starts nothing (flow audit B11): enabling
//! records the id GitHub answers for the name, and a delivery carrying
//! another `repository.id` is refused. A binding with no id recorded takes
//! deliveries as before.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_testkit::{FakeForge, InMemoryDb};

use crate::triggers::webhook::repos::json_of;
use crate::triggers::webhook::{enable_app, multi_forge_app_with, CI_YAML, SECRET};

/// A signed GitHub push to `acme/app` whose `repository.id` is `id`.
fn push(delivery: &str, id: Option<u64>) -> Request<Body> {
    let mut body = serde_json::json!({
        "ref": "refs/heads/main",
        "after": "abc123",
        "repository": { "name": "app", "owner": { "login": "acme" } }
    });
    if let Some(id) = id {
        body["repository"]["id"] = serde_json::json!(id);
    }
    let body = serde_json::to_vec(&body).unwrap();
    let sig = scarab_forge_github::sign_hex(SECRET, &body);
    Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", "push")
        .header("x-github-delivery", delivery)
        .header("x-hub-signature-256", &sig)
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn a_github_push_from_a_repository_created_again_starts_nothing() {
    let db = Arc::new(InMemoryDb::new());
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML);
    forge.set_repo_id("acme", "app", 11);
    let app = multi_forge_app_with(db.clone(), forge);
    db.put_connection(&ForgeConnection {
        id: "github-install-5".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: Some(5),
        account_id: None,
        account_login: Some("acme".into()),
    })
    .await
    .unwrap();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/connections/github-install-5/repos")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"owner":"acme","name":"app"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let repo = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    assert_eq!(
        db.resolve(&repo).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );

    let resp = app
        .clone()
        .oneshot(push("gh-same", Some(11)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    for (delivery, id) in [("gh-again", Some(12)), ("gh-none", None)] {
        let resp = app.clone().oneshot(push(delivery, id)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{delivery}");
        assert_eq!(
            json_of(resp).await["ignored"],
            "repository created again on the forge",
            "{delivery}"
        );
    }
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_github_push_for_a_binding_with_no_id_runs_as_before() {
    let db = Arc::new(InMemoryDb::new());
    let app = multi_forge_app_with(
        db.clone(),
        FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML),
    );
    enable_app(&db, ForgeKind::GitHub).await;
    let resp = app.clone().oneshot(push("gh-1", Some(12))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert_eq!(db.active_runs().await.unwrap().len(), 1);
}
