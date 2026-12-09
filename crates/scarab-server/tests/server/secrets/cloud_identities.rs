//! Cloud identity API acceptance (ADR-0090): define → read → change →
//! delete, with the scope and form rules, and who may write at each
//! scope. Real Postgres (`fresh_pg`; skipped without
//! `SCARAB_TEST_DATABASE_URL`).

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
    session: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(session) = session {
        req = req.header("authorization", format!("Bearer {session}"));
    }
    let req = req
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

    let (st, made) = call(&app, "POST", BASE, Some(token.clone()), None).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("ci") && id.len() == 26, "{id}");
    assert_eq!(made["project"], Value::Null);

    let (st, b) = call(&app, "POST", BASE, Some(token), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "one name per scope: {b}");

    let (st, b) = call(
        &app,
        "POST",
        BASE,
        Some(json!({"name": "deploy", "form": "token", "audience": "a", "environment": "prod"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "no Environment prod: {b}");

    let (st, b) = call(
        &app,
        "POST",
        BASE,
        Some(json!({"name": "other", "form": "token", "audience": "a", "plugin": "aws"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    let one = format!("{BASE}/{id}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"form": "certificate"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "the form is fixed: {b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"name": "x", "audience": "b"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "the name is fixed: {b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "b", "plugin": "aws"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "a token takes no plugin: {b}");
    let (st, b) = call(&app, "PUT", &one, Some(json!({"audience": "b"})), None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["audience"], "b");
    assert_eq!(b["id"], id.as_str(), "a change keeps the id");

    let (st, b) = call(&app, "GET", &one, None, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["audience"], "b");
    let (st, b) = call(&app, "GET", BASE, None, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b.as_array().unwrap().len(), 1, "{b}");

    let (st, _) = call(&app, "DELETE", &one, None, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _) = call(&app, "GET", &one, None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    tdb.cleanup().await;
}

/// `pam` administers Project `acme/web`, `ada` the org `acme`. `acme/web`
/// is enabled and `prod`'s own `deploy` identity exists.
async fn scoped_app() -> Option<(crate::common::TestDb, axum::Router, String)> {
    use scarab_cloud_identity::{
        CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
        CloudIdentityStore,
    };
    use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
    use scarab_identity::{Binding, BindingOrigin, Principal, RbacStore, Role, Scope};
    use scarab_testkit::{FakeAuthenticator, InMemoryRbac, InMemorySessions};
    use std::sync::Arc;

    let (tdb, pg) = fresh_pg().await?;
    let db = Arc::new(InMemoryDb::new());
    db.put_connection(&ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "gh-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let web = RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    db.bind_repo("gh", &web, "acme", "web").await.unwrap();
    let prod_deploy = CloudIdentity {
        id: CloudIdentityId::from_random_bytes([7; 24]),
        scope: scarab_secrets::SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: "prod".into(),
        },
        name: CloudIdentityName::parse("deploy").unwrap(),
        service: CloudIdentityService::new(
            CloudIdentityForm::Token,
            Some("sts.example".into()),
            None,
            None,
        )
        .unwrap(),
        created_at: 1,
        updated_at: 1,
        created_by: "seed".into(),
    };
    assert!(pg.insert_cloud_identity(&prod_deploy).await.unwrap());
    let scoped = |subject: &str| Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![],
    };
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("pam-code", scoped("pam"))
            .with_credential("ada-code", scoped("ada")),
    );
    let rbac = Arc::new(InMemoryRbac::new());
    for (subject, scope) in [
        (
            "pam",
            Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            },
        ),
        ("ada", Scope::Org("acme".into())),
    ] {
        rbac.grant(
            &Binding {
                subject: subject.into(),
                scope,
                role: Role::Admin,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    }
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(5)), logs)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(rbac)
            .with_cloud_identities(pg)
            .with_forge_connections(db),
    );
    Some((tdb, app, prod_deploy.id.to_string()))
}

async fn login(app: &axum::Router, credential: &str) -> String {
    let (st, b) = call(
        app,
        "POST",
        "/v1/auth/login",
        Some(json!({ "credential": credential })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    b["session"].as_str().unwrap().to_string()
}

/// Kills: a Project admin defining an Environment+Project identity, which
/// wins over the Environment's own in that Environment's Runs, and so
/// sending an approved deploy to an account they own; or changing or
/// deleting the Environment's identity.
#[tokio::test]
async fn a_scope_naming_an_environment_is_the_org_admins() {
    let Some((tdb, app, prod_deploy)) = scoped_app().await else {
        return;
    };
    let pam = login(&app, "pam-code").await;
    let ada = login(&app, "ada-code").await;
    let shadow = json!({
        "name": "deploy", "form": "token", "audience": "sts.example",
        "project": "web", "environment": "prod",
    });
    let (st, b) = call(&app, "POST", BASE, Some(shadow.clone()), Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "Environment+Project: {b}");
    let env_only = json!({
        "name": "other", "form": "token", "audience": "a", "environment": "prod",
    });
    let (st, b) = call(&app, "POST", BASE, Some(env_only), Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "Environment: {b}");
    let one = format!("{BASE}/{prod_deploy}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "x"})),
        Some(&pam),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "change: {b}");
    let (st, b) = call(&app, "DELETE", &one, None, Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "delete: {b}");

    // Project scope stays the Project admin's.
    let project = json!({"name": "cache", "form": "token", "audience": "a", "project": "web"});
    let (st, b) = call(&app, "POST", BASE, Some(project), Some(&pam)).await;
    assert_eq!(st, StatusCode::CREATED, "Project scope: {b}");
    let mine = format!("{BASE}/{}", b["id"].as_str().unwrap());
    let (st, b) = call(
        &app,
        "PUT",
        &mine,
        Some(json!({"audience": "b"})),
        Some(&pam),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = call(&app, "DELETE", &mine, None, Some(&pam)).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    // The org admin defines the Environment+Project identity.
    let (st, b) = call(&app, "POST", BASE, Some(shadow), Some(&ada)).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "x"})),
        Some(&ada),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    tdb.cleanup().await;
}
