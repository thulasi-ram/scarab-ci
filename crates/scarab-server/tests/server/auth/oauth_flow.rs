//! Browser + API OAuth/OIDC login flow (ADR-0049 C1 and its hardening
//! amendment) against a stub provider served over real HTTP — the provider is
//! the one true external here, so it is a real server with a real RSA key, not
//! a mock object.
//!
//! Covered: the redirect carries client_id/redirect_uri/state **and the PKCE
//! S256 challenge**, planting the flow cookie; the callback verifies the state
//! echo, replays the `code_verifier`, exchanges the code, and mints the session
//! and CSRF cookies; a forged state is rejected; a **verified `id_token`** is the
//! identity and beats userinfo; an invalid one (forged signature, wrong `aud`,
//! wrong `iss`, expired, wrong/missing `nonce`) fails the login and NEVER falls
//! back to userinfo; a provider that returns no `id_token` (the GitHub shape)
//! still logs in via userinfo; the owners allowlist maps roles by subject or by
//! VERIFIED email only.

use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use base64::Engine;
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use scarab_server::config::OAuthConfig;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeClock, InMemoryDb, InMemoryIdentities, InMemoryObjectStore, InMemorySessions,
};

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The provider's signing material. Generated once per test binary (RSA keygen
/// is expensive): the published key, plus a `rogue` key the JWKS never
/// publishes — a token signed with it is a forged signature under a known `kid`.
struct SigningKeys {
    kid: String,
    private_pem: String,
    rogue_pem: String,
    n: String,
    e: String,
}

fn keys() -> &'static SigningKeys {
    static KEYS: OnceLock<SigningKeys> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut rng = getrandom::SysRng;
        let private = rsa::PrivateKey::new(&mut rng, 2048).unwrap();
        let rogue = rsa::PrivateKey::new(&mut rng, 2048).unwrap();
        let public = private.to_public_key();
        SigningKeys {
            kid: "idp-key-1".into(),
            private_pem: private.to_pkcs8_pem(LineEnding::LF).unwrap().to_string(),
            rogue_pem: rogue.to_pkcs8_pem(LineEnding::LF).unwrap().to_string(),
            n: b64url(&public.n_bytes()),
            e: b64url(&public.e_bytes()),
        }
    })
}

/// How the stub shapes the `id_token` it returns. The default is a *valid* one;
/// every rejection case is one field bent away from it.
#[derive(Clone)]
struct IdToken {
    /// An opaque per-client subject — what a real OIDC issuer hands out.
    sub: String,
    /// `None` = the stub's own base URL (the honest issuer).
    iss: Option<String>,
    aud: String,
    /// Seconds from now; negative = already expired.
    exp_in: i64,
    nonce: Option<String>,
    email: Option<String>,
    email_verified: Option<serde_json::Value>,
    /// Sign with the key the JWKS does not publish.
    rogue_signature: bool,
    /// The JOSE header verbatim, for shapes `jsonwebtoken::Header` cannot
    /// hold (a non-string custom field, `alg: none`). `None` = an RS256
    /// header naming the published key.
    header: Option<serde_json::Value>,
    /// Claims set (`Some`) or removed (`None`) after the others, for shapes
    /// the fields above cannot make: no `iss`, a numeric `aud`, an `azp`.
    claims: Vec<(&'static str, Option<serde_json::Value>)>,
}

impl Default for IdToken {
    fn default() -> Self {
        Self {
            sub: "8f3c-opaque-uuid".into(),
            iss: None,
            aud: "cid".into(),
            exp_in: 600,
            nonce: None,
            email: None,
            email_verified: None,
            rogue_signature: false,
            header: None,
            claims: Vec::new(),
        }
    }
}

fn sign_id_token(spec: &IdToken, issuer: &str) -> String {
    let k = keys();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mut claims = serde_json::json!({
        "iss": spec.iss.clone().unwrap_or_else(|| issuer.to_string()),
        "aud": spec.aud.clone(),
        "sub": spec.sub.clone(),
        "iat": now,
        "exp": now + spec.exp_in,
        "name": "Ada Lovelace",
    });
    if let Some(nonce) = &spec.nonce {
        claims["nonce"] = serde_json::json!(nonce);
    }
    if let Some(email) = &spec.email {
        claims["email"] = serde_json::json!(email);
    }
    if let Some(verified) = &spec.email_verified {
        claims["email_verified"] = verified.clone();
    }
    for (name, value) in &spec.claims {
        match value {
            Some(v) => claims[*name] = v.clone(),
            None => {
                claims.as_object_mut().unwrap().remove(*name);
            }
        }
    }
    let pem = if spec.rogue_signature {
        &k.rogue_pem
    } else {
        &k.private_pem
    };
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
    let Some(raw) = &spec.header else {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some(k.kid.clone());
        return jsonwebtoken::encode(&header, &claims, &key).unwrap();
    };
    let signing_input = format!(
        "{}.{}",
        b64url(raw.to_string().as_bytes()),
        b64url(claims.to_string().as_bytes())
    );
    // An unsigned token (`alg: none`) carries an empty signature segment.
    let signature = if raw["alg"] == "none" {
        String::new()
    } else {
        jsonwebtoken::crypto::sign(
            signing_input.as_bytes(),
            &key,
            jsonwebtoken::Algorithm::RS256,
        )
        .unwrap()
    };
    format!("{signing_input}.{signature}")
}

/// A running stub provider: exchanges the fixed code `good-code`, knows one
/// forge user (`alice`) at userinfo, publishes an OIDC discovery doc + JWKS, and
/// records what it was actually sent.
#[derive(Clone)]
struct Provider {
    base: String,
    /// `None` = plain OAuth2: no `id_token` at all (the GitHub shape).
    id_token: Arc<Mutex<Option<IdToken>>>,
    /// The `code_verifier` seen at `/token`, per exchange (`None` = absent).
    verifiers: Arc<Mutex<Vec<Option<String>>>>,
    /// The `redirect_uri` seen at `/token`, per exchange, still form-encoded.
    redirect_uris: Arc<Mutex<Vec<Option<String>>>>,
    /// How often userinfo was consulted — `0` is how "no silent fallback" is
    /// proven rather than asserted.
    userinfo_hits: Arc<Mutex<usize>>,
    /// What userinfo answers: GitHub's `/user` shape — an immutable numeric
    /// `id` beside the renameable `login`. Swapped mid-test to stage a rename
    /// or a recycled login (ADR-0069).
    user: Arc<Mutex<serde_json::Value>>,
}

/// Read one field out of an `application/x-www-form-urlencoded` body.
fn form_field(body: &str, name: &str) -> Option<String> {
    body.split('&')
        .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
        .map(str::to_string)
}

async fn provider(id_token: Option<IdToken>) -> Provider {
    // Generate the RSA keys now, off the runtime, so the first `/token` request
    // does not pay for them while the server under test waits on its timeout.
    tokio::task::spawn_blocking(keys).await.unwrap();
    // Bind first: the issuer URL is part of the id_token the same server signs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let p = Provider {
        base: base.clone(),
        id_token: Arc::new(Mutex::new(id_token)),
        verifiers: Arc::new(Mutex::new(Vec::new())),
        redirect_uris: Arc::new(Mutex::new(Vec::new())),
        userinfo_hits: Arc::new(Mutex::new(0)),
        user: Arc::new(Mutex::new(
            serde_json::json!({ "id": 1001, "login": "alice", "name": "Alice A" }),
        )),
    };

    let token_p = p.clone();
    let info_p = p.clone();
    let disco_base = base.clone();
    let app = axum::Router::new()
        .route(
            "/token",
            post(move |body: String| {
                let p = token_p.clone();
                async move {
                    assert!(body.contains("grant_type=authorization_code"), "{body}");
                    p.verifiers
                        .lock()
                        .unwrap()
                        .push(form_field(&body, "code_verifier"));
                    p.redirect_uris
                        .lock()
                        .unwrap()
                        .push(form_field(&body, "redirect_uri"));
                    if !body.contains("code=good-code") {
                        return (StatusCode::BAD_REQUEST, "bad code").into_response();
                    }
                    let mut token =
                        serde_json::json!({ "access_token": "at-1", "token_type": "bearer" });
                    let spec = p.id_token.lock().unwrap().clone();
                    if let Some(spec) = spec {
                        token["id_token"] =
                            serde_json::Value::String(sign_id_token(&spec, &p.base));
                    }
                    axum::Json(token).into_response()
                }
            }),
        )
        .route(
            "/user",
            get(move |headers: axum::http::HeaderMap| {
                let p = info_p.clone();
                async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer at-1")
                    );
                    *p.userinfo_hits.lock().unwrap() += 1;
                    let user = p.user.lock().unwrap().clone();
                    axum::Json(user)
                }
            }),
        )
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let base = disco_base.clone();
                async move {
                    axum::Json(serde_json::json!({
                        "issuer": base.clone(),
                        "jwks_uri": format!("{base}/jwks.json"),
                        "id_token_signing_alg_values_supported": ["RS256"],
                    }))
                }
            }),
        )
        .route(
            "/jwks.json",
            get(|| async {
                let k = keys();
                axum::Json(serde_json::json!({ "keys": [{
                    "kty": "RSA", "use": "sig", "alg": "RS256",
                    "kid": k.kid.clone(), "n": k.n.clone(), "e": k.e.clone(),
                }] }))
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    p
}

/// An app wired to `p`. `oidc` = configure the issuer, i.e. OIDC mode where a
/// returned `id_token` is verified and authoritative.
fn app_for(p: &Provider, owners: Vec<String>, oidc: bool) -> axum::Router {
    app_with(p, owners, oidc, |st| st)
}

/// [`app_for`] with a last say over the state (e.g. a UI URL).
fn app_with(
    p: &Provider,
    owners: Vec<String>,
    oidc: bool,
    tweak: impl FnOnce(AppState) -> AppState,
) -> axum::Router {
    app_on(p, &Accounts::default(), owners, oidc, tweak)
}

/// What a server keeps about people in its database: two apps on the same
/// `Accounts` are one server before and after a restart.
#[derive(Default)]
struct Accounts {
    sessions: Arc<InMemorySessions>,
    identities: Arc<InMemoryIdentities>,
}

/// [`app_with`] on `accounts`.
fn app_on(
    p: &Provider,
    accounts: &Accounts,
    owners: Vec<String>,
    oidc: bool,
    tweak: impl FnOnce(AppState) -> AppState,
) -> axum::Router {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let login = Arc::new(
        OAuthAuthenticator::new(OAuthConfig {
            client_id: "cid".into(),
            client_secret: "sekret".into(),
            authorize_url: format!("{}/authorize", p.base),
            token_url: format!("{}/token", p.base),
            userinfo_url: format!("{}/user", p.base),
            oidc_issuer: if oidc { Some(p.base.clone()) } else { None },
            scopes: "read:user".into(),
            owners,
            provider_id: "default".into(),
            unqualified_ids: true,
            name: "GitHub".into(),
            forge_url: None,
            login: true,
        })
        .with_identities(accounts.identities.clone()),
    );
    router(tweak(
        AppState::new(db, clock, logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(login.clone(), accounts.sessions.clone())
            .with_identities(accounts.identities.clone())
            .with_oauth_login(login),
    ))
}

fn cookie_from(resp: &axum::response::Response, name: &str) -> Option<String> {
    resp.headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            c.strip_prefix(&format!("{name}="))
                .map(|rest| rest.split(';').next().unwrap_or("").to_string())
        })
}

/// The login secrets the server planted, read the way the browser would — and
/// split here (not via the production parser) so the test is an independent
/// check on the cookie's shape: `state.verifier.nonce.provider` (the provider
/// id since ADR-0069 — one callback URL serves every provider).
struct Flow {
    state: String,
    verifier: String,
    nonce: String,
    provider: String,
}

fn parse_flow(cookie: &str) -> Flow {
    let parts: Vec<&str> = cookie.split('.').collect();
    assert_eq!(
        parts.len(),
        4,
        "state cookie must carry state.verifier.nonce.provider"
    );
    for p in &parts[..3] {
        assert!(p.len() >= 20, "each component must be high-entropy: {p}");
    }
    Flow {
        state: parts[0].into(),
        verifier: parts[1].into(),
        nonce: parts[2].into(),
        provider: parts[3].into(),
    }
}

/// `GET /v1/auth/login` → (authorize URL, planted flow).
async fn begin_login(app: &axum::Router) -> (String, Flow) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/auth/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    let cookie = cookie_from(&resp, "scarab_oauth_state").expect("state cookie");
    (location, parse_flow(&cookie))
}

/// `GET /v1/auth/callback` with the flow cookie replayed.
async fn callback(app: &axum::Router, flow: &Flow, code: &str) -> axum::response::Response {
    let cookie = format!(
        "scarab_oauth_state={}.{}.{}.{}",
        flow.state, flow.verifier, flow.nonce, flow.provider
    );
    app.clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/v1/auth/callback?code={code}&state={}",
                    flow.state
                ))
                .header("cookie", cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

/// The API/CLI path (`POST /v1/auth/login`) — the one that reports the resolved
/// subject in its body, which is how "whose claims won" is observed.
async fn api_login(app: &axum::Router, code: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "credential": code }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        let n = bytes.len().min(300);
        panic!(
            "response body is not JSON (status {status}, {e}): {}",
            String::from_utf8_lossy(&bytes[..n])
        )
    })
}

/// Whether the session may write: `Owner` creates the run, anybody else is
/// forbidden. Bearer-authenticated, so no CSRF token is involved.
async fn may_write(app: &axum::Router, session: &str) -> bool {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {session}"))
                .body(Body::from(
                    serde_json::json!({
                        "pipeline": {
                            "ir_version": 1,
                            "steps": [{
                                "id": "build",
                                "image": "busybox:latest",
                                "command": ["true"]
                            }]
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    match resp.status() {
        StatusCode::CREATED => true,
        StatusCode::FORBIDDEN => false,
        other => panic!("unexpected write status {other}"),
    }
}

#[tokio::test]
async fn full_browser_login_flow_lands_a_session_with_csrf() {
    let p = provider(None).await;
    let app = app_for(&p, vec!["alice".into()], false);

    // 1. GET /v1/auth/login → 302 to the provider with state + redirect_uri +
    //    the PKCE challenge.
    let (location, flow) = begin_login(&app).await;
    assert!(
        location.starts_with(&format!("{}/authorize?", p.base)),
        "{location}"
    );
    assert!(location.contains("client_id=cid"), "{location}");
    assert!(
        location.contains("redirect_uri=https%3A%2F%2Fscarab.example.com%2Fv1%2Fauth%2Fcallback"),
        "{location}"
    );
    assert!(location.contains("scope=read%3Auser"), "{location}");
    assert!(
        location.contains(&format!("state={}", flow.state)),
        "{location}"
    );
    assert!(
        location.contains("code_challenge_method=S256"),
        "{location}"
    );
    // Plain OAuth2 mode verifies no id_token, so it sends no nonce to check.
    assert!(!location.contains("nonce="), "{location}");

    // 2. The provider calls back with code + state; the state echo must match
    //    the cookie.
    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(resp.headers()["location"], "/");
    let session = cookie_from(&resp, "scarab_session").expect("session cookie");
    let csrf = cookie_from(&resp, "scarab_csrf").expect("csrf cookie");
    assert!(!session.is_empty() && !csrf.is_empty());

    // 3. The session is real: alice is an owner, so a cookie+CSRF mutation
    //    (secret put = Administer) is authorized end-to-end.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/orgs/acme/secrets/deploy_key")
                .header("content-type", "application/json")
                .header("cookie", format!("scarab_session={session}"))
                .header("x-csrf-token", &csrf)
                .body(Body::from(
                    serde_json::json!({ "value": "s3cret" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    // 404 would mean no secrets store is wired (it isn't in this app);
    // anything but 401/403 proves authn+authz accepted the browser session.
    assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_ne!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn callback_rejects_a_forged_state() {
    let p = provider(None).await;
    let app = app_for(&p, vec![], false);
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/auth/callback?code=good-code&state=attacker-picked")
                .header("cookie", "scarab_oauth_state=the-real-one.verifier.nonce")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        p.verifiers.lock().unwrap().is_empty(),
        "a forged state must not reach the token endpoint at all"
    );
}

#[tokio::test]
async fn someone_who_is_no_owner_logs_in_without_a_role() {
    let p = provider(None).await;
    // alice is NOT in the owners list this time.
    let app = app_for(&p, vec!["someone-else".into()], false);

    let (_, flow) = begin_login(&app).await;
    let resp = callback(&app, &flow, "good-code").await;
    let session = cookie_from(&resp, "scarab_session").unwrap();
    let csrf = cookie_from(&resp, "scarab_csrf").unwrap();

    // What lists across orgs answers, with what they may read: nothing…
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/runs")
                .header("cookie", format!("scarab_session={session}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // …but a mutation is forbidden even with a valid CSRF token.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .header("cookie", format!("scarab_session={session}"))
                .header("x-csrf-token", &csrf)
                .body(Body::from(
                    serde_json::json!({
                        "pipeline": {
                            "ir_version": 1,
                            "steps": [{ "id": "b", "image": "busybox", "command": ["true"] }]
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

// ---------------------------------------------------------------------------
// PKCE (ADR-0049 amendment, RFC 7636)
// ---------------------------------------------------------------------------

/// The challenge on the redirect is S256 of the verifier in the cookie, and the
/// callback replays that exact verifier at the token endpoint — the whole point
/// of PKCE is that those two are the same secret.
#[tokio::test]
async fn pkce_challenge_is_sent_and_the_verifier_round_trips() {
    let p = provider(None).await;
    let app = app_for(&p, vec![], false);

    let (location, flow) = begin_login(&app).await;
    let expected = b64url(Sha256::digest(flow.verifier.as_bytes()).as_slice());
    assert!(
        location.contains(&format!("code_challenge={expected}")),
        "challenge must be S256(verifier): {location}"
    );
    assert!(
        location.contains("code_challenge_method=S256"),
        "{location}"
    );
    assert!(
        !location.contains(&flow.verifier),
        "the verifier itself must never leave the server: {location}"
    );

    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        p.verifiers.lock().unwrap().as_slice(),
        &[Some(flow.verifier.clone())],
        "the token exchange must replay the cookie's verifier"
    );
}

/// `SCARAB_UI_URL` (a staging stack whose public hostname serves only
/// `/webhooks/`): the callback the provider returns to, and the one the token
/// exchange replays, are on the UI URL, not the public URL.
#[tokio::test]
async fn the_login_callback_is_on_the_ui_url() {
    let p = provider(None).await;
    let app = app_with(&p, vec![], false, |st| {
        st.with_ui_url("http://localhost:8080/")
    });

    let (location, flow) = begin_login(&app).await;
    let sent = form_field(location.split_once('?').unwrap().1, "redirect_uri")
        .expect("authorize redirect carries redirect_uri");
    assert_eq!(sent, "http%3A%2F%2Flocalhost%3A8080%2Fv1%2Fauth%2Fcallback");

    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(p.redirect_uris.lock().unwrap().as_slice(), &[Some(sent)]);
}

/// A login begun at `127.0.0.1` while the UI URL says `localhost` would lose
/// its flow cookie at the callback (a cookie belongs to one host name). It
/// is sent to the UI URL first, with its query, before any cookie is set. A
/// login on the UI URL's own name, or on a non-loopback name (a proxy that
/// rewrites `Host`), goes straight to the provider.
#[tokio::test]
async fn a_login_on_another_loopback_name_goes_to_the_ui_url_first() {
    let p = provider(None).await;
    let app = app_with(&p, vec![], false, |st| {
        st.with_ui_url("http://localhost:8080")
    });
    let login_at = |host: &'static str| {
        let app = app.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .uri("/v1/auth/login?next=%2Fsecurity")
                    .header("host", host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    };

    for other in ["127.0.0.1:8080", "[::1]:8080", "127.0.0.1"] {
        let resp = login_at(other).await;
        assert_eq!(resp.status(), StatusCode::FOUND, "{other}");
        assert_eq!(
            resp.headers()["location"],
            "http://localhost:8080/v1/auth/login?next=%2Fsecurity",
            "{other}"
        );
        assert!(
            cookie_from(&resp, "scarab_oauth_state").is_none(),
            "no flow is started on {other}"
        );
    }
    for same in ["localhost:8080", "LOCALHOST:8080", "ci.internal:8080"] {
        let resp = login_at(same).await;
        assert_eq!(resp.status(), StatusCode::FOUND, "{same}");
        let location = resp.headers()["location"].to_str().unwrap();
        assert!(
            location.starts_with(&format!("{}/authorize?", p.base)),
            "{same}: {location}"
        );
        assert!(cookie_from(&resp, "scarab_oauth_state").is_some(), "{same}");
    }
}

/// The detour is between loopback names only. A production UI URL
/// (`https://…`) reached through a port-forward on `127.0.0.1` must not send
/// the browser to the production host: the login starts where it was asked.
#[tokio::test]
async fn a_login_on_loopback_is_not_sent_to_a_non_loopback_ui_url() {
    let p = provider(None).await;
    for app in [
        app_with(&p, vec![], false, |st| {
            st.with_ui_url("https://ci.example.com")
        }),
        // No UI URL: the public URL, https://scarab.example.com.
        app_for(&p, vec![], false),
    ] {
        for host in ["127.0.0.1:8080", "localhost:8080"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/v1/auth/login")
                        .header("host", host)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::FOUND, "{host}");
            let location = resp.headers()["location"].to_str().unwrap();
            assert!(
                location.starts_with(&format!("{}/authorize?", p.base)),
                "{host}: {location}"
            );
            assert!(cookie_from(&resp, "scarab_oauth_state").is_some(), "{host}");
        }
    }
}

/// RFC 6749 §4.1.3: an authorize request that carried `redirect_uri` obliges
/// the token request to carry the same one. GitHub lets it slide; Authentik
/// answers `invalid_client`, which surfaced as a bare 401 on every login. The
/// exchange must replay exactly what the authorize redirect sent.
#[tokio::test]
async fn token_exchange_replays_the_authorize_redirect_uri() {
    let p = provider(None).await;
    let app = app_for(&p, vec![], false);

    let (location, flow) = begin_login(&app).await;
    let sent = form_field(location.split_once('?').unwrap().1, "redirect_uri")
        .expect("authorize redirect carries redirect_uri");
    assert_eq!(
        sent,
        "https%3A%2F%2Fscarab.example.com%2Fv1%2Fauth%2Fcallback"
    );

    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(p.redirect_uris.lock().unwrap().as_slice(), &[Some(sent)]);
}

/// The API/CLI path has no server-side browser flow, so it stays usable with no
/// verifier — and forwards one when the client ran its own authorize.
#[tokio::test]
async fn api_login_works_without_a_verifier_and_forwards_one_when_given() {
    let p = provider(None).await;
    let app = app_for(&p, vec!["alice".into()], false);

    let resp = api_login(&app, "good-code").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["handle"], "alice");
    assert_eq!(p.verifiers.lock().unwrap().as_slice(), &[None]);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({
                        "credential": "good-code",
                        "code_verifier": "cli-held-verifier",
                        "redirect_uri": "http://127.0.0.1:8976/cb",
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        p.verifiers.lock().unwrap().as_slice(),
        &[None, Some("cli-held-verifier".into())]
    );
    assert_eq!(
        p.redirect_uris.lock().unwrap().as_slice(),
        &[None, Some("http%3A%2F%2F127.0.0.1%3A8976%2Fcb".into())],
        "a CLI that ran its own authorize gets its redirect_uri replayed"
    );
}

// A provider (or something answering for it) sends a userinfo body over the
// 16 MiB cap, to make the server hold it in memory. Safe outcome: the read
// stops at the cap, the login fails, and nothing of the body comes back.
#[tokio::test]
async fn a_userinfo_answer_over_the_cap_fails_the_login_unread() {
    let p = provider(None).await;
    let pad = "z".repeat(scarab_forge::FORGE_BODY_MAX_BYTES);
    *p.user.lock().unwrap() = serde_json::json!({ "id": 1001, "login": "alice", "pad": pad });
    let app = app_for(&p, vec!["alice".into()], false);

    let resp = api_login(&app, "good-code").await;
    assert_ne!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&bytes).contains("zzzzzzzz"),
        "the answer carries part of the provider's body"
    );
    assert_eq!(*p.userinfo_hits.lock().unwrap(), 1);
}

// ---------------------------------------------------------------------------
// id_token verification (ADR-0049 amendment)
// ---------------------------------------------------------------------------

/// With a real OIDC issuer the id_token IS the assertion: its `sub` becomes the
/// Principal and userinfo is not consulted at all.
#[tokio::test]
async fn verified_id_token_claims_beat_userinfo() {
    let p = provider(Some(IdToken::default())).await;
    let app = app_for(&p, vec!["8f3c-opaque-uuid".into()], true);

    let resp = api_login(&app, "good-code").await;
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(
        v["handle"], "8f3c-opaque-uuid",
        "the verified id_token subject wins over userinfo's `alice`"
    );
    assert_eq!(
        *p.userinfo_hits.lock().unwrap(),
        0,
        "a verified id_token makes userinfo unnecessary"
    );
    let session = v["session"].as_str().unwrap();
    assert!(may_write(&app, session).await, "that subject is an owner");
}

/// Every way an id_token can be wrong: the login FAILS, and userinfo is never
/// consulted — a fallback here would make the verification decorative.
#[tokio::test]
async fn invalid_id_token_fails_login_and_never_falls_back_to_userinfo() {
    let cases: Vec<(&str, IdToken)> = vec![
        (
            "forged signature",
            IdToken {
                rogue_signature: true,
                ..Default::default()
            },
        ),
        (
            "wrong aud",
            IdToken {
                aud: "some-other-client".into(),
                ..Default::default()
            },
        ),
        (
            "wrong iss",
            IdToken {
                iss: Some("https://evil.example".into()),
                ..Default::default()
            },
        ),
        (
            "expired",
            IdToken {
                exp_in: -3_600,
                ..Default::default()
            },
        ),
        (
            "alg none",
            IdToken {
                header: Some(serde_json::json!({"alg": "none", "kid": keys().kid})),
                ..Default::default()
            },
        ),
        (
            "alg HS256",
            IdToken {
                header: Some(serde_json::json!({"alg": "HS256", "kid": keys().kid})),
                ..Default::default()
            },
        ),
        (
            "crit header",
            IdToken {
                header: Some(serde_json::json!({
                    "alg": "RS256", "kid": keys().kid, "crit": ["exp-ext"], "exp-ext": 1,
                })),
                ..Default::default()
            },
        ),
        (
            "no iss",
            IdToken {
                claims: vec![("iss", None)],
                ..Default::default()
            },
        ),
        (
            "no aud",
            IdToken {
                claims: vec![("aud", None)],
                ..Default::default()
            },
        ),
        (
            "numeric aud",
            IdToken {
                claims: vec![("aud", Some(serde_json::json!(123)))],
                ..Default::default()
            },
        ),
        (
            "not yet valid",
            IdToken {
                claims: vec![("nbf", Some(serde_json::json!(4_102_444_800_i64)))],
                ..Default::default()
            },
        ),
        (
            "forged signature under a header with a non-string custom field",
            IdToken {
                header: Some(custom_field_header()),
                rogue_signature: true,
                ..Default::default()
            },
        ),
    ];
    for (name, spec) in cases {
        let p = provider(Some(spec)).await;
        let app = app_for(&p, vec!["8f3c-opaque-uuid".into()], true);
        let resp = api_login(&app, "good-code").await;
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "{name} must be rejected"
        );
        assert_eq!(
            *p.userinfo_hits.lock().unwrap(),
            0,
            "{name} must not fall back to userinfo"
        );
    }
}

/// OIDC Core 3.1.3.7: an id_token for several audiences is this client's
/// only with `azp` naming it, and an `azp` naming another client is refused.
#[tokio::test]
async fn a_multi_audience_id_token_needs_azp_naming_this_client() {
    let token = |azp: Option<&str>| IdToken {
        claims: vec![
            ("aud", Some(serde_json::json!(["cid", "other-client"]))),
            ("azp", azp.map(|a| serde_json::json!(a))),
        ],
        ..Default::default()
    };
    for (name, spec, want) in [
        ("no azp", token(None), StatusCode::UNAUTHORIZED),
        (
            "another client's azp",
            token(Some("other-client")),
            StatusCode::UNAUTHORIZED,
        ),
        ("this client's azp", token(Some("cid")), StatusCode::OK),
    ] {
        let p = provider(Some(spec)).await;
        let app = app_for(&p, vec![], true);
        assert_eq!(api_login(&app, "good-code").await.status(), want, "{name}");
        assert_eq!(*p.userinfo_hits.lock().unwrap(), 0, "{name}");
    }
}

/// A JOSE header with a custom field that is not a string, as some issuers
/// send. jsonwebtoken 10's `decode_header` refuses it.
fn custom_field_header() -> serde_json::Value {
    serde_json::json!({
        "alg": "RS256",
        "kid": keys().kid,
        "typ": "JWT",
        "x-custom": {"a": 1},
    })
}

/// A header field the check does not read, of any JSON type, does not fail
/// an otherwise valid id_token.
#[tokio::test]
async fn an_id_token_header_with_a_non_string_custom_field_verifies() {
    let p = provider(Some(IdToken {
        header: Some(custom_field_header()),
        ..Default::default()
    }))
    .await;
    let app = app_for(&p, vec![], true);

    let resp = api_login(&app, "good-code").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["handle"], "8f3c-opaque-uuid");
    assert_eq!(*p.userinfo_hits.lock().unwrap(), 0);
}

/// The nonce binds the id_token to THIS authorize request. The browser flow
/// carries one, so a token with the wrong nonce (or none) is rejected.
#[tokio::test]
async fn id_token_nonce_must_match_the_login_flow() {
    let p = provider(Some(IdToken::default())).await;
    let app = app_for(&p, vec![], true);

    // Happy path: the issuer echoes the flow's nonce.
    let (location, flow) = begin_login(&app).await;
    assert!(
        location.contains(&format!("nonce={}", flow.nonce)),
        "OIDC mode must send the nonce: {location}"
    );
    *p.id_token.lock().unwrap() = Some(IdToken {
        nonce: Some(flow.nonce.clone()),
        ..Default::default()
    });
    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert!(cookie_from(&resp, "scarab_session").is_some());

    // A replayed/other-flow token carries a different nonce.
    let (_, flow) = begin_login(&app).await;
    *p.id_token.lock().unwrap() = Some(IdToken {
        nonce: Some("some-other-flow".into()),
        ..Default::default()
    });
    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "wrong nonce");

    // No nonce at all, where one was demanded.
    let (_, flow) = begin_login(&app).await;
    *p.id_token.lock().unwrap() = Some(IdToken::default());
    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "missing nonce");
    assert_eq!(*p.userinfo_hits.lock().unwrap(), 0);
}

/// The GitHub/Forgejo shape: no id_token in the token response, so userinfo is
/// the identity — in either mode. This is the compatibility guarantee.
#[tokio::test]
async fn provider_without_an_id_token_still_logs_in_via_userinfo() {
    for oidc in [false, true] {
        let p = provider(None).await;
        let app = app_for(&p, vec!["alice".into()], oidc);
        let v = body_json(api_login(&app, "good-code").await).await;
        assert_eq!(v["handle"], "alice", "oidc mode: {oidc}");
        assert_eq!(*p.userinfo_hits.lock().unwrap(), 1);
        let session = v["session"].as_str().unwrap();
        assert!(may_write(&app, session).await, "alice is an owner");
    }
}

/// Without a configured issuer there is nothing to verify an id_token against,
/// so plain OAuth2 mode neither trusts nor uses one.
#[tokio::test]
async fn plain_oauth2_mode_ignores_an_id_token() {
    let p = provider(Some(IdToken::default())).await;
    let app = app_for(&p, vec!["8f3c-opaque-uuid".into()], false);

    let v = body_json(api_login(&app, "good-code").await).await;
    assert_eq!(v["handle"], "alice", "userinfo remains the identity");
    assert_eq!(*p.userinfo_hits.lock().unwrap(), 1);
    let session = v["session"].as_str().unwrap();
    assert!(
        !may_write(&app, session).await,
        "the ignored id_token's subject must not confer Owner"
    );
}

// ---------------------------------------------------------------------------
// Owner bootstrap by verified email (ADR-0049 amendment)
// ---------------------------------------------------------------------------

/// An owners entry may be an email, so bootstrapping against Dex/Keycloak/Google
/// does not require discovering opaque per-client UUIDs first.
#[tokio::test]
async fn verified_email_owner_entry_grants_owner() {
    let p = provider(Some(IdToken {
        email: Some("ada@example.com".into()),
        email_verified: Some(serde_json::json!(true)),
        ..Default::default()
    }))
    .await;
    let app = app_for(&p, vec!["ada@example.com".into()], true);

    let v = body_json(api_login(&app, "good-code").await).await;
    // The email is only a MATCHER: the stored identity is still the stable sub.
    assert_eq!(v["handle"], "8f3c-opaque-uuid");
    let session = v["session"].as_str().unwrap();
    assert!(may_write(&app, session).await, "verified email ⇒ Owner");
}

/// …but an unverified (or unasserted) email must never grant Owner — otherwise
/// anyone who can type an email into a profile can administer Scarab.
#[tokio::test]
async fn unverified_email_owner_entry_does_not_grant_owner() {
    for verified in [Some(serde_json::json!(false)), None] {
        let p = provider(Some(IdToken {
            email: Some("ada@example.com".into()),
            email_verified: verified.clone(),
            ..Default::default()
        }))
        .await;
        let app = app_for(&p, vec!["ada@example.com".into()], true);

        let v = body_json(api_login(&app, "good-code").await).await;
        assert_eq!(v["handle"], "8f3c-opaque-uuid");
        let session = v["session"].as_str().unwrap();
        assert!(
            !may_write(&app, session).await,
            "email_verified={verified:?} must not log in as Owner"
        );
    }
}

// ---------------------------------------------------------------------------
// The owners list changes while someone is signed in: the next request counts.
// ---------------------------------------------------------------------------

async fn get_as(app: &axum::Router, uri: &str, session: &str) -> axum::response::Response {
    let req = Request::builder()
        .uri(uri)
        .header("authorization", format!("Bearer {session}"));
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// The list of Runs: a read that needs no account but the caller's role.
async fn status_of_runs(app: &axum::Router, session: &str) -> StatusCode {
    get_as(app, "/v1/runs", session).await.status()
}

async fn sign_in(app: &axum::Router) -> String {
    let v = body_json(api_login(app, "good-code").await).await;
    v["session"].as_str().unwrap().to_string()
}

/// The operator takes someone off `scarab.oauth.owners` and restarts the
/// server. The session they have open has no role from then on, however they
/// were listed: by handle, or by the verified email of their account. Someone
/// still listed keeps the role, also when the list changed around them.
#[tokio::test]
async fn someone_taken_off_the_owners_list_loses_the_role_in_their_open_session() {
    for entry in ["8f3c-opaque-uuid", "ada@example.com"] {
        let p = provider(Some(IdToken {
            email: Some("ada@example.com".into()),
            email_verified: Some(serde_json::json!(true)),
            ..Default::default()
        }))
        .await;
        let accounts = Accounts::default();
        let on = |owners: &[&str]| {
            let owners = owners.iter().map(|o| o.to_string()).collect();
            app_on(&p, &accounts, owners, true, |st| st)
        };
        let before = on(&[entry]);
        let session = sign_in(&before).await;
        assert!(may_write(&before, &session).await, "{entry}: listed");

        let still = on(&["bob@example.com", entry]);
        assert!(may_write(&still, &session).await, "{entry}: still listed");

        let after = on(&["bob@example.com"]);
        assert!(!may_write(&after, &session).await, "{entry}: taken off");
        let v = body_json(get_as(&after, "/v1/me", &session).await).await;
        assert_eq!(v["roles"], serde_json::json!([]), "{entry}");
        assert_eq!(v["global_admin"], false, "{entry}");
    }
}

/// Being added to the list takes a new sign-in: a session never gains a role.
#[tokio::test]
async fn someone_added_to_the_owners_list_gets_the_role_at_their_next_sign_in() {
    let p = provider(None).await;
    let accounts = Accounts::default();
    let session = sign_in(&app_on(&p, &accounts, vec![], false, |st| st)).await;

    let after = app_on(&p, &accounts, vec!["alice".into()], false, |st| st);
    assert!(!may_write(&after, &session).await);
    assert!(may_write(&after, &sign_in(&after).await).await);
}

/// While the accounts cannot be read, nobody knows whether an owner still is
/// one: the request is refused as a failure of the server, not served with
/// either role. The session of somebody who is no owner is served without
/// asking.
#[tokio::test]
async fn an_owner_the_server_cannot_check_is_refused_and_others_are_not() {
    for entry in ["8f3c-opaque-uuid", "ada@example.com"] {
        let p = provider(Some(IdToken {
            email: Some("ada@example.com".into()),
            email_verified: Some(serde_json::json!(true)),
            ..Default::default()
        }))
        .await;
        let accounts = Accounts::default();
        let other = sign_in(&app_on(&p, &accounts, vec![], true, |st| st)).await;
        let app = app_on(&p, &accounts, vec![entry.into()], true, |st| st);
        let owner = sign_in(&app).await;

        accounts.identities.fail_reads(true);
        assert_eq!(
            status_of_runs(&app, &owner).await,
            StatusCode::SERVICE_UNAVAILABLE,
            "{entry}"
        );
        assert_eq!(status_of_runs(&app, &other).await, StatusCode::OK);
        accounts.identities.fail_reads(false);
        assert_eq!(
            status_of_runs(&app, &owner).await,
            StatusCode::OK,
            "{entry}"
        );
    }
}

// ---------------------------------------------------------------------------
// Identity links (ADR-0069): a sign-in is pinned by the provider's immutable
// id, never by the login it happens to carry today.
// ---------------------------------------------------------------------------

/// The recycled-login takeover, end to end. GitHub releases a login on rename
/// and anyone may claim it; before ADR-0069 the Principal WAS the login, so
/// the new holder inherited every binding, token ceiling and owner entry keyed
/// on it. Now: the original holder keeps their Principal across the rename,
/// and the stranger presenting the recycled login gets a fresh `~2` id that
/// inherits nothing — here, not the bare `alice` owner entry.
#[tokio::test]
async fn a_recycled_login_is_a_new_principal_and_inherits_nothing() {
    let p = provider(None).await;
    let app = app_for(&p, vec!["alice".into()], false);

    // The legacy (unqualified) provider keeps the pre-upgrade subject, so the
    // bare owner entry still means the person it always meant.
    let resp = api_login(&app, "good-code").await;
    let first = body_json(resp).await;
    assert_eq!(first["handle"], "alice");
    assert!(may_write(&app, first["session"].as_str().unwrap()).await);

    // alice renames herself: same immutable id, new login → same Principal.
    *p.user.lock().unwrap() =
        serde_json::json!({ "id": 1001, "login": "alice-renamed", "name": "Alice A" });
    let renamed = body_json(api_login(&app, "good-code").await).await;
    assert_eq!(
        renamed["subject"], first["subject"],
        "a rename keeps the Principal"
    );
    assert_eq!(renamed["handle"], "alice", "and its frozen handle");
    assert!(may_write(&app, renamed["session"].as_str().unwrap()).await);

    // A stranger claims the released login: different immutable id.
    *p.user.lock().unwrap() =
        serde_json::json!({ "id": 2002, "login": "alice", "name": "Not Alice" });
    let stranger = body_json(api_login(&app, "good-code").await).await;
    assert_eq!(
        stranger["handle"], "alice~2",
        "never the existing Principal"
    );
    assert_ne!(stranger["subject"], first["subject"]);
    assert!(
        !may_write(&app, stranger["session"].as_str().unwrap()).await,
        "the recycled login must not inherit alice's Owner entry"
    );
}

/// A provider that names no immutable id cannot be pinned, so its sign-in is
/// refused rather than keyed on a login that could be recycled.
#[tokio::test]
async fn a_userinfo_with_no_immutable_id_is_refused() {
    let p = provider(None).await;
    let app = app_for(&p, vec![], false);
    *p.user.lock().unwrap() = serde_json::json!({ "login": "alice" });
    assert_eq!(
        api_login(&app, "good-code").await.status(),
        StatusCode::UNAUTHORIZED
    );
}

/// Two providers in one app, sharing one identity store: `default` (the
/// legacy, bare-id GitHub provider) and a named `forgejo` one. Both stubs
/// answer the same `{id: 1001, login: alice}` — two different people who
/// happen to share a login on two forges.
fn two_provider_app(github: &Provider, forgejo: &Provider, owners: Vec<String>) -> axum::Router {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let identities = Arc::new(InMemoryIdentities::new());
    let provider = |p: &Provider, id: &str, unqualified: bool| {
        Arc::new(
            OAuthAuthenticator::new(OAuthConfig {
                client_id: "cid".into(),
                client_secret: "sekret".into(),
                authorize_url: format!("{}/authorize", p.base),
                token_url: format!("{}/token", p.base),
                userinfo_url: format!("{}/user", p.base),
                oidc_issuer: None,
                scopes: String::new(),
                owners: owners.clone(),
                provider_id: id.into(),
                unqualified_ids: unqualified,
                name: id.to_uppercase(),
                forge_url: None,
                login: true,
            })
            .with_identities(identities.clone()),
        )
    };
    let gh = provider(github, "default", true);
    let fj = provider(forgejo, "forgejo", false);
    router(
        AppState::new(db, clock, logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(gh.clone(), Arc::new(InMemorySessions::new()))
            .with_identities(identities)
            .with_oauth_login(gh)
            .with_oauth_login(fj),
    )
}

/// Problem (3) of ADR-0069, end to end: `alice` on Forgejo and `alice` on
/// GitHub were one subject, so a bare `alice` owner entry made BOTH Owner.
/// Now each provider mints in its own namespace, the browser flow carries
/// which provider it went to through the one shared callback, and the API
/// path names it explicitly.
#[tokio::test]
async fn two_providers_keep_two_alices_apart() {
    let github = provider(None).await;
    let forgejo = provider(None).await;
    let app = two_provider_app(&github, &forgejo, vec!["alice".into()]);

    // The login page's list, with the default marked.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/auth/providers")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "readable before sign-in");
    let list = body_json(resp).await;
    assert_eq!(
        list,
        serde_json::json!([
            { "id": "default", "name": "DEFAULT", "default": true, "login": true },
            { "id": "forgejo", "name": "FORGEJO", "default": false, "login": true },
        ])
    );

    // Browser flow to Forgejo: the redirect goes to the Forgejo stub, and the
    // callback (the SAME url) resolves through Forgejo, not the default.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/auth/login?provider=forgejo")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    assert!(location.starts_with(&forgejo.base), "{location}");
    let flow = parse_flow(&cookie_from(&resp, "scarab_oauth_state").unwrap());
    assert_eq!(flow.provider, "forgejo");
    let resp = callback(&app, &flow, "good-code").await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    let fj_session = cookie_from(&resp, "scarab_session").unwrap();
    assert_eq!(*forgejo.userinfo_hits.lock().unwrap(), 1);
    assert_eq!(*github.userinfo_hits.lock().unwrap(), 0);
    assert!(
        !may_write(&app, &fj_session).await,
        "Forgejo's alice is `forgejo:alice`, not the `alice` owner entry"
    );

    // The API path: default provider when unnamed, Forgejo when named.
    let gh = body_json(api_login(&app, "good-code").await).await;
    assert_eq!(gh["handle"], "alice");
    assert!(may_write(&app, gh["session"].as_str().unwrap()).await);
    let named = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "credential": "good-code", "provider": "forgejo" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(body_json(named).await["handle"], "forgejo:alice");

    // An unknown provider is refused, never silently defaulted.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/auth/login?provider=gitlab")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
