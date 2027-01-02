//! A Project's move from the server's GitHub App to an App its Org
//! registered (git-bug ea2fa30), through the API, on Postgres with the
//! production secret store and forge router, against the stub GitHub of
//! this module's parent.
//!
//! Before, a Project on the server App's installation could reach the
//! Org's own App only by being disabled and enabled again. Now the org
//! admin checks the move and repairs it. A GitHub installation token reads
//! any public repository, so a read is no proof the new installation has
//! the repository: GitHub must mint a token on it for the repository's id,
//! with the permissions the server uses it for. The stub models that
//! refusal (`GitHub::holds`, `GitHub::withhold`).

use serde_json::{json, Value};

use super::{delivery, keys, GitHub, APP, CI_YAML, SERVER_APP, SERVER_SECRET};
use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_forge::{
    github_app_credential_ref, ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind,
    ForgePort, GithubAppStore, RegisteredGithubApp, RepoRef,
};
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_server::forge::router::RegistryForge;
use scarab_server::repository_check::{MoveProof, RepositoryCheck};
use scarab_server::step_up::admin::repair::{apply_move, OperatorMove};
use scarab_server::step_up::admin::OperatorInfo;
use scarab_server::{
    router, AppState, LogService, FORGE_CREDENTIALS_ORG, GITHUB_APP_CREDENTIAL_REF,
};
use scarab_testkit::{FakeClock, FakeForge, InMemoryObjectStore};

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

const APP_SECRET: &[u8] = b"app-42-hook-secret";

struct Stack {
    tdb: TestDb,
    pg: Arc<PostgresDb>,
    secrets: Arc<scarab_secrets_postgres::PostgresSecrets>,
    registry: Arc<RegistryForge>,
    app: axum::Router,
    github: GitHub,
}

fn acme_app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn conn(id: &str, base: &str, credential_ref: &str, installation: u64) -> ForgeConnection {
    ForgeConnection {
        id: id.into(),
        kind: ForgeKind::GitHub,
        base_url: base.into(),
        credential_ref: credential_ref.into(),
        org: Some("acme".into()),
        installation_id: Some(installation),
        account_id: None,
        account_login: None,
    }
}

/// `acme/app` on the server App's installation 1 (`github-install-1`),
/// recording id 11; App 42 registered for `acme`, its installation 2 on
/// account 7 assigned to `acme` (`github-install-2`).
async fn stack() -> Stack {
    stack_with_app_of("acme").await
}

/// [`stack`] with App 42 registered for `app_org`.
async fn stack_with_app_of(app_org: &str) -> Stack {
    let tdb = migrated_db().await.expect("SCARAB_TEST_DATABASE_URL");
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let secrets = Arc::new(scarab_secrets_postgres::PostgresSecrets::with_keys(
        tdb.pool.clone(),
        scarab_secrets_postgres::MasterKeySet::new(vec![[7u8; 32]]).unwrap(),
    ));
    secrets.migrate().await.unwrap();
    let github = GitHub::start().await;
    let (server_pem, app_pem) = (&keys()[1].0, &keys()[0].0);
    pg.insert_github_app(&RegisteredGithubApp {
        app_id: APP,
        org: app_org.into(),
        slug: "acme-ci".into(),
        name: "Acme CI".into(),
        owner_login: "acme".into(),
        owner_id: 7,
        html_url: "https://github.com/apps/acme-ci".into(),
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: true,
        registered_by: "alice".into(),
        registered_at: 1,
        key_replaced_at: None,
    })
    .await
    .unwrap();
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    for (key, value) in [
        (format!("github-app-{APP}-key"), app_pem.as_bytes()),
        (format!("github-app-{APP}-hook-hmac"), APP_SECRET),
    ] {
        secrets
            .put(
                &scope,
                Secret {
                    key,
                    value: value.to_vec(),
                },
            )
            .await
            .unwrap();
    }
    pg.put_connection(&conn(
        "github-install-1",
        &github.base,
        GITHUB_APP_CREDENTIAL_REF,
        1,
    ))
    .await
    .unwrap();
    pg.put_connection(&conn(
        "github-install-2",
        &github.base,
        &github_app_credential_ref(APP),
        2,
    ))
    .await
    .unwrap();
    for id in ["github-install-1", "github-install-2"] {
        pg.set_connection_account(id, Some(7), "acme")
            .await
            .unwrap();
    }
    pg.bind_repo("github-install-1", &acme_app(), "acme", "app")
        .await
        .unwrap();
    pg.record_repo_forge_id("github-install-1", &acme_app(), 11, ForgeIdRead::AtStart)
        .await
        .unwrap();
    let registry = Arc::new(
        RegistryForge::new(
            pg.clone(),
            secrets.clone(),
            Some(SERVER_APP.to_string()),
            Some(server_pem.clone()),
        )
        .with_github_apps(pg.clone()),
    );
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let reads: Arc<dyn ForgePort> =
        Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let app = router(
        AppState::new(pg.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_public_url("https://scarab.test")
            .with_github_webhook_secret(SERVER_SECRET.to_vec())
            .with_server_github_app_id(Some(SERVER_APP))
            .with_github_api_base(&github.base)
            .with_forge_connections(pg.clone())
            .with_github_apps(pg.clone())
            .with_secrets(secrets.clone())
            .with_forge(reads)
            .with_forge_adapters(registry.clone())
            .with_diagnoses(pg.clone()),
    );
    Stack {
        tdb,
        pg,
        secrets,
        registry,
        app,
        github,
    }
}

impl Stack {
    async fn send(&self, req: Request<Body>) -> (StatusCode, String) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn call(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let (st, b) = self.send(req).await;
        (st, serde_json::from_str(&b).unwrap_or(json!({ "raw": b })))
    }

    async fn check(&self) -> (StatusCode, Value) {
        self.call(
            "POST",
            "/v1/orgs/acme/diagnoses/moves",
            json!({ "owner": "acme", "name": "app", "to_connection_id": "github-install-2" }),
        )
        .await
    }

    async fn runs(&self) -> usize {
        self.pg.active_runs().await.unwrap().len()
    }

    async fn bound_through(&self) -> String {
        self.pg
            .resolve(&acme_app())
            .await
            .unwrap()
            .unwrap()
            .connection
            .id
    }
}

/// A push to `acme/app` (id 11) from installation `installation`, signed
/// with `secret`, naming App `app` when given.
fn push(app: Option<u64>, installation: u64, id: &str, secret: &[u8]) -> Request<Body> {
    let body = serde_json::to_vec(&json!({
        "ref": "refs/heads/main",
        "after": "abc123",
        "repository": { "id": 11, "name": "app", "owner": { "login": "acme" } },
        "installation": { "id": installation },
    }))
    .unwrap();
    delivery(app, "push", id, &body, secret)
}

/// The authorization of each request to `key`.
fn auth_of(github: &GitHub, key: &str) -> Vec<String> {
    github.seen(key).into_iter().map(|s| s.auth).collect()
}

/// The bodies of the token mints installation `n` was asked for.
fn mints(github: &GitHub, n: u64) -> Vec<Value> {
    github
        .seen(&format!("POST /app/installations/{n}/access_tokens"))
        .into_iter()
        .map(|s| serde_json::from_str(&s.body).unwrap_or(Value::Null))
        .collect()
}

/// The feature: the Project moves from the server App to App 42 after
/// GitHub mints installation 2 a token for repository id 11, with the
/// permissions the server uses (contents read, statuses write). Before, the
/// server App's push starts a Run and App 42's does not; after, App 42's
/// does and the server App's does not. The Run started before the move
/// posts its commit status after it, with installation 2's token, and a
/// checkout credential comes from installation 2.
#[tokio::test]
async fn a_project_moves_from_the_server_app_to_the_orgs_app() {
    let s = stack().await;
    s.github.holds(1, &[11]);
    s.github.holds(2, &[11]);

    let (st, _) = s.send(push(Some(APP), 2, "p1", APP_SECRET)).await;
    assert_eq!(st, StatusCode::OK, "App 42 does not reach it yet");
    assert_eq!(s.runs().await, 0);
    let (st, b) = s.send(push(None, 1, "p2", SERVER_SECRET)).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(s.runs().await, 1, "a Run in flight across the move");

    let (st, checked) = s.check().await;
    assert_eq!(st, StatusCode::CREATED, "{checked}");
    let id = checked["diagnosis"]["id"].as_str().unwrap().to_string();
    let facts = checked["diagnosis"]["facts"].clone();
    assert_eq!(
        (&facts["to_installation_id"], &facts["to_github_app_id"]),
        (&json!(2), &json!(APP))
    );
    let proof = mints(&s.github, 2);
    assert!(
        proof.iter().any(|m| m["repository_ids"] == json!([11])
            && m["permissions"]["statuses"] == json!("write")
            && m["permissions"]["contents"] == json!("read")),
        "the reach is proven with a token bound to id 11: {proof:?}"
    );
    let (st, done) = s
        .call(
            "POST",
            &format!("/v1/orgs/acme/diagnoses/{id}/repair"),
            json!({ "expect": facts }),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(s.bound_through().await, "github-install-2");
    let notes = done["follow_up"].to_string();
    assert!(notes.contains("github-install-1"), "{notes}");

    let (st, _) = s.send(push(None, 1, "p3", SERVER_SECRET)).await;
    assert_eq!(st, StatusCode::OK, "the server App no longer reaches it");
    assert_eq!(s.runs().await, 1);

    // The Run started through installation 1 ends now (cancelled), and its
    // status is posted through the binding: installation 2's token.
    let run = s.pg.active_runs().await.unwrap()[0].clone();
    let (st, v) = s
        .call("POST", &format!("/v1/runs/{}/cancel", run.0), json!({}))
        .await;
    assert!(st.is_success(), "{st} {v}");
    let forge: &dyn ForgePort = s.registry.as_ref();
    let posted = scarab_server::drain_forge_statuses(
        forge,
        &scarab_testkit::InMemoryIdentities::new(),
        s.pg.as_ref(),
        "test",
        100,
        0,
        "https://scarab.test",
    )
    .await
    .unwrap();
    assert!(posted >= 1, "the Run's status is posted");
    let auth = auth_of(&s.github, "POST /repos/acme/app/statuses/abc123");
    assert!(!auth.is_empty());
    assert!(auth.iter().all(|a| a.ends_with("ghs_inst2")), "{auth:?}");

    let (st, b) = s.send(push(Some(APP), 2, "p4", APP_SECRET)).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(s.runs().await, 1, "App 42's push started a Run");
    let credential = forge
        .mint_checkout_credential(&acme_app(), true)
        .await
        .unwrap();
    assert!(
        format!("{credential:?}").contains("ghs_inst2"),
        "{credential:?}"
    );
    s.tdb.cleanup().await;
}

async fn diagnoses(s: &Stack) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM diagnoses")
        .fetch_one(&s.tdb.pool)
        .await
        .unwrap()
}

/// What GitHub refuses: an installation that reads the public repository
/// but does not hold it (no token for id 11), and one not granted
/// `statuses: write`. Each check is refused as `not_reached`, and nothing
/// is stored. Without the proof the move would go through on the read.
#[tokio::test]
async fn a_move_github_refuses_the_installation_a_token_for_is_refused() {
    let s = stack().await;
    s.github.holds(1, &[11]);
    s.github.holds(2, &[99]);
    let (st, v) = s.check().await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("not_reached")),
        "{v}"
    );
    assert!(v["message"].as_str().unwrap().contains("refused"), "{v}");

    s.github.holds(2, &[11]);
    s.github.withhold("statuses");
    let (st, v) = s.check().await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("not_reached")),
        "{v}"
    );
    assert_eq!(diagnoses(&s).await, 0);
    assert_eq!(s.bound_through().await, "github-install-1");
    s.tdb.cleanup().await;
}

/// App 42's webhook is not confirmed by GitHub: its deliveries would not
/// verify, so the move is refused.
#[tokio::test]
async fn a_move_to_an_app_whose_webhook_github_has_not_confirmed_is_refused() {
    let s = stack().await;
    s.github.holds(2, &[11]);
    s.pg.set_github_app_hook(APP, None, false).await.unwrap();
    let (st, v) = s.check().await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("app_webhook_unconfirmed")),
        "{v}"
    );
    assert_eq!(s.bound_through().await, "github-install-1");
    s.tdb.cleanup().await;
}

/// The target connection's App is registered for another Org: refused at
/// the check, before GitHub is asked.
#[tokio::test]
async fn a_move_to_another_orgs_app_is_refused() {
    let s = stack_with_app_of("globex").await;
    s.github.holds(2, &[11]);
    let (st, v) = s.check().await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("connection_mismatch")),
        "{v}"
    );
    assert!(
        v["message"].as_str().unwrap().contains("another Org"),
        "{v}"
    );
    assert!(mints(&s.github, 2).is_empty(), "GitHub was not asked");
    assert_eq!(diagnoses(&s).await, 0);
    s.tdb.cleanup().await;
}

/// An operator's `--forge-unchecked` move marks the binding. The hourly
/// check clears the mark only when GitHub mints installation 2 a token for
/// id 11: while it refuses, the mark stays.
#[tokio::test]
async fn an_unchecked_move_is_proven_by_a_token_for_the_repository_id() {
    let s = stack().await;
    s.github.holds(1, &[11]);
    s.github.holds(2, &[11]);
    let (st, checked) = s.check().await;
    assert_eq!(st, StatusCode::CREATED, "{checked}");
    let id = checked["diagnosis"]["id"].as_str().unwrap().to_string();
    let operator = OperatorInfo {
        host: "ops-1".into(),
        os_user: "root".into(),
    };
    let done = apply_move(&s.pg, &id, Some("GitHub down"), None, &operator, 2_000)
        .await
        .unwrap();
    assert!(matches!(done, OperatorMove::Moved { .. }), "{done:?}");
    let marked = || async {
        s.pg.resolve(&acme_app())
            .await
            .unwrap()
            .unwrap()
            .reach_unproven_from
    };
    assert_eq!(marked().await.as_deref(), Some("github-install-1"));

    // Each pass an hour after the last, so it claims the check's lease.
    let hourly = |at: i64| RepositoryCheck {
        connections: s.pg.clone(),
        diagnoses: s.pg.clone(),
        leases: s.pg.clone(),
        adapters: s.registry.clone(),
        clock: Arc::new(FakeClock::new(at)),
        moves: Some(MoveProof {
            secrets: s.secrets.clone(),
            public_url: "https://scarab.test".into(),
        }),
    };
    s.github.holds(2, &[99]);
    let report = hourly(10000000).pass(false).await;
    assert!(report.reach_proven.is_empty(), "{report:?}");
    assert_eq!(marked().await.as_deref(), Some("github-install-1"));

    s.github.holds(2, &[11]);
    let report = hourly(17200000).pass(false).await;
    assert_eq!(report.reach_proven, vec!["acme/app".to_string()]);
    assert_eq!(marked().await, None);
    s.tdb.cleanup().await;
}
