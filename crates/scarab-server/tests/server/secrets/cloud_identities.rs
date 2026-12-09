//! Cloud identity API acceptance (ADR-0090): define → read → change →
//! delete, with the scope and form rules. Real Postgres (`fresh_pg`;
//! skipped without `SCARAB_TEST_DATABASE_URL`), no auth (the dev owner).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::fresh_pg;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

const BASE: &str = "/v1/orgs/acme/cloud-identities";

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// Kills: a PUT that lets the form or name change, a token that takes a
/// plugin, an Environment scope with no Environment, two identities of one
/// name in one scope.
#[tokio::test]
async fn define_read_change_delete_under_the_scope_and_form_rules() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let db = std::sync::Arc::new(InMemoryDb::new());
    let logs = std::sync::Arc::new(LogService::new(
        std::sync::Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db, std::sync::Arc::new(FakeClock::new(5)), logs)
            .with_cloud_identities(pg.clone())
            .with_org_environments(pg.clone())
            .with_environment_governance(pg.clone()),
    );
    let token = json!({"name": "deploy", "form": "token", "audience": "sts.example"});

    let (st, made) = call(&app, "POST", BASE, Some(token.clone())).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("ci") && id.len() == 26, "{id}");
    assert_eq!(made["project"], Value::Null);

    let (st, b) = call(&app, "POST", BASE, Some(token)).await;
    assert_eq!(st, StatusCode::CONFLICT, "one name per scope: {b}");

    let (st, b) = call(
        &app,
        "POST",
        BASE,
        Some(json!({"name": "deploy", "form": "token", "audience": "a", "environment": "prod"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "no Environment prod: {b}");

    let (st, b) = call(
        &app,
        "POST",
        BASE,
        Some(json!({"name": "other", "form": "token", "audience": "a", "plugin": "aws"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    let one = format!("{BASE}/{id}");
    let (st, b) = call(&app, "PUT", &one, Some(json!({"form": "certificate"}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "the form is fixed: {b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"name": "x", "audience": "b"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "the name is fixed: {b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "b", "plugin": "aws"})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "a token takes no plugin: {b}");
    let (st, b) = call(&app, "PUT", &one, Some(json!({"audience": "b"}))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["audience"], "b");
    assert_eq!(b["id"], id.as_str(), "a change keeps the id");

    let (st, b) = call(&app, "GET", &one, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["audience"], "b");
    let (st, b) = call(&app, "GET", BASE, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b.as_array().unwrap().len(), 1, "{b}");

    let (st, _) = call(&app, "DELETE", &one, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _) = call(&app, "GET", &one, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    tdb.cleanup().await;
}
