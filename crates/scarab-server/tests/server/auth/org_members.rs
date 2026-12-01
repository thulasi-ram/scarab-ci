//! An org's Members list (git-bug 205c39b): everyone who holds a role in
//! the org, and everyone the forge listed as a member of an account one of
//! the org's connections serves when they last signed in.
//!
//! The forge is a stub over real HTTP (the one true external): its token
//! endpoint, `/user`, and `/user/orgs`, whose answer each test sets. Stores
//! are the in-memory fakes.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tower::ServiceExt;

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{Binding, BindingOrigin, RbacStore, Role, Scope};
use scarab_server::config::OAuthConfig;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeClock, InMemoryDb, InMemoryIdentities, InMemoryObjectStore, InMemoryRbac, InMemorySessions,
};

/// What the stub forge says right now: who signs in, and its answer to
/// `GET /user/orgs` (status and body).
#[derive(Clone)]
struct Forge {
    base: String,
    user: Arc<Mutex<serde_json::Value>>,
    orgs: Arc<Mutex<(StatusCode, serde_json::Value)>>,
}

impl Forge {
    fn signs_in(&self, user: serde_json::Value, orgs: (StatusCode, serde_json::Value)) {
        *self.user.lock().unwrap() = user;
        *self.orgs.lock().unwrap() = orgs;
    }
}

async fn forge() -> Forge {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Forge {
        base: format!("http://{}", listener.local_addr().unwrap()),
        user: Arc::new(Mutex::new(serde_json::Value::Null)),
        orgs: Arc::new(Mutex::new((StatusCode::OK, serde_json::json!([])))),
    };
    let (user, orgs) = (f.user.clone(), f.orgs.clone());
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
            "/user/orgs",
            get(move |headers: HeaderMap| {
                let orgs = orgs.clone();
                async move {
                    // The person's own token, as the sign-in got it.
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer at")
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let (status, body) = orgs.lock().unwrap().clone();
                    (status, axum::Json(body)).into_response()
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    f
}

/// A GitHub connection on the stub forge serving `org`, whose account has
/// the immutable id `account_id`.
fn connection(f: &Forge, org: &str, account_id: u64) -> ForgeConnection {
    ForgeConnection {
        id: format!("github-install-{account_id}"),
        kind: ForgeKind::GitHub,
        base_url: f.base.clone(),
        credential_ref: "github-app".into(),
        org: Some(org.into()),
        installation_id: Some(account_id),
        account_id: Some(account_id),
        account_login: Some(org.into()),
    }
}

/// The router with orgs `acme` (account 500) and `globex` (account 600) on
/// the stub forge, and `boss` a configured owner who can read both lists.
async fn app(f: &Forge, rbac: Arc<InMemoryRbac>) -> axum::Router {
    let db = Arc::new(InMemoryDb::new());
    db.put_connection(&connection(f, "acme", 500))
        .await
        .unwrap();
    db.put_connection(&connection(f, "globex", 600))
        .await
        .unwrap();
    let identities = Arc::new(InMemoryIdentities::new());
    let login = Arc::new(
        OAuthAuthenticator::new(OAuthConfig {
            client_id: "cid".into(),
            client_secret: "sekret".into(),
            authorize_url: format!("{}/authorize", f.base),
            token_url: format!("{}/token", f.base),
            userinfo_url: format!("{}/user", f.base),
            oidc_issuer: None,
            scopes: "read:user read:org".into(),
            owners: vec!["boss".into()],
            provider_id: "default".into(),
            unqualified_ids: true,
            name: "GitHub".into(),
            forge_url: Some(f.base.clone()),
        })
        .with_identities(identities.clone())
        .with_forge_org_memberships(db.clone()),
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

/// A browser sign-in as whoever the stub says; returns the session cookie
/// and the signed-in Principal's id.
async fn sign_in(app: &axum::Router) -> (String, String) {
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
    let session = cookie(&resp, "scarab_session").expect("a session");
    let me = get_json(app, &session, "/v1/me").await;
    (session, me["subject"].as_str().unwrap().to_string())
}

async fn get_json(app: &axum::Router, session: &str, uri: &str) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::get(uri)
                .header("cookie", format!("scarab_session={session}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// The ids on `org`'s Members list.
async fn member_ids(app: &axum::Router, boss: &str, org: &str) -> Vec<String> {
    get_json(app, boss, &format!("/v1/orgs/{org}/members"))
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

fn orgs(list: serde_json::Value) -> (StatusCode, serde_json::Value) {
    (StatusCode::OK, list)
}

async fn boss(f: &Forge, app: &axum::Router) -> String {
    f.signs_in(
        serde_json::json!({ "id": 1, "login": "boss" }),
        orgs(serde_json::json!([])),
    );
    sign_in(app).await.0
}

/// A person with no role whom the forge lists in acme's account is on
/// acme's list, with no org role; a member of another org's account is
/// not, and neither is a member of an org that took acme's login but not
/// its account id. A binding holder's row is as before.
#[tokio::test]
async fn a_role_less_forge_member_is_listed_and_another_orgs_member_is_not() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = app(&f, rbac.clone()).await;
    let boss = boss(&f, &app).await;

    f.signs_in(
        serde_json::json!({ "id": 11, "login": "ada", "name": "Ada L" }),
        orgs(serde_json::json!([{ "id": 500, "login": "acme" }])),
    );
    let (_, ada) = sign_in(&app).await;
    f.signs_in(
        serde_json::json!({ "id": 12, "login": "bob" }),
        orgs(serde_json::json!([{ "id": 600, "login": "globex" }])),
    );
    let (_, bob) = sign_in(&app).await;
    // An org that took the login `acme` on the forge is not acme's account.
    f.signs_in(
        serde_json::json!({ "id": 13, "login": "carol" }),
        orgs(serde_json::json!([{ "id": 999, "login": "acme" }])),
    );
    let (_, carol) = sign_in(&app).await;
    // Dan holds a role in acme and the forge lists no org for him.
    f.signs_in(
        serde_json::json!({ "id": 14, "login": "dan" }),
        orgs(serde_json::json!([])),
    );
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
    assert!(!rows.iter().any(|r| r["id"] == carol.as_str()));

    assert_eq!(member_ids(&app, &boss, "globex").await, vec![bob]);
}

/// The forge stops listing acme for Ada: her next sign-in drops her from
/// acme's list.
#[tokio::test]
async fn leaving_the_forge_org_drops_the_member_at_next_sign_in() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.signs_in(
        ada.clone(),
        orgs(serde_json::json!([{ "id": 500, "login": "acme" }])),
    );
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);

    f.signs_in(ada, orgs(serde_json::json!([])));
    sign_in(&app).await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// A forge that refuses the org list (a token without `read:org`): the
/// sign-in still works and records nothing, and what an earlier sign-in
/// recorded is kept.
#[tokio::test]
async fn a_forge_that_refuses_the_org_list_records_nothing_and_sign_in_works() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;
    let refused = (
        StatusCode::FORBIDDEN,
        serde_json::json!({ "message": "Resource not accessible by integration" }),
    );

    f.signs_in(
        serde_json::json!({ "id": 12, "login": "bob" }),
        refused.clone(),
    );
    let (session, _) = sign_in(&app).await;
    assert_eq!(get_json(&app, &session, "/v1/me").await["handle"], "bob");
    assert!(member_ids(&app, &boss, "acme").await.is_empty());

    let ada = serde_json::json!({ "id": 11, "login": "ada" });
    f.signs_in(
        ada.clone(),
        orgs(serde_json::json!([{ "id": 500, "login": "acme" }])),
    );
    let (_, id) = sign_in(&app).await;
    f.signs_in(ada, refused);
    sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);
}
