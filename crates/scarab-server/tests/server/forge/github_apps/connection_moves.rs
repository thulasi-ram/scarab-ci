//! A Project's move from the server's GitHub App to an App its Org
//! registered (git-bug ea2fa30), through the API, on Postgres with the
//! production secret store and forge router, against a stub GitHub.
//!
//! Before, a Project on the server App's installation could reach the
//! Org's own App only by being disabled and enabled again. Now the org
//! admin checks the move and repairs it. A GitHub installation token reads
//! any public repository, so a read is no proof the new installation has
//! the repository: GitHub must mint a token on it for the repository's id.
//! The stub models that refusal: an installation mints a token for the
//! repository ids it holds, and refuses (422) any other.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::{fresh_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_forge::{
    github_app_credential_ref, Commit, ForgeConnection, ForgeConnectionStore, ForgeIdRead,
    ForgeKind, ForgePort, GithubAppStore, RegisteredGithubApp, RepoRef, Status, StatusState,
};
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_server::forge::router::RegistryForge;
use scarab_server::{
    router, AppState, LogService, FORGE_CREDENTIALS_ORG, GITHUB_APP_CREDENTIAL_REF,
};
use scarab_testkit::{FakeClock, FakeForge, InMemoryObjectStore};

const SERVER_APP: u64 = 1;
const APP: u64 = 42;
const SERVER_SECRET: &[u8] = b"server-hook-secret";
const APP_SECRET: &[u8] = b"app-42-hook-secret";
const CI_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

/// Two App keys for the binary: 2048-bit keygen is slow.
fn pems() -> &'static [String; 2] {
    static KEYS: OnceLock<[String; 2]> = OnceLock::new();
    KEYS.get_or_init(|| {
        let one = || {
            rsa::RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048)
                .unwrap()
                .to_pkcs8_pem(LineEnding::LF)
                .unwrap()
                .to_string()
        };
        [one(), one()]
    })
}

#[derive(Default)]
struct Hub {
    /// Installation id → the repository ids it holds.
    reach: BTreeMap<u64, BTreeSet<u64>>,
    /// `"METHOD /path"` with its authorization and body, in order.
    seen: Vec<(String, String, String)>,
}

/// A stub GitHub: `acme/app` (id 11, account 7) is public, so every token
/// reads it; installation `n` mints `ghs_inst{n}`, and for a token bound to
/// repository ids only when it holds them all.
#[derive(Clone)]
struct GitHub {
    base: String,
    hub: Arc<Mutex<Hub>>,
}

impl GitHub {
    async fn start() -> Self {
        async fn handle(
            State(hub): State<Arc<Mutex<Hub>>>,
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let key = format!("{method} {}", uri.path());
            let body: String = String::from_utf8_lossy(&body).into_owned();
            let mut hub = hub.lock().unwrap();
            let auth = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            hub.seen.push((key.clone(), auth, body.clone()));
            let parts: Vec<&str> = uri.path().trim_start_matches('/').split('/').collect();
            match (method, parts.as_slice()) {
                (Method::POST, ["app", "installations", n, "access_tokens"]) => {
                    let n: u64 = n.parse().unwrap_or_default();
                    let asked: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let held = hub.reach.get(&n).cloned().unwrap_or_default();
                    let refused = asked["repository_ids"].as_array().is_some_and(|ids| {
                        ids.iter()
                            .any(|id| !held.contains(&id.as_u64().unwrap_or_default()))
                    });
                    if refused {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            json!({ "message": "There is at least one repository that does not exist or is not accessible to the parent installation." }).to_string(),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::CREATED,
                        json!({ "token": format!("ghs_inst{n}") }).to_string(),
                    )
                        .into_response()
                }
                (Method::GET, ["repos", "acme", "app"]) => axum::Json(json!({
                    "id": 11, "name": "app", "full_name": "acme/app",
                    "owner": { "id": 7, "login": "acme" },
                }))
                .into_response(),
                (Method::DELETE, ["installation", "token"]) => {
                    StatusCode::NO_CONTENT.into_response()
                }
                (Method::POST, ["repos", "acme", "app", "statuses", _]) => {
                    (StatusCode::CREATED, "{}").into_response()
                }
                _ => (StatusCode::NOT_FOUND, "{}").into_response(),
            }
        }
        let hub = Arc::new(Mutex::new(Hub::default()));
        let app = axum::Router::new().fallback(handle).with_state(hub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { base, hub }
    }

    fn holds(&self, installation: u64, ids: &[u64]) {
        self.hub
            .lock()
            .unwrap()
            .reach
            .insert(installation, ids.iter().copied().collect());
    }

    /// The authorization of each request to `key`.
    fn auth_of(&self, key: &str) -> Vec<String> {
        self.hub
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(k, _, _)| k == key)
            .map(|(_, a, _)| a.clone())
            .collect()
    }

    /// The bodies of the token mints installation `n` was asked for.
    fn mints(&self, n: u64) -> Vec<Value> {
        let key = format!("POST /app/installations/{n}/access_tokens");
        self.hub
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|(k, _, _)| *k == key)
            .map(|(_, _, b)| serde_json::from_str(b).unwrap_or(Value::Null))
            .collect()
    }
}

struct Stack {
    tdb: TestDb,
    pg: Arc<PostgresDb>,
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
    let tdb = fresh_db().await.expect("SCARAB_TEST_DATABASE_URL");
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let secrets = Arc::new(scarab_secrets_postgres::PostgresSecrets::with_keys(
        tdb.pool.clone(),
        scarab_secrets_postgres::MasterKeySet::new(vec![[7u8; 32]]).unwrap(),
    ));
    secrets.migrate().await.unwrap();
    let github = GitHub::start().await;
    let [server_pem, app_pem] = pems();
    pg.insert_github_app(&RegisteredGithubApp {
        app_id: APP,
        org: "acme".into(),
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

/// A push to `acme/app` from installation `installation`, signed with
/// `secret`, naming App `app` when given.
fn push(app: Option<u64>, installation: u64, id: &str, secret: &[u8]) -> Request<Body> {
    let body = serde_json::to_vec(&json!({
        "ref": "refs/heads/main",
        "after": "abc123",
        "repository": { "id": 11, "name": "app", "owner": { "login": "acme" } },
        "installation": { "id": installation },
    }))
    .unwrap();
    let mut req = Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", "push")
        .header("x-github-delivery", id)
        .header(
            "x-hub-signature-256",
            scarab_forge_github::sign_hex(secret, &body),
        );
    if let Some(app) = app {
        req = req
            .header("x-github-hook-installation-target-type", "integration")
            .header("x-github-hook-installation-target-id", app.to_string());
    }
    req.body(Body::from(body)).unwrap()
}

/// The feature: the Project moves from the server App to App 42 after
/// GitHub mints installation 2 a token for repository id 11. Before, the
/// server App's push starts a Run and App 42's does not; after, App 42's
/// does and the server App's does not, and a checkout credential and a
/// commit status for the Project come from installation 2.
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
    assert_eq!(s.runs().await, 1);

    let (st, checked) = s.check().await;
    assert_eq!(st, StatusCode::CREATED, "{checked}");
    let id = checked["diagnosis"]["id"].as_str().unwrap().to_string();
    let facts = checked["diagnosis"]["facts"].clone();
    assert_eq!(
        (&facts["to_installation_id"], &facts["to_github_app_id"]),
        (&json!(2), &json!(APP))
    );
    assert!(
        s.github
            .mints(2)
            .iter()
            .any(|m| m["repository_ids"] == json!([11])),
        "the reach is proven with a token bound to id 11"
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
    let (st, b) = s.send(push(Some(APP), 2, "p4", APP_SECRET)).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(s.runs().await, 2);

    let forge: &dyn ForgePort = s.registry.as_ref();
    let credential = forge
        .mint_checkout_credential(&acme_app(), true)
        .await
        .unwrap();
    assert!(
        format!("{credential:?}").contains("ghs_inst2"),
        "{credential:?}"
    );
    forge
        .set_status(
            &acme_app(),
            &Commit {
                sha: "abc123".into(),
                message: String::new(),
            },
            Status {
                context: "scarab/build".into(),
                state: StatusState::Success,
                target_url: "https://scarab.test/runs/1".into(),
                description: None,
            },
        )
        .await
        .unwrap();
    let auth = s.github.auth_of("POST /repos/acme/app/statuses/abc123");
    assert_eq!(auth.len(), 1);
    assert!(auth[0].ends_with("ghs_inst2"), "{auth:?}");
    s.tdb.cleanup().await;
}

/// Installation 2 reads the public repository but does not hold it: GitHub
/// refuses it a token for id 11, the move is refused and nothing is stored.
/// Without the proof the move would go through on the read alone.
#[tokio::test]
async fn a_move_to_an_installation_without_the_repository_is_refused() {
    let s = stack().await;
    s.github.holds(1, &[11]);
    s.github.holds(2, &[99]);
    let (st, v) = s.check().await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("move_refused")),
        "{v}"
    );
    assert!(v["message"].as_str().unwrap().contains("refused"), "{v}");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM diagnoses")
        .fetch_one(&s.tdb.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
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
        (StatusCode::CONFLICT, &json!("move_refused")),
        "{v}"
    );
    assert_eq!(s.bound_through().await, "github-install-1");
    s.tdb.cleanup().await;
}
