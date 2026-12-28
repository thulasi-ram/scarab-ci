//! The sign-in log as the server writes and reads it: who signed in and out
//! through which provider, why a sign-in was refused, how a flood of refusals
//! is counted, and who may read it at `GET /v1/sign-ins`.
//!
//! The real router on in-memory stores. Two tests need Postgres and skip when
//! `SCARAB_TEST_DATABASE_URL` is unset: linked accounts, and the sweep. The
//! login provider's token endpoint is a closed port on this host, so an
//! exchange fails at once.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_identity::{
    ApiTokenStore, FoldedPasskey, IdentityStore, LoginKind, Placeholder, Principal, PrincipalToken,
    PrincipalTokenKind, ProviderIdentity, Role, Scope, SignInLog, SignInRecord, SignInRefusal,
};
use scarab_server::config::OAuthConfig;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::retention::sweep_sign_ins;
use scarab_server::{flush_sign_ins, router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, InMemoryApiTokens, InMemoryDb, InMemoryObjectStore,
    InMemorySessions,
};

use crate::common::fresh_pg;

const HOUR: i64 = 60 * 60 * 1000;

struct World {
    st: AppState,
    app: axum::Router,
    clock: Arc<FakeClock>,
    log: Arc<InMemorySessions>,
}

/// A server whose session store holds the log. `auth` takes the codes of an
/// unnamed login.
fn world(auth: FakeAuthenticator, extra: impl FnOnce(AppState) -> AppState) -> World {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let logs = LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone());
    let log = Arc::new(InMemorySessions::new());
    let st = extra(
        AppState::new(db, clock.clone(), Arc::new(logs))
            .with_auth(Arc::new(auth), log.clone())
            .with_sign_ins(log.clone()),
    );
    World {
        app: router(st.clone()),
        st,
        clock,
        log,
    }
}

/// A login provider whose token endpoint nobody answers. With `login` false,
/// accounts on it are only linked.
fn provider(id: &str, login: bool) -> Arc<OAuthAuthenticator> {
    let base = "http://127.0.0.1:1";
    Arc::new(OAuthAuthenticator::new(OAuthConfig {
        client_id: "cid".into(),
        client_secret: "sekret".into(),
        authorize_url: format!("{base}/authorize"),
        token_url: format!("{base}/token"),
        userinfo_url: format!("{base}/user"),
        oidc_issuer: None,
        scopes: "read:user".into(),
        owners: vec![],
        provider_id: id.into(),
        unqualified_ids: false,
        name: id.into(),
        forge_url: None,
        login,
    }))
}

fn principal(subject: &str, role: Role) -> Principal {
    Principal::unpinned(subject, None, vec![role])
}

impl World {
    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// The browser comes back from the provider, with the cookie its login
    /// set.
    async fn callback(&self, query: &str, cookie: Option<&str>) -> StatusCode {
        let mut req = Request::builder().uri(format!("/v1/auth/callback?{query}"));
        if let Some(c) = cookie {
            req = req.header("cookie", format!("scarab_oauth_state={c}"));
        }
        self.send(req.body(Body::empty()).unwrap()).await.0
    }

    async fn api_login(&self, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/auth/login")
            .header("content-type", "application/json");
        self.send(req.body(Body::from(body.to_string())).unwrap())
            .await
    }

    /// The session of who `code` signs in.
    async fn session(&self, code: &str) -> String {
        let (st, body) = self.api_login(json!({ "credential": code })).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        body["session"].as_str().unwrap().to_string()
    }

    async fn read(&self, bearer: &str, query: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .uri(format!("/v1/sign-ins{query}"))
            .header("authorization", format!("Bearer {bearer}"));
        self.send(req.body(Body::empty()).unwrap()).await
    }

    /// The log as `(kind, reason, provider, login kind, count)`, oldest first.
    fn written(&self) -> Vec<(String, String, String, String, i32)> {
        let text = |t: &Option<String>| t.clone().unwrap_or_else(|| "-".into());
        let row = |r: &SignInRecord| {
            (
                r.kind.clone(),
                text(&r.reason),
                text(&r.provider),
                text(&r.login_kind),
                r.count,
            )
        };
        self.log.sign_ins().iter().map(row).collect()
    }
}

/// Each way a sign-in is refused leaves its own reason, under a provider the
/// server knows. Kills: a provider name taken from the caller's cookie, and a
/// failed account link or a mistyped request recorded as a sign-in.
#[tokio::test]
async fn each_refusal_is_recorded_with_its_reason() {
    let w = world(FakeAuthenticator::new(), |st| {
        st.with_oauth_login(provider("github", true))
            .with_oauth_login(provider("forgejo", false))
    });
    let unauthorized = StatusCode::UNAUTHORIZED;
    let bad = StatusCode::BAD_REQUEST;
    for (query, cookie, want) in [
        (
            "error=access_denied&state=s1",
            Some("s1.verifier.nonce.github"),
            bad,
        ),
        ("code=c&state=s1", None, unauthorized),
        (
            "code=c&state=s1",
            Some("other.verifier.nonce.github"),
            unauthorized,
        ),
        (
            "code=c&state=s1",
            Some("other.verifier.nonce.made-up"),
            unauthorized,
        ),
        ("code=c&state=s1", Some("s1.verifier.nonce.forgejo"), bad),
        (
            "code=c&state=s1",
            Some("s1.verifier.nonce.github"),
            unauthorized,
        ),
        // No sign-in: a request with nothing in it, and an account link.
        ("", None, bad),
        (
            "code=c&state=s1",
            Some("other.verifier.nonce.github.link"),
            unauthorized,
        ),
    ] {
        assert_eq!(w.callback(query, cookie).await, want, "{query} {cookie:?}");
    }
    let named = |p: &str| json!({ "credential": "c", "provider": p });
    assert_eq!(w.api_login(named("forgejo")).await.0, bad);
    assert_eq!(w.api_login(named("made-up")).await.0, bad);
    assert_eq!(
        w.api_login(json!({ "credential": "c", "provider": "github" }))
            .await
            .0,
        unauthorized
    );

    let row = |reason: &str, provider: &str, login: &str| {
        let [k, r, p, l] = ["refused", reason, provider, login].map(str::to_string);
        (k, r, p, l, 1)
    };
    assert_eq!(
        w.written(),
        [
            row("provider_denied", "github", "browser"),
            row("no_login_started", "-", "browser"),
            row("state_mismatch", "github", "browser"),
            row("state_mismatch", "-", "browser"),
            row("link_only_provider", "forgejo", "browser"),
            row("provider_failed", "github", "browser"),
            row("link_only_provider", "forgejo", "api"),
            row("provider_failed", "github", "api"),
        ]
    );
    assert!(w.log.sign_ins().iter().all(|r| r.principal_id.is_none()));
}

/// Anyone can have a sign-in refused, so a flood writes ten rows an hour and
/// one with the rest. Kills: a row for each, a count lost when the hour ends or
/// the server stops, and a count written again.
#[tokio::test]
async fn a_flood_of_refusals_is_counted() {
    let w = world(FakeAuthenticator::new(), |st| st);
    let refuse = |n: usize| {
        let w = &w;
        async move {
            for _ in 0..n {
                let (st, _) = w.api_login(json!({ "credential": "nobody" })).await;
                assert_eq!(st, StatusCode::UNAUTHORIZED);
            }
        }
    };
    let counts = || w.log.sign_ins().iter().map(|r| r.count).collect::<Vec<_>>();

    refuse(12).await;
    flush_sign_ins(&w.st, false).await;
    assert_eq!(counts(), [1; 10], "the hour is not over");
    // The next refusal closes an hour that is over, before its own row.
    w.clock.advance(HOUR);
    refuse(1).await;
    assert_eq!(counts()[10..], [2, 1]);
    assert_eq!(w.log.sign_ins()[10].at, 1_000, "when the last of them was");

    refuse(12).await;
    w.clock.advance(HOUR);
    flush_sign_ins(&w.st, false).await;
    flush_sign_ins(&w.st, true).await;
    assert_eq!(counts()[21..], [3]);

    refuse(11).await;
    flush_sign_ins(&w.st, true).await;
    assert_eq!(counts()[32..], [1]);
    assert_eq!(counts().iter().sum::<i32>(), 12 + 1 + 12 + 11);
}

/// Only a global administrator reads the log, newest first, a page at a time,
/// and finds a person under the account linked into theirs too. Kills: a read by
/// an org's member or an API token, whoever owns it, and a page that ends or
/// goes on wrongly.
#[tokio::test]
async fn a_global_administrator_reads_the_log() {
    // Folding one person into another is a transaction of the real store.
    let Some((tdb, ids)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let account = |provider: &str, handle: &str| ProviderIdentity {
        provider: provider.into(),
        external_id: format!("id-of-{handle}"),
        handle: handle.into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let (github, forgejo) = (account("github", "amy"), account("forgejo", "amy-dev"));
    let amy = ids
        .sign_in(&github, "github:amy", Placeholder::Never, 1)
        .await
        .unwrap();
    let dev = ids
        .sign_in(&forgejo, "forgejo:amy-dev", Placeholder::Never, 1)
        .await
        .unwrap();
    let tokens = Arc::new(InMemoryApiTokens::default());
    let auth = FakeAuthenticator::new()
        .with_credential("root", principal("root", Role::Owner))
        .with_credential("amy", principal(&amy.id, Role::Admin))
        .with_credential("amy-dev", principal(&dev.id, Role::Viewer));
    let w = world(auth, |st| {
        st.with_identities(ids.clone())
            .with_api_tokens(tokens.clone())
    });
    let root = w.session("root").await;
    w.session("amy-dev").await;
    let mine = w.session("amy").await;
    ids.link(&amy.id, &forgejo, 2, &FoldedPasskey::Unproven)
        .await
        .unwrap();
    let logout = Request::builder()
        .method("POST")
        .uri("/v1/auth/logout")
        .header("authorization", format!("Bearer {mine}"));
    let (st, _) = w.send(logout.body(Body::empty()).unwrap()).await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let viewer = w.session("amy-dev").await;
    assert_eq!(w.read(&viewer, "").await.0, StatusCode::FORBIDDEN);
    let plaintext = "scarab_pat_of_an_owner_0123456789abcdef";
    let token = PrincipalToken {
        id: "t1".into(),
        name: "audit".into(),
        owner_subject: "root".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Owner,
        expires_at: 100 * HOUR,
        created_by: "root".into(),
        created_at: 1,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    tokens
        .put(&token, &token.stored_hash(plaintext))
        .await
        .unwrap();
    assert_eq!(w.read(plaintext, "").await.0, StatusCode::FORBIDDEN);

    let kinds = |page: &Value| -> Vec<String> {
        let rows = page["sign_ins"].as_array().unwrap().iter();
        rows.map(|r| r["kind"].as_str().unwrap().to_string())
            .collect()
    };
    let (st, page) = w.read(&root, "?person=github:amy&limit=2").await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(kinds(&page), ["signed_in", "signed_out"]);
    let out = &page["sign_ins"][1];
    assert_eq!(out["person"]["handle"], "github:amy", "{out}");
    assert_eq!(out["login_kind"], "api");
    let before = page["next_before"].as_i64().expect("a next page");
    let next = format!("?person=github:amy&limit=2&before={before}");
    let (_, page) = w.read(&root, &next).await;
    assert_eq!(kinds(&page), ["signed_in", "signed_in"]);
    assert_eq!(page["sign_ins"][0]["session_hash"], out["session_hash"]);
    assert!(page["next_before"].is_null(), "{page}");

    let (_, page) = w.read(&root, "?kind=signed_out").await;
    assert_eq!(kinds(&page), ["signed_out"]);
    for wrong in ["?kind=signed-out", "?perso=amy"] {
        assert_eq!(w.read(&root, wrong).await.0, StatusCode::BAD_REQUEST);
    }
    tdb.cleanup().await;
}

/// On Postgres, with more old records than one batch reads. Kills: a sweep that
/// deletes nothing or stops after its first batch, one that takes a record
/// inside the period, and one that runs without the retention lease.
#[tokio::test]
async fn the_sweep_deletes_every_old_record_on_one_replica() {
    let Some((tdb, db)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    const DAY: i64 = 24 * HOUR;
    let (now, kept_for) = (1_000 * DAY, 400 * DAY);
    let refused =
        |at| SignInRecord::refused(SignInRefusal::CodeRefused, None, LoginKind::Api, 1, at);
    sqlx::query(
        "INSERT INTO sign_ins (at, kind) SELECT $1::bigint, 'refused' FROM generate_series(1, 1001)",
    )
    .bind(now - kept_for - 1)
    .execute(&tdb.pool)
    .await
    .unwrap();
    for at in [now - kept_for, now] {
        db.append_refused(&refused(at)).await.unwrap();
    }
    let left = || async {
        sqlx::query_scalar::<_, i64>("SELECT at FROM sign_ins ORDER BY seq")
            .fetch_all(&tdb.pool)
            .await
            .unwrap()
    };
    let clock: Arc<dyn scarab_engine::Clock> = Arc::new(FakeClock::new(now));
    let swept = sweep_sign_ins(&*db, &*db, &clock, "server-1", kept_for).await;
    assert_eq!(swept, Ok(1_001));
    assert_eq!(left().await, [now - kept_for, now]);
    let other = sweep_sign_ins(&*db, &*db, &clock, "server-2", 0).await;
    assert_eq!(other, Ok(0), "server-1 holds the lease");
    assert_eq!(left().await.len(), 2);
    tdb.cleanup().await;
}
