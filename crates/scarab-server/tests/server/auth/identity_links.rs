//! Account linking (ADR-0069 §6) end to end: the real router, two stub login
//! providers over real HTTP (the one true external), and *real* Postgres —
//! because a merge rewrites bindings, approver lists, tokens and sessions in
//! ONE transaction, and only the Postgres adapter can do that.
//!
//! The story: Ada signs in with Okta. An admin had already imported her GitHub
//! account from the forge, so it exists as an UNCLAIMED Principal (`ada-gh`)
//! holding forge roles and an approver entry. When Ada links her GitHub
//! account, the OAuth round-trip proves she controls `ada-gh`'s only way in,
//! so `ada-gh` is folded into her — without ever matching anything by email.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tower::ServiceExt;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::Db;
use scarab_identity::{IdentityStore, ProviderIdentity, RbacStore, Role, Scope};
use scarab_project::EnvironmentGovernanceStore;
use scarab_server::config::OAuthConfig;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryObjectStore, SeedRoles};

/// A stub provider: `good-code` → an access token; `/user` answers whatever
/// the test currently says the signed-in account is. `token_calls` counts
/// every request to `/token`, refused or not. While `ends_sessions` holds a
/// database, `/user` first ends every session in it.
#[derive(Clone)]
struct Stub {
    base: String,
    user: Arc<Mutex<serde_json::Value>>,
    token_calls: Arc<AtomicUsize>,
    ends_sessions: Arc<Mutex<Option<sqlx::PgPool>>>,
}

async fn stub(user: serde_json::Value) -> Stub {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s = Stub {
        base: format!("http://{}", listener.local_addr().unwrap()),
        user: Arc::new(Mutex::new(user)),
        token_calls: Arc::new(AtomicUsize::new(0)),
        ends_sessions: Arc::default(),
    };
    let u = s.user.clone();
    let ends = s.ends_sessions.clone();
    let calls = s.token_calls.clone();
    let app = axum::Router::new()
        .route(
            "/token",
            post(move |body: String| async move {
                calls.fetch_add(1, Ordering::SeqCst);
                // Authentik's strictness (RFC 6749 §4.1.3): the exchange must
                // replay the authorize request's redirect_uri, or the client is
                // refused before the code is even looked at.
                if !body.contains(
                    "redirect_uri=https%3A%2F%2Fscarab.example.com%2Fv1%2Fauth%2Fcallback",
                ) {
                    return (
                        StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({ "error": "invalid_client" })),
                    )
                        .into_response();
                }
                if !body.contains("code=good-code") {
                    return (StatusCode::BAD_REQUEST, "bad code").into_response();
                }
                axum::Json(serde_json::json!({ "access_token": "at", "token_type": "bearer" }))
                    .into_response()
            }),
        )
        .route(
            "/user",
            get(move || {
                let u = u.clone();
                let ends = ends.lock().unwrap().clone();
                async move {
                    if let Some(pool) = ends {
                        let end = sqlx::query("DELETE FROM sessions");
                        end.execute(&pool).await.unwrap();
                    }
                    axum::Json(u.lock().unwrap().clone())
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    s
}

fn provider(
    s: &Stub,
    id: &str,
    unqualified: bool,
    pg: &Arc<PostgresDb>,
) -> Arc<OAuthAuthenticator> {
    provider_with_login(s, id, unqualified, true, pg)
}

fn provider_with_login(
    s: &Stub,
    id: &str,
    unqualified: bool,
    login: bool,
    pg: &Arc<PostgresDb>,
) -> Arc<OAuthAuthenticator> {
    Arc::new(
        OAuthAuthenticator::new(OAuthConfig {
            client_id: "cid".into(),
            client_secret: "sekret".into(),
            authorize_url: format!("{}/authorize", s.base),
            token_url: format!("{}/token", s.base),
            userinfo_url: format!("{}/user", s.base),
            oidc_issuer: None,
            scopes: String::new(),
            // Only the pre-merge GitHub id is an owner: a merge must carry it.
            owners: vec!["ada-gh".into()],
            provider_id: id.into(),
            unqualified_ids: unqualified,
            name: id.into(),
            forge_url: unqualified.then(|| "https://api.github.com".into()),
            login,
        })
        .with_identities(pg.clone()),
    )
}

/// Cookies a browser holds for this host.
#[derive(Default, Clone)]
struct Jar(Vec<(String, String)>);

impl Jar {
    fn absorb(&mut self, resp: &axum::response::Response) {
        for v in resp.headers().get_all(axum::http::header::SET_COOKIE) {
            let v = v.to_str().unwrap();
            let (kv, _) = v.split_once(';').unwrap_or((v, ""));
            let (k, val) = kv.split_once('=').unwrap();
            self.0.retain(|(name, _)| name != k);
            if !v.contains("Max-Age=0") {
                self.0.push((k.to_string(), val.to_string()));
            }
        }
    }
    fn get(&self, name: &str) -> Option<String> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }
    fn header(&self) -> String {
        self.0
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

async fn call(
    app: &axum::Router,
    jar: &mut Jar,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> axum::response::Response {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", jar.header())
        .header("content-type", "application/json");
    if let Some(csrf) = jar.get("scarab_csrf") {
        req = req.header("x-csrf-token", csrf);
    }
    let resp = app
        .clone()
        .oneshot(
            req.body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    jar.absorb(&resp);
    resp
}

/// The state value the server planted (first cookie component).
fn state_of(jar: &Jar) -> String {
    jar.get("scarab_oauth_state")
        .unwrap()
        .split('.')
        .next()
        .unwrap()
        .to_string()
}

async fn browser_sign_in(app: &axum::Router, provider: &str) -> Jar {
    let mut jar = Jar::default();
    let resp = call(
        app,
        &mut jar,
        "GET",
        &format!("/v1/auth/login?provider={provider}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let state = state_of(&jar);
    let resp = call(
        app,
        &mut jar,
        "GET",
        &format!("/v1/auth/callback?code=good-code&state={state}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert!(jar.get("scarab_session").is_some());
    jar
}

async fn me(app: &axum::Router, jar: &mut Jar) -> serde_json::Value {
    let resp = call(app, jar, "GET", "/v1/me", None).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Begin a link as `jar`, returning the state the callback must echo.
async fn begin_link(app: &axum::Router, jar: &mut Jar, provider: &str) -> String {
    let resp = call(
        app,
        jar,
        "POST",
        "/v1/me/identities/link",
        Some(serde_json::json!({ "provider": provider })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    state_of(jar)
}

fn web() -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    }
}

fn api() -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: "api".into(),
    }
}

#[tokio::test]
async fn linking_proves_and_merges_an_imported_account_without_email() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();

    let github = stub(serde_json::json!({ "id": 1001, "login": "ada-gh" })).await;
    let okta = stub(serde_json::json!({
        "sub": "00u-ada", "email": "ada@example.com", "email_verified": true
    }))
    .await;
    let gh = provider(&github, "default", true, &pg);
    let ok = provider(&okta, "okta", false, &pg);
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let app = router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(gh.clone(), pg.clone())
            .with_oauth_login(gh)
            .with_oauth_login(ok)
            .with_rbac(pg.clone())
            .with_identities(pg.clone()),
    );

    // An admin imported Ada's GitHub account before she ever signed in: an
    // UNCLAIMED Principal with forge roles and an approver entry.
    let gh_ada = ProviderIdentity {
        provider: "default".into(),
        external_id: "1001".into(),
        handle: "ada-gh".into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let imported = pg
        .pin(&gh_ada, "ada-gh", scarab_identity::Placeholder::Never, 1)
        .await
        .unwrap();
    assert_eq!(imported.handle, "ada-gh");
    // What bindings and approver lists store is the id (ADR-0080).
    let ada_gh = imported.id;
    scarab_testkit::serve_org(pg.as_ref(), "acme").await;
    pg.import_seeds(&web(), "default", &[(ada_gh.clone(), Role::Admin)], false)
        .await
        .unwrap();
    pg.import_seeds(&api(), "default", &[(ada_gh.clone(), Role::Member)], false)
        .await
        .unwrap();
    // ADR-0071: admission reads approvers from the org Environment's overlay
    // for `web` and from the baseline. Seed both to name `ada-gh`, so the
    // fold must rewrite them.
    crate::common::governance::seed_project_overlay(
        &pg,
        "acme",
        "web",
        "prod",
        scarab_project::EnvironmentProtectionRules {
            approvers: vec![ada_gh.clone()],
            ..Default::default()
        },
    )
    .await;
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &scarab_project::EnvironmentProtectionRules {
                approvers: vec![ada_gh.clone(), "bob".into()],
                ..Default::default()
            },
            expected: None,
        },
        "amy",
        0,
        None,
    )
    .await
    .unwrap();

    // Ada signs in with Okta: a separate Principal, keyed by her verified email
    // handle — and NOT linked to the GitHub one, though nothing stops an email
    // match from looking tempting.
    let mut ada = browser_sign_in(&app, "okta").await;
    let before = me(&app, &mut ada).await;
    assert_eq!(before["handle"], "okta:ada@example.com");
    assert_eq!(before["roles"], serde_json::json!([]));
    let ada_id = before["subject"].as_str().unwrap().to_string();
    let ada_id = ada_id.as_str();
    // A deliberate native downgrade the merge must not undo.
    pg.grant(
        &scarab_identity::Binding {
            subject: ada_id.into(),
            scope: web(),
            role: Role::Viewer,
        },
        scarab_identity::BindingOrigin::Native,
    )
    .await
    .unwrap();

    // A link started in Ada's session cannot be completed in Bob's.
    *github.user.lock().unwrap() = serde_json::json!({ "id": 2002, "login": "bob" });
    let mut bob2 = browser_sign_in(&app, "default").await;
    *github.user.lock().unwrap() = serde_json::json!({ "id": 1001, "login": "ada-gh" });
    let state = begin_link(&app, &mut ada, "default").await;
    let mut hijack = bob2.clone();
    hijack.0.retain(|(k, _)| k != "scarab_oauth_state");
    hijack.0.push((
        "scarab_oauth_state".into(),
        ada.get("scarab_oauth_state").unwrap(),
    ));
    let resp = call(
        &app,
        &mut hijack,
        "GET",
        &format!("/v1/auth/callback?code=good-code&state={state}"),
        None,
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "bound to the starting session"
    );

    // Ada completes the link herself: the GitHub round-trip proves `ada-gh`'s
    // ONLY identity, so `ada-gh` is folded into her.
    let resp = call(
        &app,
        &mut ada,
        "GET",
        &format!("/v1/auth/callback?code=good-code&state={state}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers()["location"],
        "/settings/profile?identity_linked=default&merged=1"
    );
    let folded = pg.principal(&ada_gh).await.unwrap().unwrap();
    assert_eq!(folded.merged_into.as_deref(), Some(ada_id));
    assert_eq!(
        pg.role_of(ada_id, &web()).await.unwrap(),
        Some(Role::Viewer),
        "her native Viewer beats the imported Admin"
    );
    assert_eq!(
        pg.role_of(ada_id, &api()).await.unwrap(),
        Some(Role::Member)
    );
    assert_eq!(pg.role_of(&ada_gh, &api()).await.unwrap(), None);
    // Where admission reads approvers (ADR-0071 §1, §3): the baseline (order
    // kept) and `web`'s overlay.
    let governance = pg
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        governance.environment.protection.approvers,
        vec![ada_id.to_string(), "bob".to_string()]
    );
    assert_eq!(
        governance.overlay.unwrap().rules.approvers,
        vec![ada_id.to_string()]
    );
    let linked = me(&app, &mut ada).await;
    assert_eq!(
        linked["identities"],
        serde_json::json!([
            { "provider": "default", "handle": "ada-gh" },
            { "provider": "okta", "handle": "ada@example.com" },
        ])
    );

    // Signing in with GitHub now lands on Ada — and the owners entry naming
    // the folded id still means her.
    let mut via_github = browser_sign_in(&app, "default").await;
    let after = me(&app, &mut via_github).await;
    assert_eq!(after["subject"], ada_id);
    assert_eq!(after["roles"], serde_json::json!(["Owner"]));

    // Bob cannot take that GitHub account: its Principal (Ada) signs in two
    // ways, so proving one does not prove he is Ada.
    let state = begin_link(&app, &mut bob2, "default").await;
    let resp = call(
        &app,
        &mut bob2,
        "GET",
        &format!("/v1/auth/callback?code=good-code&state={state}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let loc = resp.headers()["location"].to_str().unwrap().to_string();
    assert!(
        loc.starts_with("/settings/profile?identity_link_error="),
        "{loc}"
    );
    let bob_id = me(&app, &mut bob2).await["subject"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        pg.principal(&bob_id).await.unwrap().unwrap().merged_into,
        None
    );

    // Unlink GitHub: the roles imported through it go with it; her native
    // grant stays. The last way in cannot be unlinked.
    let resp = call(&app, &mut ada, "DELETE", "/v1/me/identities/default", None).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(pg.role_of(ada_id, &api()).await.unwrap(), None);
    assert_eq!(
        pg.role_of(ada_id, &web()).await.unwrap(),
        Some(Role::Viewer)
    );
    let resp = call(&app, &mut ada, "DELETE", "/v1/me/identities/okta", None).await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);

    // A cross-site page cannot start a link: no CSRF token, no flow.
    let mut no_csrf = ada.clone();
    no_csrf.0.retain(|(k, _)| k != "scarab_csrf");
    let resp = call(
        &app,
        &mut no_csrf,
        "POST",
        "/v1/me/identities/link",
        Some(serde_json::json!({ "provider": "default" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    tdb.cleanup().await;
}

async fn json_of(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Issue 308: GitHub is link-only (`login: false`) and Okta is how people
/// sign in. GitHub is listed for linking but is never the default; every
/// way of signing in through it is refused before its token endpoint is
/// called; an unnamed login goes to Okta; linking through it still merges
/// an imported Principal; it does not count as a way to sign in when
/// unlinking; and a person holding only a GitHub account gets no fresh
/// login URL naming a provider.
#[tokio::test]
async fn a_link_only_provider_links_accounts_and_signs_nobody_in() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();

    let github = stub(serde_json::json!({ "id": 1001, "login": "ada-gh" })).await;
    let okta = stub(serde_json::json!({
        "sub": "00u-ada", "email": "ada@example.com", "email_verified": true
    }))
    .await;
    let gh = provider_with_login(&github, "default", true, false, &pg);
    let ok = provider(&okta, "okta", false, &pg);
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let st = AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
        .with_public_url("https://scarab.example.com")
        .with_auth(ok.clone(), pg.clone())
        .with_oauth_login(gh)
        .with_oauth_login(ok)
        .with_rbac(pg.clone())
        .with_identities(pg.clone());
    let app = router(st.clone());
    let github_calls = || github.token_calls.load(Ordering::SeqCst);
    let okta_calls = || okta.token_calls.load(Ordering::SeqCst);

    // Listed with `login: false`; the default is the provider people sign
    // in with, though GitHub is the unqualified one.
    let mut anon = Jar::default();
    let list = json_of(call(&app, &mut anon, "GET", "/v1/auth/providers", None).await).await;
    assert_eq!(
        list,
        serde_json::json!([
            { "id": "default", "name": "default", "default": false, "login": false },
            { "id": "okta", "name": "okta", "default": true, "login": true },
        ])
    );

    // The browser login is refused: no redirect, no state cookie.
    let resp = call(
        &app,
        &mut anon,
        "GET",
        "/v1/auth/login?provider=default",
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(anon.get("scarab_oauth_state").is_none());

    // A forged callback: a state cookie naming GitHub with no link.
    let flow = scarab_server::oauth::LoginFlow::generate().for_provider("default");
    let mut forged = Jar(vec![("scarab_oauth_state".into(), flow.to_cookie())]);
    let resp = call(
        &app,
        &mut forged,
        "GET",
        &format!("/v1/auth/callback?code=good-code&state={}", flow.state),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(forged.get("scarab_session").is_none());
    assert_eq!(github_calls(), 0, "refused before the code was sent");
    assert_eq!(pg.pinned("default", "1001").await.unwrap(), None);

    // The API login naming GitHub is refused too.
    let resp = call(
        &app,
        &mut anon,
        "POST",
        "/v1/auth/login",
        Some(serde_json::json!({ "credential": "good-code", "provider": "default" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(github_calls(), 0);
    assert!(anon.get("scarab_session").is_none());

    // An API login naming no provider goes to Okta, the only sign-in one.
    let mut client = Jar::default();
    let resp = call(
        &app,
        &mut client,
        "POST",
        "/v1/auth/login",
        Some(serde_json::json!({
            "credential": "good-code",
            "redirect_uri": "https://scarab.example.com/v1/auth/callback",
        })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!((github_calls(), okta_calls()), (0, 1));
    assert_eq!(json_of(resp).await["handle"], "okta:ada@example.com");

    // Imported from the forge before anyone linked it: an unclaimed
    // Principal holding a forge role. Nobody can sign in as it, so it has
    // no fresh login URL naming a provider.
    let gh_ada = ProviderIdentity {
        provider: "default".into(),
        external_id: "1001".into(),
        handle: "ada-gh".into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let ada_gh = pg
        .pin(&gh_ada, "ada-gh", scarab_identity::Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    scarab_testkit::serve_org(pg.as_ref(), "acme").await;
    pg.import_seeds(&api(), "default", &[(ada_gh.clone(), Role::Member)], false)
        .await
        .unwrap();
    assert_eq!(st.fresh_login(&ada_gh).await.url(), None);

    // Ada signs in with Okta and links her GitHub account: the round-trip
    // proves the imported Principal's only identity, so it merges into her.
    let mut ada = browser_sign_in(&app, "okta").await;
    let ada_id = me(&app, &mut ada).await["subject"]
        .as_str()
        .unwrap()
        .to_string();
    let state = begin_link(&app, &mut ada, "default").await;
    let resp = call(
        &app,
        &mut ada,
        "GET",
        &format!("/v1/auth/callback?code=good-code&state={state}"),
        None,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers()["location"],
        "/settings/profile?identity_linked=default&merged=1"
    );
    assert_eq!(github_calls(), 1, "linking calls the provider");
    assert_eq!(
        pg.principal(&ada_gh).await.unwrap().unwrap().merged_into,
        Some(ada_id.clone())
    );
    assert_eq!(
        pg.pinned("default", "1001").await.unwrap(),
        Some(ada_id.clone()),
        "a webhook naming that GitHub account now names Ada"
    );
    assert_eq!(
        pg.role_of(&ada_id, &api()).await.unwrap(),
        Some(Role::Member)
    );
    assert!(st
        .fresh_login(&ada_id)
        .await
        .url()
        .is_some_and(|u| u.ends_with("&provider=okta")));

    // Okta is her only way to sign in: the GitHub account does not count.
    // The refusal comes before the roles imported through Okta are dropped.
    pg.import_seeds(&web(), "okta", &[(ada_id.clone(), Role::Admin)], false)
        .await
        .unwrap();
    let resp = call(&app, &mut ada, "DELETE", "/v1/me/identities/okta", None).await;
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        pg.role_of(&ada_id, &web()).await.unwrap(),
        Some(Role::Admin)
    );
    let resp = call(&app, &mut ada, "DELETE", "/v1/me/identities/default", None).await;
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(pg.role_of(&ada_id, &api()).await.unwrap(), None);
    tdb.cleanup().await;
}

/// Somebody ends the session while the login provider answers. Kills: a link
/// that goes through all the same, which gives whoever held the session a way
/// to sign in again.
#[tokio::test]
async fn a_session_that_ended_during_the_exchange_links_nothing() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let github = stub(serde_json::json!({ "id": 1001, "login": "ada-gh" })).await;
    let okta = stub(serde_json::json!({
        "sub": "00u-ada", "email": "ada@example.com", "email_verified": true
    }))
    .await;
    let gh = provider(&github, "default", true, &pg);
    let ok = provider(&okta, "okta", false, &pg);
    let logs = LogService::new(Arc::new(InMemoryObjectStore::new()), pg.clone());
    let app = router(
        AppState::new(pg.clone(), Arc::new(FakeClock::new(1_000)), Arc::new(logs))
            .with_public_url("https://scarab.example.com")
            .with_auth(ok.clone(), pg.clone())
            .with_oauth_login(gh)
            .with_oauth_login(ok)
            .with_rbac(pg.clone())
            .with_identities(pg.clone()),
    );
    let mut ada = browser_sign_in(&app, "okta").await;
    let state = begin_link(&app, &mut ada, "default").await;
    *github.ends_sessions.lock().unwrap() = Some(tdb.pool.clone());
    let callback = format!("/v1/auth/callback?code=good-code&state={state}");
    let resp = call(&app, &mut ada, "GET", &callback, None).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(github.token_calls.load(Ordering::SeqCst), 1);
    assert_eq!(pg.pinned("default", "1001").await.unwrap(), None);
    tdb.cleanup().await;
}
