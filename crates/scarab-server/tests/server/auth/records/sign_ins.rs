//! The sign-in log as the server writes and reads it: who signed in and out
//! through which provider, who ended whose sessions, why a sign-in was refused,
//! how a flood of refusals is counted, and who may read it at
//! `GET /v1/sign-ins`.
//!
//! The real router on in-memory stores. Four tests need Postgres and skip when
//! `SCARAB_TEST_DATABASE_URL` is unset: linked accounts, and the sweeps. The
//! login provider's token endpoint is a closed port on this host, so an
//! exchange fails at once.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::http::{HeaderName, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_engine::ports::RetentionPeriods;
use scarab_identity::{
    ApiTokenStore, FoldedPasskey, IdentityStore, LoginKind, Placeholder, Principal, PrincipalToken,
    PrincipalTokenKind, ProviderIdentity, Role, Scope, SignInLog, SignInRecord, SignInRefusal,
};
use scarab_server::config::{ClientAddresses, OAuthConfig};
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::retention::{
    sweep_ended_tokens, sweep_expired_sessions, sweep_sign_ins, GcConfig, RetentionConfig,
    SignInRetention, StepUpStores, Sweeper, CREDENTIAL_SWEEP_BATCH, ENDED_TOKEN_KEPT_MS,
};
use scarab_server::{flush_sign_ins, router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeSecrets, InMemoryApiTokens, InMemoryDb, InMemoryObjectStore,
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

/// An Owner's API token, stored in `tokens`.
async fn api_token(tokens: &InMemoryApiTokens, owner: &str) -> &'static str {
    let plaintext = "scarab_pat_of_an_owner_0123456789abcdef";
    let token = token(owner, 100 * HOUR);
    tokens
        .put(&token, &token.stored_hash(plaintext))
        .await
        .unwrap();
    plaintext
}

fn token(owner: &str, expires_at: i64) -> PrincipalToken {
    PrincipalToken {
        id: format!("t-{expires_at}"),
        name: "audit".into(),
        owner_subject: owner.into(),
        scope: Scope::Org("acme".into()),
        role: Role::Owner,
        expires_at,
        created_by: owner.into(),
        created_at: 1,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    }
}

impl World {
    async fn call(&self, method: &str, uri: &str, bearer: &str) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {bearer}"));
        self.send(req.body(Body::empty()).unwrap()).await
    }

    /// Which of `sessions` still sign their person in.
    async fn live<'s>(&self, sessions: &[&'s str]) -> Vec<&'s str> {
        let mut live = Vec::new();
        for session in sessions {
            if self.call("GET", "/v1/me", session).await.0 == StatusCode::OK {
                live.push(*session);
            }
        }
        live
    }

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

/// `10.0.0.0/8` is the ingress, which names the client in `X-Real-IP`.
fn behind_an_ingress() -> ClientAddresses {
    ClientAddresses::from_header(HeaderName::from_static("x-real-ip"), ["10.0.0.0/8"]).unwrap()
}

/// Off, an address is kept nowhere. On, a sign-in and a refused one have it
/// whole. Kills: the setting on by default, or forgotten; an IPv6 address cut to
/// its /64, as the limits count it; a header believed from a peer that is not the
/// proxy, so that a client picks its address; the record of several refused
/// sign-ins, or a sign-out, with the address of one client.
#[tokio::test]
async fn a_sign_in_keeps_the_address_only_when_asked() {
    for keep in [false, true] {
        let auth = FakeAuthenticator::new()
            .with_credential("root", principal("root", Role::Owner))
            .with_credential("amy", principal("amy", Role::Viewer));
        let w = world(auth, |st| {
            st.with_client_addresses(match keep {
                true => behind_an_ingress().recorded(),
                false => behind_an_ingress(),
            })
        });
        let from = |peer: &str, header: &str, code: &str| {
            let req = Request::builder()
                .method("POST")
                .uri("/v1/auth/login")
                .header("content-type", "application/json")
                .header("x-real-ip", header)
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
            req.body(Body::from(json!({ "credential": code }).to_string()))
                .unwrap()
        };
        let client = "2001:db8:1:2:3:4:5:6";
        let (_, root) = w.send(from("10.0.0.7:9", client, "root")).await;
        let root = root["session"].as_str().unwrap();
        // Not the ingress: what it writes in the header says nothing.
        let (_, amy) = w.send(from("192.0.2.7:9", client, "amy")).await;
        let amy = amy["session"].as_str().unwrap();
        w.call("POST", "/v1/auth/logout", amy).await;
        for n in 1..=12 {
            let (st, _) = w
                .send(from("10.0.0.7:9", &format!("203.0.113.{n}"), "nobody"))
                .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        flush_sign_ins(&w.st, true).await;

        let (st, page) = w.read(root, "").await;
        assert_eq!(st, StatusCode::OK, "{page}");
        let mut got: Vec<(&str, i64, Option<&str>)> = page["sign_ins"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["kind"].as_str().unwrap(),
                    r["count"].as_i64().unwrap(),
                    r.get("client_address").map(|a| a.as_str().unwrap()),
                )
            })
            .collect();
        got.reverse();
        let refused: Vec<String> = (1..=10).map(|n| format!("203.0.113.{n}")).collect();
        let kept = |address| keep.then_some(address);
        let mut want = vec![
            ("signed_in", 1, kept(client)),
            ("signed_in", 1, kept("192.0.2.7")),
            ("signed_out", 1, None),
        ];
        want.extend(refused.iter().map(|a| ("refused", 1, kept(a.as_str()))));
        want.push(("refused", 2, None));
        assert_eq!(got, want, "recorded: {keep}");
    }
}

/// Anybody can ask, since nobody is signed in on that page. Kills: a link that
/// needs a session, and one shown by an install that named none.
#[tokio::test]
async fn the_sign_in_page_links_to_the_notice_that_was_set() {
    let notice = "https://acme.example/privacy";
    for (set, want) in [
        (None, json!({})),
        (
            Some(notice.to_string()),
            json!({ "privacy_notice_url": notice }),
        ),
    ] {
        let w = world(FakeAuthenticator::new(), |st| st.with_privacy_notice(set));
        let req = Request::builder().uri("/v1/auth/sign-in-page");
        let (st, body) = w.send(req.body(Body::empty()).unwrap()).await;
        assert_eq!((st, body), (StatusCode::OK, want));
    }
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
    let plaintext = api_token(&tokens, "root").await;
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

    // A session of the linked account is hers: its others are too, and she is
    // who ended them.
    w.session("amy").await;
    w.session("amy-dev").await;
    let others = "/v1/me/sessions/others";
    let (st, body) = w.call("DELETE", others, &viewer).await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "ended": 3 })));
    // Ended by handle: the linked account's session goes too.
    let end = "/v1/principals/github:amy/sessions";
    let (st, body) = w.call("DELETE", end, &root).await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "ended": 1 })));
    assert_eq!(w.read(&viewer, "").await.0, StatusCode::UNAUTHORIZED);
    let nobody = "/v1/principals/github:nobody/sessions";
    let (st, _) = w.call("DELETE", nobody, &root).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (_, page) = w.read(&root, "?person=github:amy&kind=ended").await;
    assert_eq!(kinds(&page), ["ended"; 4]);
    assert_eq!(page["sign_ins"][0]["ended_by"]["id"], "root", "{page}");
    assert_eq!(page["sign_ins"][1]["ended_by"]["id"], *amy.id, "{page}");
    tdb.cleanup().await;
}

/// A person ends their other sessions, and a global administrator somebody's.
/// Kills: the session in use ended with the others; one that expired at that
/// moment counted or recorded; a session of somebody else ended; an API token
/// that signs its owner out everywhere; a caller who is no administrator; an
/// answer that says more than how many; and a record that names the wrong
/// person or leaves out who did it.
#[tokio::test]
async fn sessions_end_from_outside_with_a_record_of_who_did_it() {
    let tokens = Arc::new(InMemoryApiTokens::default());
    let auth = FakeAuthenticator::new()
        .with_credential("root", principal("root", Role::Owner))
        .with_credential("amy", principal("amy", Role::Viewer))
        .with_credential("bob", principal("bob", Role::Viewer));
    let w = world(auth, |st| st.with_api_tokens(tokens.clone()));
    w.session("amy").await;
    // The session's whole life: it expires now.
    w.clock.advance(24 * HOUR);
    let here = w.session("amy").await;
    let (phone, laptop) = (w.session("amy").await, w.session("amy").await);
    let (bob, root) = (w.session("bob").await, w.session("root").await);
    let all = [&*here, &*phone, &*laptop, &*bob, &*root];
    let before = w.log.sign_ins().len();
    let ended = |n: u64| (StatusCode::OK, json!({ "ended": n }));
    let (others, of_amy) = ("/v1/me/sessions/others", "/v1/principals/amy/sessions");

    let token = api_token(&tokens, "root").await;
    for (uri, caller) in [(others, token), (of_amy, token), (of_amy, &*bob)] {
        let (st, body) = w.call("DELETE", uri, caller).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{uri}: {body}");
    }
    assert_eq!(w.live(&all).await, all);

    assert_eq!(w.call("DELETE", others, &here).await, ended(2));
    assert_eq!(w.live(&all).await, [&*here, &*bob, &*root]);
    assert_eq!(w.call("DELETE", others, &here).await, ended(0));
    assert_eq!(w.call("DELETE", of_amy, &root).await, ended(1));
    assert_eq!(w.call("DELETE", of_amy, &root).await, ended(0));
    // All of one's own includes the one in use.
    let of_root = "/v1/principals/root/sessions";
    assert_eq!(w.call("DELETE", of_root, &root).await, ended(1));
    assert_eq!(w.live(&all).await, [&*bob]);

    let log = w.log.sign_ins();
    let who = |r: &SignInRecord| (r.kind.clone(), r.principal_id.clone(), r.ended_by.clone());
    let row = |of: &str, by: &str| {
        let (of, by) = (Some(of.to_string()), Some(by.to_string()));
        ("ended".to_string(), of, by)
    };
    assert_eq!(
        log[before..].iter().map(who).collect::<Vec<_>>(),
        [
            row("amy", "amy"),
            row("amy", "amy"),
            row("amy", "root"),
            row("root", "root")
        ]
    );
}

/// Store `count` sessions that expired at `at`.
async fn sessions_until(pool: &sqlx::PgPool, at: i64, count: i64) {
    sqlx::query(
        "INSERT INTO sessions (id, principal, csrf, expires_at)
         SELECT encode(sha256(($1::bigint || '-' || n)::bytea), 'hex'),
                '{\"subject\":\"amy\"}', '', $1::bigint
           FROM generate_series(1, $2::bigint) n",
    )
    .bind(at)
    .bind(count)
    .execute(pool)
    .await
    .unwrap();
}

/// How many sessions and API tokens are stored.
async fn stored(pool: &sqlx::PgPool) -> (i64, i64) {
    let count = "SELECT (SELECT count(*) FROM sessions), (SELECT count(*) FROM api_tokens)";
    sqlx::query_as(count).fetch_one(pool).await.unwrap()
}

/// The task the server starts, on Postgres. It also deletes the sent messages of
/// old Runs. Kills: a sweep of sessions, of API tokens or of sent messages that
/// nothing calls.
#[tokio::test]
async fn the_retention_task_deletes_expired_sessions_and_old_tokens() {
    let Some((tdb, db)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let now = 1_000 * 24 * HOUR;
    sessions_until(&tdb.pool, now, 1).await;
    let old = token("amy", now - ENDED_TOKEN_KEPT_MS);
    db.put(&old, "hash").await.unwrap();
    assert_eq!(stored(&tdb.pool).await, (1, 1));
    sqlx::raw_sql(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at)
         VALUES ('old', 'succeeded', 1, 1, 1, 1);
         INSERT INTO outbox (run_id, kind, payload, idempotency_key, created_at, dispatched_at)
         VALUES ('old', 'launch_step', '{}', 'k', 1, 1)",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    let messages = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbox")
            .fetch_one(&tdb.pool)
            .await
            .unwrap()
    };
    assert_eq!(messages().await, 1);

    let dir = tempfile::tempdir().unwrap();
    let storage = scarab_storage_s3::S3Storage::local(dir.path().to_str().unwrap()).unwrap();
    let storage = Arc::new(storage);
    let task = Sweeper {
        db: db.clone(),
        cas: storage.clone(),
        store: storage,
        file_deletions: db.clone(),
        clock: Arc::new(FakeClock::new(now)),
        owner: "server-1".into(),
        cfg: RetentionConfig {
            logs: RetentionPeriods::flat(HOUR),
            artifacts: RetentionPeriods::flat(HOUR),
            secret_inputs: RetentionPeriods::flat(HOUR),
            webhook_delivery_ttl_ms: HOUR,
        },
        gc: GcConfig {
            workspace_ttl_ms: HOUR,
            grace_ms: HOUR,
            depot_wait_ms: 0,
        },
        depot: None,
        plugins: db.clone(),
        delegated_calls: db.clone(),
        frame_sessions: db.clone(),
        connection_secrets: Arc::new(FakeSecrets::new()),
        step_up: StepUpStores {
            challenges: db.clone(),
            confirmations: db.clone(),
            events: db.clone(),
        },
        step_pods: None,
        oauth: None,
        github_apps: db.clone(),
        sign_ins: SignInRetention {
            log: db.clone(),
            ttl_ms: HOUR,
        },
        sessions: db.clone(),
        api_tokens: db.clone(),
    }
    .spawn(Duration::from_secs(3_600));
    let gone = async {
        while stored(&tdb.pool).await != (0, 0) || messages().await != 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(30), gone).await;
    let left = (stored(&tdb.pool).await, messages().await);
    assert!(gone.is_ok(), "left: {left:?}");
    task.abort();
    let _ = task.await;
    tdb.cleanup().await;
}

/// On Postgres, with more expired sessions than one batch. Kills: a sweep that
/// stops after its first batch or runs without the retention lease, a token
/// deleted before its 30 days are over, and one kept after them.
#[tokio::test]
async fn the_sweeps_delete_expired_sessions_and_tokens_that_ended_30_days_ago() {
    let Some((tdb, db)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let now = 1_000 * 24 * HOUR;
    sessions_until(&tdb.pool, now + 1, 1).await;
    sessions_until(&tdb.pool, now, i64::from(CREDENTIAL_SWEEP_BATCH) + 1).await;
    let long_ago = now - ENDED_TOKEN_KEPT_MS;
    for expires_at in [long_ago, long_ago + 1, now + 1, i64::MAX, now + 2, now + 3] {
        let token = token("amy", expires_at);
        db.put(&token, &token.id).await.unwrap();
    }
    for (expires_at, revoked_at) in [(now + 2, long_ago), (now + 3, long_ago + 1)] {
        let id = token("amy", expires_at).id;
        assert!(db.revoke(&id, revoked_at, None).await.unwrap());
    }

    let clock: Arc<dyn scarab_engine::Clock> = Arc::new(FakeClock::new(now));
    let swept = sweep_expired_sessions(&*db, &*db, &clock, "server-1").await;
    assert_eq!(swept, Ok(u64::from(CREDENTIAL_SWEEP_BATCH) + 1));
    assert_eq!(stored(&tdb.pool).await.0, 1, "the live one");
    let swept = sweep_ended_tokens(&*db, &*db, &clock, "server-1").await;
    assert_eq!(swept, Ok(2));
    let mut left: Vec<i64> = sqlx::query_scalar("SELECT expires_at FROM api_tokens")
        .fetch_all(&tdb.pool)
        .await
        .unwrap();
    left.sort();
    assert_eq!(left, [long_ago + 1, now + 1, now + 3, i64::MAX]);

    let later: Arc<dyn scarab_engine::Clock> = Arc::new(FakeClock::new(now + 1));
    for swept in [
        sweep_expired_sessions(&*db, &*db, &later, "server-2").await,
        sweep_ended_tokens(&*db, &*db, &later, "server-2").await,
    ] {
        assert_eq!(swept, Ok(0), "server-1 holds the lease");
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
