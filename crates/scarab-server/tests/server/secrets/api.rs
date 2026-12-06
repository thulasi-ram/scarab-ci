//! Secrets CRUD API acceptance (ADR-0014): create → list (names only, never the
//! value) → delete, with scope validation. Hermetic (FakeSecrets, no crypto/DB).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_secrets::{SecretProvider, SecretScope};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeSecrets, InMemoryDb, InMemoryObjectStore};

fn state(secrets: Option<Arc<FakeSecrets>>) -> AppState {
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let mut st = AppState::new(db, Arc::new(FakeClock::new(0)), logs);
    if let Some(s) = secrets {
        st = st.with_secrets(s);
    }
    st
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn put(body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/secrets")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn create_list_delete_never_exposes_the_value() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));

    // Create a repo-scoped secret.
    let resp = app
        .clone()
        .oneshot(put(
            r#"{"org":"acme","repo":"app","name":"NPM_TOKEN","value":"s3cr3t-value"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // List returns the NAME but never the value.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/secrets?org=acme&repo=app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let listed = body_string(resp).await;
    assert!(listed.contains("NPM_TOKEN"), "name is listed: {listed}");
    assert!(
        !listed.contains("s3cr3t-value"),
        "value MUST NOT be exposed: {listed}"
    );

    // Delete it (idempotent) → gone from the list.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/secrets?org=acme&repo=app&name=NPM_TOKEN")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/secrets?org=acme&repo=app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(!body_string(resp).await.contains("NPM_TOKEN"), "deleted");
}

/// An environment without a repo is the org's value for that Environment,
/// for every repository's Runs there.
#[tokio::test]
async fn an_environment_without_a_repo_is_the_orgs_value_for_it() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));
    let resp = app
        .oneshot(put(
            r#"{"org":"acme","environment":"prod","name":"K","value":"v"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let org_prod = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    };
    assert_eq!(secrets.get(&org_prod, "K").await.unwrap().value, b"v");
    assert!(secrets
        .get(&SecretScope::Org { org: "acme".into() }, "K")
        .await
        .is_err());
}

/// A name no pipeline can reference is refused, and nothing is stored: a
/// step's `secrets:` entry is a file name of `[A-Za-z0-9._-]`, not starting
/// with `.` (flow audit C22).
#[tokio::test]
async fn a_secret_name_no_pipeline_can_reference_is_refused() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));
    for name in ["NPM TOKEN", "a/b", ".hidden", "DB:URL", "ÄPI_KEY"] {
        let body = serde_json::json!({ "org": "acme", "name": name, "value": "v" }).to_string();
        let resp = app.clone().oneshot(put(&body)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{name}");
        let msg = body_string(resp).await;
        assert!(msg.contains("A-Z"), "the refusal says the rule: {msg}");
    }
    assert!(secrets
        .list_scoped(&SecretScope::Org { org: "acme".into() })
        .await
        .unwrap()
        .is_empty());
    let resp = app
        .clone()
        .oneshot(put(r#"{"org":"acme","name":"db.url-2_X","value":"v"}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

/// An empty value is refused, and nothing is stored: it would be delivered
/// to a step as an empty file, where a missing key fails the step (flow
/// audit 0.14.0 L51).
#[tokio::test]
async fn an_empty_secret_value_is_refused() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));
    let resp = app
        .clone()
        .oneshot(put(r#"{"org":"acme","name":"TOKEN","value":""}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(secrets
        .list_scoped(&SecretScope::Org { org: "acme".into() })
        .await
        .unwrap()
        .is_empty());
}

/// An empty `environment` names no Environment, with a repo or without: 400,
/// and nothing is stored.
#[tokio::test]
async fn an_empty_environment_is_refused() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));
    for body in [
        r#"{"org":"acme","environment":"","name":"K","value":"v"}"#,
        r#"{"org":"acme","repo":"web","environment":"","name":"K","value":"v"}"#,
    ] {
        let resp = app.clone().oneshot(put(body)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    for scope in [
        SecretScope::Org { org: "acme".into() },
        SecretScope::Repo {
            org: "acme".into(),
            repo: "web".into(),
        },
    ] {
        assert!(secrets.list_scoped(&scope).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn secrets_disabled_without_a_provider_is_404() {
    let app = router(state(None)); // no secrets provider
    let resp = app
        .oneshot(put(r#"{"org":"acme","name":"K","value":"v"}"#))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// git-bug 97223c7: `_plugin_connections` is Scarab's own scope for plugin
/// connection credentials, which have their own API — `/v1/secrets` neither
/// writes, lists nor deletes there. `_forge` stays reachable: the forge App
/// key is documented to be written through this endpoint.
#[tokio::test]
async fn the_plugin_connection_scope_is_not_reachable_through_the_secrets_api() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));
    let send = |req: Request<Body>| {
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap() }
    };
    let get = |uri: &str, method: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    };

    let resp = send(put(
        r#"{"org":"_plugin_connections","name":"pc-1","value":"hijack"}"#,
    ))
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(
        body_string(resp).await.contains("reserved"),
        "the refusal says why"
    );
    let resp = send(get("/v1/secrets?org=_plugin_connections", "GET")).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = send(get(
        "/v1/secrets?org=_plugin_connections&name=pc-1",
        "DELETE",
    ))
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = send(put(
        r#"{"org":"_plugin_connections","repo":"x","name":"pc-1","value":"v"}"#,
    ))
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "nor under it");

    // The documented `_forge` path still works.
    let resp = send(put(r#"{"org":"_forge","name":"github-app","value":"pem"}"#)).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    let resp = send(get("/v1/secrets?org=_forge", "GET")).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(body_string(resp).await.contains("github-app"));
}

/// A scope key the secrets API does not read is 400 naming it, on a write
/// and on a delete (flow audit C21). `project` for `repo` was dropped, so
/// `{"org","project":"web","environment":"prod"}` stored the org's value
/// for `prod`, which every eligible project's Runs there get, and the
/// delete removed that org value. Nothing is stored or deleted.
#[tokio::test]
async fn a_misnamed_scope_key_is_refused_on_write_and_delete() {
    let secrets = Arc::new(FakeSecrets::new());
    let app = router(state(Some(secrets.clone())));
    let org_prod = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    };

    let resp = app
        .clone()
        .oneshot(put(
            r#"{"org":"acme","project":"web","environment":"prod","name":"K","value":"v"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let msg = body_string(resp).await;
    assert!(msg.contains("`project`"), "{msg}");
    assert!(secrets.get(&org_prod, "K").await.is_err());

    // The org's own prod value, then a delete that names `project`.
    let resp = app
        .clone()
        .oneshot(put(
            r#"{"org":"acme","environment":"prod","name":"K","value":"org"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    for (method, uri) in [
        (
            "DELETE",
            "/v1/secrets?org=acme&project=web&environment=prod&name=K",
        ),
        ("GET", "/v1/secrets?org=acme&project=web"),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{uri}");
        let msg = body_string(resp).await;
        assert!(msg.contains("`project`"), "{uri}: {msg}");
    }
    assert_eq!(secrets.get(&org_prod, "K").await.unwrap().value, b"org");
}
