//! A role binding names its Project ignoring ASCII case, as overlays,
//! grants, secrets and Policies do, and is refused for a name that is no
//! Project of the org (flow audit 0.14.0 M7). Real router, real Postgres
//! (role bindings, forge registry, governance), a registry binding
//! `acme/Web-API`.
//!
//! Before the fix a binding typed `web-api` answered 204, was listed, and
//! granted nothing: every Project route asks for `Web-API`, and the store
//! compared the name exactly.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::common::fresh_pg;
use scarab_db_postgres::PostgresDb;
use scarab_engine::Db;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{Principal, Role};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeAuthenticator, FakeClock, InMemoryObjectStore, InMemorySessions};

fn principal(subject: &str, roles: Vec<Role>) -> Principal {
    Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles,
    }
}

async fn setup() -> Option<(crate::common::TestDb, Arc<PostgresDb>, axum::Router)> {
    let (tdb, pg) = fresh_pg().await?;
    pg.put_connection(&ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let repo = RepoRef {
        owner: "acme".into(),
        name: "Web-API".into(),
    };
    pg.bind_repo("gh", &repo, "acme", "Web-API").await.unwrap();
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("root-code", principal("root", vec![Role::Owner]))
            .with_credential("carol-code", principal("carol", vec![])),
    );
    let app = router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(pg.clone())
            .with_org_environments(pg.clone())
            .with_environment_governance(pg.clone())
            .with_forge_connections(pg.clone()),
    );
    Some((tdb, pg, app))
}

async fn send(
    app: &axum::Router,
    session: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {session}"))
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn login(app: &axum::Router, credential: &str) -> String {
    let req = Request::builder()
        .method("POST")
        .uri("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(
            serde_json::json!({ "credential": credential }).to_string(),
        ))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_string()
}

/// A binding typed `web-api` is `Web-API`'s: carol reads the Project's
/// Environments, the member page lists it as the Project is spelled, and a
/// revoke typed in a third spelling ends it.
/// Kills: the exact name in the binding write and in `role_of`.
#[tokio::test]
async fn a_binding_typed_in_another_case_applies_to_the_project() {
    let Some((_tdb, _pg, app)) = setup().await else {
        return;
    };
    let root = login(&app, "root-code").await;
    let carol = login(&app, "carol-code").await;
    let (status, msg) = send(
        &app,
        &root,
        "PUT",
        "/v1/orgs/acme/bindings",
        Some(serde_json::json!({ "subject": "carol", "role": "viewer", "project": "web-api" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");

    let (status, msg) = send(
        &app,
        &carol,
        "GET",
        "/v1/repos/acme/Web-API/environments",
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the binding applies to Web-API: {msg}"
    );

    let (status, members) = send(&app, &root, "GET", "/v1/orgs/acme/bindings", None).await;
    assert_eq!(status, StatusCode::OK, "{members}");
    assert!(
        members.contains("\"project\":\"Web-API\"") && !members.contains("\"web-api\""),
        "listed as the Project is spelled: {members}"
    );

    let (status, msg) = send(
        &app,
        &root,
        "DELETE",
        "/v1/orgs/acme/bindings?subject=carol&project=WEB-API",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    let (status, _) = send(
        &app,
        &carol,
        "GET",
        "/v1/repos/acme/Web-API/environments",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "the revoke ends the binding");
}

/// A binding row an older server stored as `web-api` applies to `Web-API`
/// from this release on.
/// Kills: the exact `project = $3` in the store's `role_of`.
#[tokio::test]
async fn a_stored_binding_in_another_case_applies_to_the_project() {
    let Some((_tdb, pg, app)) = setup().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO rbac_bindings (subject, org, project, role, origin)
         VALUES ('carol', 'acme', 'web-api', 'viewer', 'native')",
    )
    .execute(pg.pool_for_tests())
    .await
    .unwrap();
    let carol = login(&app, "carol-code").await;
    let (status, msg) = send(
        &app,
        &carol,
        "GET",
        "/v1/repos/acme/Web-API/environments",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
}

/// A binding for a name that is no Project of the org is refused: it would
/// be listed and grant nothing. Revoking one stays possible, so a binding
/// left by a Project since removed can be cleared.
/// Kills: the unchecked `Scope::Project { org, name }` in the binding write.
#[tokio::test]
async fn a_binding_for_no_project_is_refused() {
    let Some((_tdb, _pg, app)) = setup().await else {
        return;
    };
    let root = login(&app, "root-code").await;
    let (status, msg) = send(
        &app,
        &root,
        "PUT",
        "/v1/orgs/acme/bindings",
        Some(serde_json::json!({ "subject": "carol", "role": "viewer", "project": "nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{msg}");
    assert!(msg.contains("nope"), "the refusal names the project: {msg}");

    let (status, msg) = send(
        &app,
        &root,
        "DELETE",
        "/v1/orgs/acme/bindings?subject=carol&project=gone",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
}
