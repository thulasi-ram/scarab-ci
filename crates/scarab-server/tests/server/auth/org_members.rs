//! An org's Members list (git-bug 205c39b): everyone who holds a role in
//! the org, and everyone the forge said was a member of an account one of
//! the org's connections serves when they last signed in.
//!
//! The forge is a stub over real HTTP (the one true external). As GitHub it
//! serves the sign-in (`/token`, `/user`), mints installation tokens, and
//! answers `GET /orgs/{org}/members/{login}` only to that org's own
//! installation token. As Forgejo it serves `GET /api/v1/user/orgs` to the
//! person's own token. A second stub, on another port, answers every
//! membership check with 204: where a redirect to another host leads. The
//! forge router is the production one in App mode; stores are the in-memory
//! fakes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::extract::Path;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tower::ServiceExt;

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{Binding, BindingOrigin, RbacStore, Role, Scope};
use scarab_server::config::OAuthConfig;
use scarab_server::forge_router::RegistryForge;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeClock, FakeSecrets, InMemoryDb, InMemoryIdentities, InMemoryObjectStore, InMemoryRbac,
    InMemorySessions,
};

/// acme's account id and installation, and globex's.
const ACME: (u64, u64) = (500, 71);
const GLOBEX: (u64, u64) = (600, 72);

/// What the stub forge says right now.
#[derive(Clone)]
struct Forge {
    base: String,
    /// Who signs in (the `/user` body).
    user: Arc<Mutex<serde_json::Value>>,
    /// GitHub's answer to `/orgs/{org}/members/{login}`; 404 when unset.
    members: Arc<Mutex<HashMap<(String, String), StatusCode>>>,
    /// Forgejo's answer to `/api/v1/user/orgs`.
    user_orgs: Arc<Mutex<serde_json::Value>>,
}

/// A host that says "member" (204) to every membership check, asked by
/// nobody but a redirect.
async fn elsewhere() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/orgs/{org}/members/{login}",
        get(|| async { StatusCode::NO_CONTENT }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

impl Forge {
    fn signs_in(&self, user: serde_json::Value) {
        *self.user.lock().unwrap() = user;
    }

    fn says(&self, org: &str, login: &str, status: StatusCode) {
        self.members
            .lock()
            .unwrap()
            .insert((org.into(), login.into()), status);
    }
}

async fn forge() -> Forge {
    let elsewhere = elsewhere().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Forge {
        base: format!("http://{}", listener.local_addr().unwrap()),
        user: Arc::new(Mutex::new(serde_json::Value::Null)),
        members: Arc::new(Mutex::new(HashMap::new())),
        user_orgs: Arc::new(Mutex::new(serde_json::json!([]))),
    };
    let (user, members, user_orgs) = (f.user.clone(), f.members.clone(), f.user_orgs.clone());
    let app = axum::Router::new()
        .route(
            "/token",
            post(|| async {
                axum::Json(serde_json::json!({ "access_token": "at", "token_type": "bearer" }))
            }),
        )
        .route(
            "/user",
            get(move || {
                let user = user.clone();
                async move { axum::Json(user.lock().unwrap().clone()) }
            }),
        )
        .route(
            "/app/installations/{id}/access_tokens",
            post(|Path(id): Path<u64>| async move {
                (
                    StatusCode::CREATED,
                    axum::Json(serde_json::json!({ "token": format!("ghs_{id}") })),
                )
            }),
        )
        .route(
            "/orgs/{org}/members/{login}",
            get(
                move |Path((org, login)): Path<(String, String)>, headers: HeaderMap| {
                    let members = members.clone();
                    let elsewhere = elsewhere.clone();
                    async move {
                        // Only the org's own installation token is answered.
                        let installation = match org.as_str() {
                            "acme" => ACME.1,
                            "globex" => GLOBEX.1,
                            _ => return StatusCode::NOT_FOUND.into_response(),
                        };
                        let bearer = format!("Bearer ghs_{installation}");
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some(bearer.as_str())
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let status = members
                            .lock()
                            .unwrap()
                            .get(&(org.clone(), login.clone()))
                            .copied()
                            .unwrap_or(StatusCode::NOT_FOUND);
                        if status == StatusCode::FOUND {
                            // GitHub's answer when the requester is not in
                            // the org: a redirect to the public list.
                            return (
                                StatusCode::FOUND,
                                [("location", format!("/orgs/{org}/public_members/{login}"))],
                            )
                                .into_response();
                        }
                        if status == StatusCode::TEMPORARY_REDIRECT {
                            // The same path on another host, which says 204.
                            return (
                                StatusCode::TEMPORARY_REDIRECT,
                                [(
                                    "location",
                                    format!("{elsewhere}/orgs/{org}/members/{login}"),
                                )],
                            )
                                .into_response();
                        }
                        status.into_response()
                    }
                },
            ),
        )
        .route(
            "/orgs/{org}/public_members/{login}",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/api/v1/user/orgs",
            get(move |headers: HeaderMap| {
                let user_orgs = user_orgs.clone();
                async move {
                    // The person's own token, as the sign-in got it.
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer at")
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    axum::Json(user_orgs.lock().unwrap().clone()).into_response()
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    f
}

/// One throwaway App key for the whole binary: 2048-bit keygen is slow.
fn app_pem() -> String {
    static PEM: OnceLock<String> = OnceLock::new();
    PEM.get_or_init(|| {
        use rsa::pkcs8::EncodePrivateKey;
        let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
        key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string()
    })
    .clone()
}

/// A GitHub App installation on the stub forge serving `org`.
fn github_connection(
    f: &Forge,
    org: &str,
    (account_id, installation): (u64, u64),
) -> ForgeConnection {
    ForgeConnection {
        id: format!("github-install-{installation}"),
        kind: ForgeKind::GitHub,
        base_url: f.base.clone(),
        credential_ref: "github-app".into(),
        org: Some(org.into()),
        installation_id: Some(installation),
        account_id: Some(account_id),
        account_login: Some(org.into()),
    }
}

/// A Forgejo connection on the stub forge serving `org`.
fn forgejo_connection(f: &Forge, org: &str) -> ForgeConnection {
    ForgeConnection {
        id: format!("forgejo-{org}"),
        kind: ForgeKind::Forgejo,
        base_url: f.base.clone(),
        credential_ref: format!("forgejo-{org}"),
        org: Some(org.into()),
        installation_id: None,
        account_id: None,
        account_login: Some(org.into()),
    }
}

/// The router with orgs `acme` and `globex` served by `connections` on the
/// stub forge, and `boss` a configured owner who can read both lists.
async fn app_with(
    f: &Forge,
    rbac: Arc<InMemoryRbac>,
    connections: Vec<ForgeConnection>,
) -> axum::Router {
    let db = Arc::new(InMemoryDb::new());
    for c in &connections {
        db.put_connection(c).await.unwrap();
    }
    let adapters = Arc::new(RegistryForge::new(
        db.clone(),
        Arc::new(FakeSecrets::new()),
        Some("4323648".into()),
        Some(app_pem()),
    ));
    let identities = Arc::new(InMemoryIdentities::new());
    let login = Arc::new(
        OAuthAuthenticator::new(OAuthConfig {
            client_id: "cid".into(),
            client_secret: "sekret".into(),
            authorize_url: format!("{}/authorize", f.base),
            token_url: format!("{}/token", f.base),
            userinfo_url: format!("{}/user", f.base),
            oidc_issuer: None,
            scopes: "read:user".into(),
            owners: vec!["boss".into()],
            provider_id: "default".into(),
            unqualified_ids: true,
            name: "Forge".into(),
            forge_url: Some(f.base.clone()),
        })
        .with_identities(identities.clone())
        .with_forge_org_memberships(db.clone(), adapters),
    );
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(login.clone(), Arc::new(InMemorySessions::new()))
            .with_oauth_login(login)
            .with_rbac(rbac)
            .with_identities(identities)
            .with_forge_connections(db),
    )
}

/// acme and globex as GitHub App installations.
async fn app(f: &Forge, rbac: Arc<InMemoryRbac>) -> axum::Router {
    app_with(
        f,
        rbac,
        vec![
            github_connection(f, "acme", ACME),
            github_connection(f, "globex", GLOBEX),
        ],
    )
    .await
}

fn cookie(resp: &axum::response::Response, name: &str) -> Option<String> {
    resp.headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            let (kv, _) = v.split_once(';').unwrap_or((v, ""));
            let (k, val) = kv.split_once('=')?;
            (k == name && !v.contains("Max-Age=0")).then(|| val.to_string())
        })
}

/// A browser session: its cookie and the CSRF token an Administer request
/// sends back.
struct Session {
    cookie: String,
    csrf: String,
}

/// A browser sign-in as whoever the stub says; returns the session and the
/// signed-in Principal's id.
async fn sign_in(app: &axum::Router) -> (Session, String) {
    let resp = app
        .clone()
        .oneshot(Request::get("/v1/auth/login").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    let flow = cookie(&resp, "scarab_oauth_state").unwrap();
    let state = flow.split('.').next().unwrap().to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/auth/callback?code=good-code&state={state}"))
                .header("cookie", format!("scarab_oauth_state={flow}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND, "the sign-in succeeds");
    let session = Session {
        cookie: cookie(&resp, "scarab_session").expect("a session"),
        csrf: cookie(&resp, "scarab_csrf").expect("a CSRF token"),
    };
    let me = get_json(app, &session, "/v1/me").await;
    (session, me["subject"].as_str().unwrap().to_string())
}

async fn get_json(app: &axum::Router, session: &Session, uri: &str) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::get(uri)
                .header("cookie", format!("scarab_session={}", session.cookie))
                .header("x-csrf-token", &session.csrf)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{uri}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

/// The ids on `org`'s Members list.
async fn member_ids(app: &axum::Router, boss: &Session, org: &str) -> Vec<String> {
    get_json(app, boss, &format!("/v1/orgs/{org}/members"))
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

async fn boss(f: &Forge, app: &axum::Router) -> Session {
    f.signs_in(serde_json::json!({ "id": 1, "login": "boss" }));
    sign_in(app).await.0
}

/// GitHub says Ada, who holds no role, is in acme (204): she is on acme's
/// list with no org role. Bob is a member of globex's installation only:
/// he is on globex's list and not on acme's. A binding holder's row is as
/// before.
#[tokio::test]
async fn a_role_less_forge_member_is_listed_and_another_orgs_member_is_not() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = app(&f, rbac.clone()).await;
    let boss = boss(&f, &app).await;

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada", "name": "Ada L" }));
    let (_, ada) = sign_in(&app).await;
    f.says("globex", "bob", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 12, "login": "bob" }));
    let (_, bob) = sign_in(&app).await;
    // Dan holds a role in acme and GitHub lists him in no org.
    f.signs_in(serde_json::json!({ "id": 14, "login": "dan" }));
    let (_, dan) = sign_in(&app).await;
    rbac.grant(
        &Binding {
            subject: dan.clone(),
            scope: Scope::Org("acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();

    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{list}");
    let ada_row = rows.iter().find(|r| r["id"] == ada.as_str()).unwrap();
    assert_eq!(ada_row["handle"], "ada");
    assert_eq!(ada_row["display_name"], "Ada L");
    assert_eq!(ada_row["claimed"], true);
    assert_eq!(ada_row["org_role"], serde_json::Value::Null);
    assert_eq!(ada_row["repositories"], serde_json::json!([]));
    assert_eq!(ada_row["via"], serde_json::json!(["forge_membership"]));
    let dan_row = rows.iter().find(|r| r["id"] == dan.as_str()).unwrap();
    assert_eq!(dan_row["org_role"], "viewer");
    assert_eq!(dan_row["via"], serde_json::json!(["binding"]));
    assert!(!rows.iter().any(|r| r["id"] == bob.as_str()));

    assert_eq!(member_ids(&app, &boss, "globex").await, vec![bob]);
}

/// GitHub answers 404 for Ada at her next sign-in: her acme row goes.
#[tokio::test]
async fn a_404_at_the_next_sign_in_drops_the_member() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);

    f.says("acme", "ada", StatusCode::NOT_FOUND);
    f.signs_in(ada);
    sign_in(&app).await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// GitHub refuses the check (403: the installation has not approved
/// Members: read) or redirects it (302: the installation is not in the
/// org). The sign-in still works, and the earlier row is kept: the public
/// list the redirect leads to says 404, which must not count.
#[tokio::test]
async fn a_403_or_302_keeps_the_earlier_row_and_sign_in_works() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;

    for refused in [StatusCode::FORBIDDEN, StatusCode::FOUND] {
        f.says("acme", "ada", refused);
        f.signs_in(ada.clone());
        let (session, _) = sign_in(&app).await;
        assert_eq!(get_json(&app, &session, "/v1/me").await["handle"], "ada");
        assert_eq!(
            member_ids(&app, &boss, "acme").await,
            vec![id.clone()],
            "after {refused}"
        );
    }

    // Bob, never recorded and refused: nothing is added for him.
    f.says("acme", "bob", StatusCode::FORBIDDEN);
    f.signs_in(serde_json::json!({ "id": 12, "login": "bob" }));
    sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);
}

/// Forgejo is asked with the person's own token for their orgs: acme's
/// member is on acme's list and not on globex's.
#[tokio::test]
async fn a_forgejo_sign_in_records_the_orgs_the_user_token_lists() {
    let f = forge().await;
    let app = app_with(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![
            forgejo_connection(&f, "acme"),
            forgejo_connection(&f, "globex"),
        ],
    )
    .await;
    let boss = boss(&f, &app).await;

    *f.user_orgs.lock().unwrap() = serde_json::json!([{ "id": 7, "name": "acme" }]);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (_, ada) = sign_in(&app).await;

    assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada]);
    assert!(member_ids(&app, &boss, "globex").await.is_empty());
}

/// A connection whose account id is not known (an older GitHub row, every
/// Forgejo connection) serves `acme`. Someone who signs in as `acme` (the
/// login the account had, now someone else's after a rename) is not listed
/// on the name alone: GitHub says 404 for them, and Forgejo lists no org.
#[tokio::test]
async fn a_name_match_the_forge_does_not_confirm_records_nothing() {
    let f = forge().await;
    let github = app_with(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![ForgeConnection {
            account_id: None,
            ..github_connection(&f, "acme", ACME)
        }],
    )
    .await;
    let forgejo = app_with(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![forgejo_connection(&f, "acme")],
    )
    .await;
    for app in [github, forgejo] {
        let boss = boss(&f, &app).await;
        f.signs_in(serde_json::json!({ "id": 99, "login": "acme" }));
        sign_in(&app).await;
        assert!(member_ids(&app, &boss, "acme").await.is_empty());
    }
}

/// GitHub's membership check is redirected to the same path on another
/// host, which says 204. That answer is not GitHub's: nothing is recorded.
#[tokio::test]
async fn a_redirect_to_another_host_is_not_trusted() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;

    f.says("acme", "ada", StatusCode::TEMPORARY_REDIRECT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    sign_in(&app).await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// A row says when the forge last confirmed the membership (`seen_at`). A
/// sign-in the forge did not answer for (403) keeps the old time, so an
/// admin sees how old it is; the next 204 moves it on. A row listed only
/// for a role has none.
#[tokio::test]
async fn seen_at_is_listed_and_kept_when_the_forge_does_not_answer() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = app(&f, rbac.clone()).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });
    let seen_at = |list: &serde_json::Value, id: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["seen_at"]
            .clone()
    };

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    let first = seen_at(&get_json(&app, &boss, "/v1/orgs/acme/members").await, &id);
    assert!(first.as_i64().is_some_and(|t| t > 0), "{first}");

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    f.says("acme", "ada", StatusCode::FORBIDDEN);
    f.signs_in(ada.clone());
    sign_in(&app).await;
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert_eq!(seen_at(&list, &id), first, "a 403 keeps the old time");

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada);
    sign_in(&app).await;
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert!(seen_at(&list, &id).as_i64() > first.as_i64(), "{list}");

    f.signs_in(serde_json::json!({ "id": 14, "login": "dan" }));
    let (_, dan) = sign_in(&app).await;
    rbac.grant(
        &Binding {
            subject: dan.clone(),
            scope: Scope::Org("acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert_eq!(seen_at(&list, &dan), serde_json::Value::Null);
}
