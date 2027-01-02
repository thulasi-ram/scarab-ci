//! GitHub Apps an Org registers (git-bug 0765b19): registration against
//! GitHub, deliveries verified with the App's own secret, the reach of an
//! App's deliveries, rotation, installation deliveries GitHub must confirm,
//! Find installations, the delivery turns an Org's Apps share, the cache of
//! their webhook secrets, the sweep of secrets no App has, and tokens minted
//! with the App's key.
//!
//! GitHub is a stub HTTP server on loopback (a true external, ADR-0017);
//! the registry is the InMemoryDb, the secret store FakeSecrets, the clock a
//! FakeClock.

/// A Project's move from the server's App to one its Org registered.
mod connection_moves;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_forge::{
    github_app_credential_ref, github_app_of, ForgeConnection, ForgeConnectionStore, ForgeKind,
    ForgePort, GithubAppStore, RepoRef,
};
use scarab_secrets::{SecretProvider, SecretScope};
use scarab_server::forge::router::RegistryForge;
use scarab_server::{router, AppState, LogService, FORGE_CREDENTIALS_ORG};
use scarab_testkit::{FakeClock, FakeForge, FakeSecrets, InMemoryDb, InMemoryObjectStore};

const SERVER_SECRET: &[u8] = b"server-hook-secret";
const SERVER_APP: u64 = 1;
const APP: u64 = 42;
const PUBLIC_URL: &str = "https://scarab.example";
const CI_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

/// Two App keys for the binary: 2048-bit keygen is slow.
fn keys() -> &'static [(String, String); 2] {
    static KEYS: OnceLock<[(String, String); 2]> = OnceLock::new();
    KEYS.get_or_init(|| {
        let one = || {
            let key = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048).unwrap();
            let private = key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string();
            let public = key
                .to_public_key()
                .to_public_key_pem(LineEnding::LF)
                .unwrap();
            (private, public)
        };
        [one(), one()]
    })
}

pub(super) fn pem() -> &'static str {
    &keys()[0].0
}

#[derive(Clone, Debug)]
struct Seen {
    auth: String,
    body: String,
}

/// A scripted reply: status, body, and one header.
type Reply = (u16, String, Option<(&'static str, String)>);

#[derive(Default)]
struct StubState {
    /// `"METHOD /path"` → what was asked, in order.
    seen: HashMap<String, Vec<Seen>>,
    /// `"METHOD /path"` → scripted replies (status, body, one header), before
    /// the defaults.
    replies: HashMap<String, VecDeque<Reply>>,
    /// `"METHOD /path"` → a request there signals the first, then waits for
    /// the second before it is answered.
    parked: HashMap<String, (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// Installation → the repository ids it holds. A token asked for
    /// repository ids is refused (422) unless the installation holds them
    /// all; an installation not listed holds every one.
    reach: HashMap<u64, BTreeSet<u64>>,
    /// Permissions no installation was granted: a token asking for one is
    /// refused (422).
    withheld: Vec<String>,
}

/// A stub GitHub: scripted replies per `"METHOD /path"`, else the answers
/// of App 42 with one installation (5, on account `acme`), and repository
/// `acme/app` (id 11, account 7), public. Installation `n` mints
/// `ghs_inst{n}`, refusing what [`StubState::reach`] and
/// [`StubState::withheld`] say it was not granted.
#[derive(Clone)]
struct GitHub {
    base: String,
    state: Arc<Mutex<StubState>>,
}

impl GitHub {
    async fn start() -> Self {
        async fn handle(
            State(st): State<Arc<Mutex<StubState>>>,
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            body: Bytes,
        ) -> Response {
            let key = format!("{method} {}", uri.path());
            let parked = st.lock().unwrap().parked.get(&key).cloned();
            if let Some((arrived, release)) = parked {
                arrived.notify_one();
                release.notified().await;
            }
            let mut st = st.lock().unwrap();
            st.seen.entry(key.clone()).or_default().push(Seen {
                auth: headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string(),
                body: String::from_utf8_lossy(&body).into_owned(),
            });
            if let Some((status, body, header)) =
                st.replies.get_mut(&key).and_then(|q| q.pop_front())
            {
                let mut resp = (StatusCode::from_u16(status).unwrap(), body).into_response();
                if let Some((name, value)) = header {
                    resp.headers_mut().insert(name, value.parse().unwrap());
                }
                return resp;
            }
            let json = |v: serde_json::Value| (StatusCode::OK, v.to_string()).into_response();
            match key.as_str() {
                "GET /app" => json(serde_json::json!({
                    "id": APP, "slug": "acme-ci", "name": "Acme CI",
                    "owner": { "login": "acme", "id": 7 },
                    "html_url": "https://github.com/apps/acme-ci",
                })),
                "GET /app/hook/config" => json(serde_json::json!({ "url": "" })),
                "PATCH /app/hook/config" => json(serde_json::json!({})),
                "GET /app/installations" => json(serde_json::json!([])),
                "GET /app/installations/5" => json(serde_json::json!({
                    "id": 5, "account": { "login": "acme", "id": 7 },
                })),
                k if k.starts_with("POST /app/installations/") => {
                    let n: u64 = k
                        .trim_start_matches("POST /app/installations/")
                        .trim_end_matches("/access_tokens")
                        .parse()
                        .unwrap_or_default();
                    let asked: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_default();
                    let unheld = asked["repository_ids"].as_array().is_some_and(|ids| {
                        st.reach.get(&n).is_some_and(|held| {
                            ids.iter()
                                .any(|id| !held.contains(&id.as_u64().unwrap_or_default()))
                        })
                    });
                    let ungranted = asked["permissions"]
                        .as_object()
                        .is_some_and(|p| st.withheld.iter().any(|w| p.contains_key(w)));
                    if unheld || ungranted {
                        return (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            serde_json::json!({ "message": "There is at least one repository that does not exist or is not accessible to the parent installation, or the permissions requested are not granted to this installation." }).to_string(),
                        )
                            .into_response();
                    }
                    (
                        StatusCode::CREATED,
                        serde_json::json!({ "token": format!("ghs_inst{n}") }).to_string(),
                    )
                        .into_response()
                }
                "GET /repos/acme/app" | "GET /repositories/11" => json(serde_json::json!({
                    "id": 11, "name": "app", "full_name": "acme/app",
                    "owner": { "id": 7, "login": "acme" },
                })),
                "DELETE /installation/token" => StatusCode::NO_CONTENT.into_response(),
                k if k.starts_with("POST /repos/acme/app/statuses/") => {
                    (StatusCode::CREATED, "{}").into_response()
                }
                _ => (StatusCode::NOT_FOUND, "{}").into_response(),
            }
        }
        let state = Arc::new(Mutex::new(StubState::default()));
        let app = axum::Router::new()
            .fallback(handle)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base: format!("http://{addr}"),
            state,
        }
    }

    fn script(&self, key: &str, status: u16, body: &str) {
        self.script_with(key, status, body, None);
    }

    fn script_with(
        &self,
        key: &str,
        status: u16,
        body: &str,
        header: Option<(&'static str, String)>,
    ) {
        self.state
            .lock()
            .unwrap()
            .replies
            .entry(key.to_string())
            .or_default()
            .push_back((status, body.to_string(), header));
    }

    /// Hold requests to `key` until the second `Notify` is notified; the
    /// first is notified when one arrives.
    fn park(&self, key: &str) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (Arc::default(), Arc::default());
        self.state
            .lock()
            .unwrap()
            .parked
            .insert(key.to_string(), pair.clone());
        pair
    }

    /// Installation `n` holds the repositories `ids` and no other.
    fn holds(&self, n: u64, ids: &[u64]) {
        self.state
            .lock()
            .unwrap()
            .reach
            .insert(n, ids.iter().copied().collect());
    }

    /// No installation was granted `permission`.
    fn withhold(&self, permission: &str) {
        self.state
            .lock()
            .unwrap()
            .withheld
            .push(permission.to_string());
    }

    fn seen(&self, key: &str) -> Vec<Seen> {
        self.state
            .lock()
            .unwrap()
            .seen
            .get(key)
            .cloned()
            .unwrap_or_default()
    }

    /// The webhook secret the last `PATCH /app/hook/config` sent.
    fn last_secret(&self) -> String {
        let sent = self.seen("PATCH /app/hook/config");
        let body: serde_json::Value = serde_json::from_str(&sent.last().unwrap().body).unwrap();
        body["secret"].as_str().unwrap().to_string()
    }
}

/// One replica's state over the shared registry, secrets, clock and GitHub.
struct Stack {
    db: Arc<InMemoryDb>,
    secrets: Arc<FakeSecrets>,
    clock: Arc<FakeClock>,
    github: GitHub,
}

impl Stack {
    async fn new() -> Self {
        Self {
            db: Arc::new(InMemoryDb::new()),
            secrets: Arc::new(FakeSecrets::new()),
            clock: Arc::new(FakeClock::new(1_000)),
            github: GitHub::start().await,
        }
    }

    fn state(&self) -> AppState {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let forge: Arc<dyn ForgePort> =
            Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
        AppState::new(self.db.clone(), self.clock.clone(), logs)
            .with_github_webhook_secret(SERVER_SECRET.to_vec())
            .with_forge_connections(self.db.clone())
            .with_github_apps(self.db.clone())
            .with_secrets(self.secrets.clone())
            .with_server_github_app_id(Some(SERVER_APP))
            .with_github_api_base(&self.github.base)
            .with_public_url(PUBLIC_URL)
            .with_forge(forge)
    }

    /// A replica: its own caches, the stack's stores.
    fn replica(&self) -> axum::Router {
        router(self.state())
    }

    /// Register App 42 for `acme` through `app`; the webhook secret GitHub
    /// was sent.
    async fn register(&self, app: &axum::Router) -> String {
        let resp = app
            .clone()
            .oneshot(api(
                "POST",
                "/v1/orgs/acme/github-apps",
                Some(serde_json::json!({ "app_id": APP, "private_key": pem() })),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED, "{}", text(resp).await);
        self.github.last_secret()
    }

    /// Installation 5 as a connection of App 42 serving `acme`, with
    /// `acme/app` bound through it.
    async fn app_connection(&self) {
        self.db
            .put_connection(&ForgeConnection {
                id: "github-install-5".into(),
                kind: ForgeKind::GitHub,
                base_url: self.github.base.clone(),
                credential_ref: github_app_credential_ref(APP),
                org: Some("acme".into()),
                installation_id: Some(5),
                account_id: Some(7),
                account_login: Some("acme".into()),
            })
            .await
            .unwrap();
        self.db
            .bind_repo("github-install-5", &acme_app(), "acme", "app")
            .await
            .unwrap();
    }
}

fn acme_app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

/// An unauthenticated request: no session store, so the dev owner.
fn api(method: &str, uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
    let req = Request::builder().method(method).uri(uri);
    match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap()
}

async fn text(resp: Response) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn push_body() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "ref": "refs/heads/main",
        "after": "abc123",
        "repository": { "name": "app", "owner": { "login": "acme" } },
        "installation": { "id": 5 },
    }))
    .unwrap()
}

/// A delivery signed with `secret`, naming App `app` when given.
fn delivery(app: Option<u64>, event: &str, id: &str, body: &[u8], secret: &[u8]) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/webhooks/github")
        .header("content-type", "application/json")
        .header("x-github-event", event)
        .header("x-github-delivery", id)
        .header(
            "x-hub-signature-256",
            scarab_forge_github::sign_hex(secret, body),
        );
    if let Some(app) = app {
        req = req
            .header("x-github-hook-installation-target-type", "integration")
            .header("x-github-hook-installation-target-id", app.to_string());
    }
    req.body(Body::from(body.to_vec())).unwrap()
}

async fn status_of(app: &axum::Router, req: Request<Body>) -> StatusCode {
    app.clone().oneshot(req).await.unwrap().status()
}

/// A delivery naming an App this server does not know is refused before its
/// body is parsed, even when the server's own secret signed it, nothing is
/// recorded, and the answer is the one a bad signature gets. One naming the
/// server's own App goes the server's way.
#[tokio::test]
async fn an_unknown_app_is_refused_even_with_the_servers_signature() {
    let s = Stack::new().await;
    let app = s.replica();
    let body = push_body();

    let resp = app
        .clone()
        .oneshot(delivery(Some(99), "push", "u1", &body, SERVER_SECRET))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let unknown = text(resp).await;
    // Answered as a bad signature to a registered App is: a post cannot
    // tell which App ids are registered.
    s.register(&app).await;
    let resp = app
        .clone()
        .oneshot(delivery(Some(APP), "push", "u3", &body, SERVER_SECRET))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(text(resp).await, unknown);
    assert!(s
        .db
        .delivery_record(ForgeKind::GitHub, "u1")
        .await
        .unwrap()
        .is_none());

    let own = delivery(Some(SERVER_APP), "ping", "u2", b"{}", SERVER_SECRET);
    assert_eq!(status_of(&app, own).await, StatusCode::OK);
}

/// A registered App's delivery verifies with that App's secret only, and
/// reaches only that App's connections; the server's deliveries do not
/// reach them. Its delivery ids are its own: a redelivery is deduplicated,
/// and the same id from the server App is another delivery.
#[tokio::test]
async fn an_apps_delivery_verifies_with_its_secret_and_reaches_its_connections_only() {
    let s = Stack::new().await;
    let app = s.replica();
    let secret = s.register(&app).await;
    s.app_connection().await;
    let body = push_body();

    let forged = delivery(Some(APP), "push", "a0", &body, SERVER_SECRET);
    assert_eq!(status_of(&app, forged).await, StatusCode::UNAUTHORIZED);

    let server = delivery(None, "push", "d1", &body, SERVER_SECRET);
    let resp = app.clone().oneshot(server).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "not reached: ignored");
    assert!(s.db.active_runs().await.unwrap().is_empty());

    let own = delivery(Some(APP), "push", "d1", &body, secret.as_bytes());
    assert_eq!(status_of(&app, own).await, StatusCode::ACCEPTED);
    assert_eq!(s.db.active_runs().await.unwrap().len(), 1);
    assert!(s
        .db
        .delivery_record(ForgeKind::GitHub, &format!("github-app-{APP}:d1"))
        .await
        .unwrap()
        .is_some());

    let again = delivery(Some(APP), "push", "d1", &body, secret.as_bytes());
    let _ = status_of(&app, again).await;
    assert_eq!(s.db.active_runs().await.unwrap().len(), 1, "deduplicated");
}

/// A rotation on one replica is seen at once by another that cached the
/// old secret; the old secret verifies for ten minutes after GitHub
/// confirmed the new one, and not after.
#[tokio::test]
async fn a_rotation_is_seen_by_another_replica_and_the_old_secret_expires() {
    let s = Stack::new().await;
    // Replica `a` reads again after any failed delivery; the bound on how
    // often it does is its own case.
    let a = router(
        s.state()
            .with_app_hook_reread_after(std::time::Duration::ZERO),
    );
    let b = s.replica();
    let old = s.register(&a).await;
    let ping = |id: &str, secret: &str| delivery(Some(APP), "ping", id, b"{}", secret.as_bytes());

    assert_eq!(status_of(&a, ping("p1", &old)).await, StatusCode::OK);
    let rotate = api("POST", "/v1/orgs/acme/github-apps/42/webhook-secret", None);
    assert_eq!(status_of(&b, rotate).await, StatusCode::NO_CONTENT);
    let new = s.github.last_secret();
    assert_ne!(new, old);

    assert_eq!(status_of(&a, ping("p2", &new)).await, StatusCode::OK);
    assert_eq!(status_of(&a, ping("p3", &old)).await, StatusCode::OK);
    s.clock.advance(10 * 60 * 1000 + 1);
    assert_eq!(
        status_of(&a, ping("p4", &old)).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(status_of(&a, ping("p5", &new)).await, StatusCode::OK);
}

/// GitHub's answer to a rotation is not known: both secrets keep verifying
/// for a day, not longer. The next rotation first sends GitHub the stored
/// secret again and changes nothing until GitHub confirms it.
#[tokio::test]
async fn an_unconfirmed_rotation_is_bounded_and_confirmed_before_the_next() {
    let s = Stack::new().await;
    let app = s.replica();
    let confirmed = s.register(&app).await;
    let ping = |id: &str, secret: &str| delivery(Some(APP), "ping", id, b"{}", secret.as_bytes());
    let rotate = || api("POST", "/v1/orgs/acme/github-apps/42/webhook-secret", None);

    s.github.script("PATCH /app/hook/config", 500, "{}");
    assert_eq!(status_of(&app, rotate()).await, StatusCode::BAD_GATEWAY);
    let first = s.github.last_secret();
    s.clock.advance(23 * 60 * 60 * 1000);
    assert_eq!(
        status_of(&app, ping("p1", &confirmed)).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&app, ping("p2", &first)).await, StatusCode::OK);

    // GitHub still does not answer: the stored secret is sent again first,
    // and nothing changes.
    s.github.script("PATCH /app/hook/config", 500, "{}");
    assert_eq!(status_of(&app, rotate()).await, StatusCode::BAD_GATEWAY);
    assert_eq!(
        s.github.last_secret(),
        first,
        "the stored secret, sent again"
    );
    assert_eq!(
        status_of(&app, ping("p3", &confirmed)).await,
        StatusCode::OK
    );
    assert_eq!(status_of(&app, ping("p4", &first)).await, StatusCode::OK);

    s.clock.advance(60 * 60 * 1000 + 1);
    assert_eq!(
        status_of(&app, ping("p5", &confirmed)).await,
        StatusCode::UNAUTHORIZED,
        "a day after the unconfirmed rotation, the old secret stops"
    );
    assert_eq!(status_of(&app, ping("p6", &first)).await, StatusCode::OK);
}

/// GitHub refuses a new secret: it applied nothing, so the old secret is put
/// back and the new one does not verify.
#[tokio::test]
async fn a_refused_rotation_puts_the_old_secret_back() {
    let s = Stack::new().await;
    let app = s.replica();
    let old = s.register(&app).await;
    s.github
        .script("PATCH /app/hook/config", 422, r#"{"message": "no"}"#);
    let rotate = api("POST", "/v1/orgs/acme/github-apps/42/webhook-secret", None);
    assert_eq!(status_of(&app, rotate).await, StatusCode::BAD_REQUEST);
    let refused = s.github.last_secret();
    let ping = |id: &str, secret: &str| delivery(Some(APP), "ping", id, b"{}", secret.as_bytes());
    assert_eq!(status_of(&app, ping("r1", &old)).await, StatusCode::OK);
    assert_eq!(
        status_of(&app, ping("r2", &refused)).await,
        StatusCode::UNAUTHORIZED
    );
    assert!(s.db.github_app(APP).await.unwrap().unwrap().hook_confirmed);
}

/// Rotations of one App run one at a time: while another replica holds the
/// rotation, a second is refused and changes nothing (red team G2 M4).
#[tokio::test]
async fn a_rotation_while_another_runs_is_refused() {
    let s = Stack::new().await;
    let app = s.replica();
    let old = s.register(&app).await;
    let patches = s.github.seen("PATCH /app/hook/config").len();
    assert!(s
        .db
        .claim_github_app_hook(APP, 1_000, 1_000 + 60_000)
        .await
        .unwrap());

    let rotate = || api("POST", "/v1/orgs/acme/github-apps/42/webhook-secret", None);
    assert_eq!(status_of(&app, rotate()).await, StatusCode::CONFLICT);
    assert_eq!(s.github.seen("PATCH /app/hook/config").len(), patches);
    let ping = delivery(Some(APP), "ping", "c1", b"{}", old.as_bytes());
    assert_eq!(status_of(&app, ping).await, StatusCode::OK);

    s.clock.advance(60_001);
    assert_eq!(
        status_of(&app, rotate()).await,
        StatusCode::NO_CONTENT,
        "the claim lapsed"
    );
}

/// An installation on an account named like the org, but not the one that
/// owns the App, is not believed from a delivery while the org records no
/// account id (red team G2 M3): a login can be renamed and taken. An admin
/// adds it with Find installations, by confirming that installation once
/// its account is shown (red team B8).
#[tokio::test]
async fn a_delivery_does_not_add_an_installation_on_another_account_named_like_the_org() {
    let s = Stack::new().await;
    let app = s.replica();
    let secret = s.register(&app).await;
    s.github.script(
        "GET /app/installations/9",
        200,
        r#"{"id": 9, "account": {"login": "acme", "id": 99}}"#,
    );
    let body = installation_body(9, "created", "acme");
    let resp = app
        .clone()
        .oneshot(delivery(
            Some(APP),
            "installation",
            "m3",
            &body,
            secret.as_bytes(),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(s
        .db
        .get_connection("github-install-9")
        .await
        .unwrap()
        .is_none());

    s.github.script(
        "GET /app/installations",
        200,
        r#"[{"id": 9, "account": {"login": "acme", "id": 99}}]"#,
    );
    let sync = api("POST", "/v1/orgs/acme/github-apps/42/sync?confirm=9", None);
    assert_eq!(status_of(&app, sync).await, StatusCode::OK);
    let conn =
        s.db.get_connection("github-install-9")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(conn.org.as_deref(), Some("acme"));
}

/// An App whose webhook posts elsewhere is not pointed here until the admin
/// confirms; a refused webhook update keeps nothing.
#[tokio::test]
async fn registration_asks_before_replacing_a_webhook_url_and_keeps_nothing_on_refusal() {
    let s = Stack::new().await;
    let app = s.replica();
    let register = |replace: bool| {
        api(
            "POST",
            "/v1/orgs/acme/github-apps",
            Some(serde_json::json!({
                "app_id": APP, "private_key": pem(), "replace_webhook_url": replace,
            })),
        )
    };

    s.github.script(
        "GET /app/hook/config",
        200,
        r#"{"url": "https://elsewhere.example/hook"}"#,
    );
    let resp = app.clone().oneshot(register(false)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["code"], "webhook_url_differs");
    assert_eq!(body["current_url"], "https://elsewhere.example/hook");
    assert!(s.github.seen("PATCH /app/hook/config").is_empty());
    assert!(s.db.github_app(APP).await.unwrap().is_none());

    s.github.script(
        "GET /app/hook/config",
        200,
        r#"{"url": "https://elsewhere.example/hook"}"#,
    );
    s.github
        .script("PATCH /app/hook/config", 422, r#"{"message": "no"}"#);
    let resp = app.clone().oneshot(register(true)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(s.db.github_app(APP).await.unwrap().is_none());
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    assert!(s.secrets.get(&scope, "github-app-42-key").await.is_err());

    s.github.script(
        "GET /app/hook/config",
        200,
        r#"{"url": "https://elsewhere.example/hook"}"#,
    );
    let resp = app.clone().oneshot(register(true)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let patch: serde_json::Value =
        serde_json::from_str(&s.github.seen("PATCH /app/hook/config").last().unwrap().body)
            .unwrap();
    assert_eq!(patch["url"], format!("{PUBLIC_URL}/webhooks/github"));
    assert!(s.db.github_app(APP).await.unwrap().unwrap().hook_confirmed);
}

fn installation_body(id: u64, action: &str, login: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "action": action,
        "installation": { "id": id, "account": { "login": login, "id": 999 } },
        "repositories": [],
    }))
    .unwrap()
}

/// An installation delivery of a registered App is believed once GitHub
/// confirms the installation to the App's key: the account is GitHub's
/// answer. One GitHub does not list is ignored, and the connection of
/// another App's installation is left as it is.
#[tokio::test]
async fn installation_deliveries_are_confirmed_with_github() {
    let s = Stack::new().await;
    let app = s.replica();
    let secret = s.register(&app).await;
    let install = |id: u64, action: &str, login: &str, delivery_id: &str| {
        delivery(
            Some(APP),
            "installation",
            delivery_id,
            &installation_body(id, action, login),
            secret.as_bytes(),
        )
    };

    assert_eq!(
        status_of(&app, install(5, "created", "globex", "i1")).await,
        StatusCode::OK
    );
    let conn =
        s.db.get_connection("github-install-5")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(github_app_of(&conn), Some(APP));
    assert_eq!(conn.org.as_deref(), Some("acme"));
    assert_eq!(conn.account_login.as_deref(), Some("acme"));
    assert_eq!(conn.account_id, Some(7));
    let confirm = s.github.seen("GET /app/installations/5");
    assert_eq!(confirm.len(), 1);
    assert_eq!(jwt_issuer(&confirm[0].auth), APP.to_string());

    assert_eq!(
        status_of(&app, install(6, "created", "acme", "i2")).await,
        StatusCode::OK
    );
    assert!(s
        .db
        .get_connection("github-install-6")
        .await
        .unwrap()
        .is_none());

    let server_app = ForgeConnection {
        id: "github-install-8".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("globex".into()),
        installation_id: Some(8),
        account_id: Some(8),
        account_login: Some("globex".into()),
    };
    s.db.put_connection(&server_app).await.unwrap();
    for (action, id) in [("deleted", "i3"), ("suspend", "i4"), ("created", "i5")] {
        assert_eq!(
            status_of(&app, install(8, action, "globex", id)).await,
            StatusCode::OK
        );
    }
    assert_eq!(
        s.db.get_connection("github-install-8").await.unwrap(),
        Some(server_app)
    );
    assert!(s.github.seen("GET /app/installations/8").is_empty());
}

/// The `iss` claim of the App JWT in an `Authorization: Bearer` header.
fn jwt_issuer(auth: &str) -> String {
    use base64::Engine;
    let token = auth.trim_start_matches("Bearer ");
    let claims = token.split('.').nth(1).unwrap();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .unwrap();
    let claims: serde_json::Value = serde_json::from_slice(&claims).unwrap();
    match &claims["iss"] {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Whether the JWT in `auth` was signed by the key whose public half is
/// `public`.
fn signed_by(auth: &str, public: &str) -> bool {
    let token = auth.trim_start_matches("Bearer ");
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.validate_exp = false;
    validation.required_spec_claims.clear();
    jsonwebtoken::decode::<serde_json::Value>(
        token,
        &jsonwebtoken::DecodingKey::from_rsa_pem(public.as_bytes()).unwrap(),
        &validation,
    )
    .is_ok()
}

/// A connection of a registered App mints with that App's key, not the
/// server's; once the key is replaced, the next token is minted with the
/// new key.
#[tokio::test]
async fn an_apps_connection_mints_with_the_apps_key_and_a_replaced_key() {
    let s = Stack::new().await;
    let app = s.replica();
    s.register(&app).await;
    s.app_connection().await;
    let server_pem = &keys()[1].0;
    let forge = RegistryForge::new(
        s.db.clone(),
        s.secrets.clone(),
        Some(SERVER_APP.to_string()),
        Some(server_pem.clone()),
    )
    .with_github_apps(s.db.clone());

    let cred = forge
        .mint_checkout_credential(&acme_app(), true)
        .await
        .expect("mints");
    assert_eq!(cred.token, "ghs_inst5");
    let minted = s.github.seen("POST /app/installations/5/access_tokens");
    assert_eq!(minted.len(), 1, "{minted:?}");
    assert_eq!(jwt_issuer(&minted[0].auth), APP.to_string());
    assert!(signed_by(&minted[0].auth, &keys()[0].1));

    let replace = api(
        "PUT",
        "/v1/orgs/acme/github-apps/42/key",
        Some(serde_json::json!({ "private_key": server_pem })),
    );
    assert_eq!(status_of(&app, replace).await, StatusCode::NO_CONTENT);
    forge
        .mint_checkout_credential(&acme_app(), true)
        .await
        .expect("mints");
    let minted = s.github.seen("POST /app/installations/5/access_tokens");
    let last = &minted.last().unwrap().auth;
    assert!(signed_by(last, &keys()[1].1), "the new key signs");
    assert!(!signed_by(last, &keys()[0].1));
}

/// Registered Apps share a capped number of delivery slots: with none
/// free, an App's delivery is answered 503, and the server's still runs.
#[tokio::test]
async fn registered_apps_have_a_capped_share_of_delivery_slots() {
    let s = Stack::new().await;
    let secret = s.register(&s.replica()).await;
    let app = router(
        s.state()
            .with_registered_app_delivery_slots(0, 4, std::time::Duration::ZERO),
    );
    let own = delivery(Some(APP), "ping", "s1", b"{}", secret.as_bytes());
    assert_eq!(status_of(&app, own).await, StatusCode::SERVICE_UNAVAILABLE);
    let server = delivery(None, "ping", "s2", b"{}", SERVER_SECRET);
    assert_eq!(status_of(&app, server).await, StatusCode::OK);
}

/// An App a connection mints with is not removed; the list shows neither
/// its key nor its secret; once its last connection is gone it is removed
/// with its secrets.
#[tokio::test]
async fn an_app_in_use_is_kept_and_the_list_leaks_nothing() {
    let s = Stack::new().await;
    let app = s.replica();
    let secret = s.register(&app).await;
    s.app_connection().await;

    let resp = app
        .clone()
        .oneshot(api("GET", "/v1/orgs/acme/github-apps", None))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let raw = text(resp).await;
    assert!(raw.contains("github-install-5"), "{raw}");
    assert!(
        !raw.contains("PRIVATE KEY") && !raw.contains(&secret),
        "{raw}"
    );

    let delete = || api("DELETE", "/v1/orgs/acme/github-apps/42", None);
    assert_eq!(status_of(&app, delete()).await, StatusCode::CONFLICT);
    s.db.delete_connection(
        "github-install-5",
        scarab_forge::ConnectionChange { by: "test", at: 0 },
    )
    .await
    .unwrap();
    assert_eq!(status_of(&app, delete()).await, StatusCode::NO_CONTENT);
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    assert!(s.secrets.get(&scope, "github-app-42-key").await.is_err());
    assert!(s
        .secrets
        .get(&scope, "github-app-42-hook-hmac")
        .await
        .is_err());
}

/// An admin moves a connection to a registered App only once GitHub
/// confirms, to that App's key, that the installation is the App's.
#[tokio::test]
async fn a_connection_moves_to_an_app_github_confirms() {
    let s = Stack::new().await;
    let app = s.replica();
    s.register(&app).await;
    s.db.put_connection(&ForgeConnection {
        id: "github-install-5".into(),
        kind: ForgeKind::GitHub,
        base_url: s.github.base.clone(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: Some(5),
        account_id: Some(7),
        account_login: Some("acme".into()),
    })
    .await
    .unwrap();
    let set = |app_id: Option<u64>| {
        api(
            "PUT",
            "/v1/connections/github-install-5/github-app",
            Some(serde_json::json!({ "app_id": app_id })),
        )
    };

    s.github.script("GET /app/installations/5", 404, "{}");
    let refused = app.clone().oneshot(set(Some(APP))).await.unwrap();
    assert!(refused.status().is_client_error(), "{}", refused.status());
    let conn =
        s.db.get_connection("github-install-5")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(github_app_of(&conn), None);

    let moved = app.clone().oneshot(set(Some(APP))).await.unwrap();
    assert!(moved.status().is_success(), "{}", text(moved).await);
    let conn =
        s.db.get_connection("github-install-5")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(github_app_of(&conn), Some(APP));
}

/// The connection page asks GitHub, with the key of the App the connection
/// mints with, whether that App reaches the connection's installation: a
/// 404 is another App's installation, a 5xx is not known (never "another
/// App"), and the list shows the last answer without asking GitHub.
#[tokio::test]
async fn the_installation_check_tells_another_apps_installation_from_a_failed_call() {
    let s = Stack::new().await;
    let app = s.replica();
    s.register(&app).await;
    s.app_connection().await;
    let check = || async {
        let resp = app
            .clone()
            .oneshot(api(
                "GET",
                "/v1/connections/github-install-5/installation",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        serde_json::from_str::<serde_json::Value>(&text(resp).await).unwrap()
    };

    let reachable = check().await;
    assert_eq!(reachable["status"], "reachable", "{reachable}");
    assert_eq!(reachable["app_id"], APP);
    assert_eq!(reachable["installation_id"], 5);
    let asked = s.github.seen("GET /app/installations/5");
    assert_eq!(jwt_issuer(&asked.last().unwrap().auth), APP.to_string());

    // Within a minute the answer is reused: GitHub is not asked again.
    s.github.script(
        "GET /app/installations/5",
        404,
        r#"{"message":"Not Found"}"#,
    );
    assert_eq!(check().await["status"], "reachable");
    assert_eq!(s.github.seen("GET /app/installations/5").len(), 1);

    s.clock.advance(60_000);
    assert_eq!(check().await["status"], "not_found");

    // A failure says what kind it was, never GitHub's text.
    s.clock.advance(60_000);
    s.github
        .script("GET /app/installations/5", 502, "upstream body text");
    let failed = check().await;
    assert_eq!(failed["status"], "unknown", "{failed}");
    let detail = failed["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.is_empty() && !detail.contains("upstream"),
        "{detail}"
    );

    let asked_before = s.github.seen("GET /app/installations/5").len();
    let resp = app
        .clone()
        .oneshot(api("GET", "/v1/connections?org=acme", None))
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(list[0]["installation_check"]["status"], "unknown", "{list}");
    assert_eq!(
        s.github.seen("GET /app/installations/5").len(),
        asked_before,
        "the list does not ask GitHub"
    );
}

/// A server App key in the secret store that is not text cannot be a PEM
/// key: moving a connection to the server's App is refused with 400, the
/// admin's to fix, not a server error.
#[tokio::test]
async fn a_move_to_the_server_app_with_a_key_that_is_not_text_is_400() {
    let s = Stack::new().await;
    let app = s.replica();
    s.register(&app).await;
    s.app_connection().await;
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            scarab_secrets::Secret {
                key: "github-app".into(),
                value: vec![0xff, 0xfe, 0x00],
            },
        )
        .await
        .unwrap();
    let resp = app
        .clone()
        .oneshot(api(
            "PUT",
            "/v1/connections/github-install-5/github-app",
            Some(serde_json::json!({ "app_id": null })),
        ))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "{}",
        text(resp).await
    );
}

/// A secret store that counts its reads.
struct CountingSecrets {
    inner: FakeSecrets,
    gets: std::sync::atomic::AtomicUsize,
}

impl CountingSecrets {
    fn gets(&self) -> usize {
        self.gets.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl SecretProvider for CountingSecrets {
    async fn get(
        &self,
        scope: &SecretScope,
        key: &str,
    ) -> Result<scarab_secrets::Secret, scarab_secrets::SecretError> {
        self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.get(scope, key).await
    }
    async fn put(
        &self,
        scope: &SecretScope,
        secret: scarab_secrets::Secret,
    ) -> Result<(), scarab_secrets::SecretError> {
        self.inner.put(scope, secret).await
    }
    async fn put_if_absent(
        &self,
        scope: &SecretScope,
        secret: scarab_secrets::Secret,
    ) -> Result<bool, scarab_secrets::SecretError> {
        self.inner.put_if_absent(scope, secret).await
    }
    async fn list_scoped(
        &self,
        scope: &SecretScope,
    ) -> Result<Vec<String>, scarab_secrets::SecretError> {
        self.inner.list_scoped(scope).await
    }
    async fn delete(
        &self,
        scope: &SecretScope,
        key: &str,
    ) -> Result<(), scarab_secrets::SecretError> {
        self.inner.delete(scope, key).await
    }
}

fn seeded_app(app_id: u64, org: &str) -> scarab_forge::RegisteredGithubApp {
    scarab_forge::RegisteredGithubApp {
        app_id,
        org: org.into(),
        slug: format!("app-{app_id}"),
        name: format!("App {app_id}"),
        owner_login: "acme".into(),
        owner_id: 7,
        html_url: format!("https://github.com/apps/app-{app_id}"),
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: true,
        registered_by: "alice".into(),
        registered_at: 1,
        key_replaced_at: None,
    }
}

/// Posts with a wrong signature read a registered App's secrets at most once
/// per two seconds (red team G2 M1). An App id found unregistered is read
/// again, for a signed delivery, after two seconds: an App registered on
/// another replica is not refused for the thirty seconds the id is kept
/// (review M4). Paused tokio time.
#[tokio::test(start_paused = true)]
async fn bad_signatures_read_an_app_at_most_once_per_interval() {
    let db = Arc::new(InMemoryDb::new());
    db.insert_github_app(&seeded_app(APP, "acme"))
        .await
        .unwrap();
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    let secrets = Arc::new(CountingSecrets {
        inner: FakeSecrets::new().with_secret(&scope, "github-app-42-hook-hmac", b"right"),
        gets: Default::default(),
    });
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_github_webhook_secret(SERVER_SECRET.to_vec())
            .with_forge_connections(db.clone())
            .with_github_apps(db.clone())
            .with_secrets(secrets.clone())
            .with_server_github_app_id(Some(SERVER_APP)),
    );
    let ping =
        |app_id: u64, id: &str, secret: &[u8]| delivery(Some(app_id), "ping", id, b"{}", secret);

    assert_eq!(
        status_of(&app, ping(APP, "g0", b"right")).await,
        StatusCode::OK
    );
    let read_once = secrets.gets();
    for i in 0..20 {
        let bad = ping(APP, &format!("b{i}"), b"wrong");
        assert_eq!(status_of(&app, bad).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(secrets.gets(), read_once, "no read within two seconds");

    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    for i in 0..5 {
        let bad = ping(APP, &format!("c{i}"), b"wrong");
        assert_eq!(status_of(&app, bad).await, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(secrets.gets(), 2 * read_once, "one read after two seconds");

    // An unregistered id, then registered behind this replica's back:
    // answered from memory for two seconds, then read again.
    assert_eq!(
        status_of(&app, ping(77, "u0", b"seventy-seven")).await,
        StatusCode::UNAUTHORIZED
    );
    db.insert_github_app(&seeded_app(77, "acme")).await.unwrap();
    secrets
        .put(
            &scope,
            scarab_secrets::Secret {
                key: "github-app-77-hook-hmac".into(),
                value: b"seventy-seven".to_vec(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        status_of(&app, ping(77, "u1", b"seventy-seven")).await,
        StatusCode::UNAUTHORIZED
    );
    tokio::time::advance(std::time::Duration::from_secs(3)).await;
    assert_eq!(
        status_of(&app, ping(77, "u2", b"seventy-seven")).await,
        StatusCode::OK
    );
}

/// Store App `app_id`'s webhook secret, as a registration would.
async fn put_hook_secret(secrets: &FakeSecrets, app_id: u64, secret: &[u8]) {
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    secrets
        .put(
            &scope,
            scarab_secrets::Secret {
                key: format!("github-app-{app_id}-hook-hmac"),
                value: secret.to_vec(),
            },
        )
        .await
        .unwrap();
}

/// The deliveries of one Org's Apps share the Org's turns, however many
/// Apps it registered: with them held, a delivery of another App of the Org
/// is answered 503, and an App of another Org still gets a turn (red team
/// B4). One turn per Org; the held delivery waits at the stub GitHub.
#[tokio::test]
async fn one_orgs_apps_share_its_delivery_turns() {
    let s = Stack::new().await;
    let secret = s.register(&s.replica()).await;
    s.db.insert_github_app(&seeded_app(43, "acme"))
        .await
        .unwrap();
    put_hook_secret(&s.secrets, 43, b"acme-43").await;
    s.db.insert_github_app(&seeded_app(44, "globex"))
        .await
        .unwrap();
    put_hook_secret(&s.secrets, 44, b"globex-44").await;
    let app = router(s.state().with_registered_app_delivery_slots(
        16,
        1,
        std::time::Duration::ZERO,
    ));

    let (arrived, release) = s.github.park("GET /app/installations/9");
    let held = tokio::spawn({
        let app = app.clone();
        let req = delivery(
            Some(APP),
            "installation",
            "h1",
            &installation_body(9, "created", "acme"),
            secret.as_bytes(),
        );
        async move { status_of(&app, req).await }
    });
    arrived.notified().await;
    let same_org = delivery(Some(43), "ping", "h2", b"{}", b"acme-43");
    assert_eq!(
        status_of(&app, same_org).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let other_org = delivery(Some(44), "ping", "h3", b"{}", b"globex-44");
    assert_eq!(status_of(&app, other_org).await, StatusCode::OK);
    release.notify_one();
    assert_eq!(held.await.unwrap(), StatusCode::OK);
}

/// A delete of an App id no registration has is 404 and removes nothing,
/// whoever asks: another org's admin cannot remove secrets a registration
/// is about to use (red team B6). The retention sweep removes the secrets
/// of an id that has had no registration for its grace, and keeps a
/// registered App's.
#[tokio::test]
async fn orphaned_app_secrets_are_left_to_the_sweep() {
    let s = Stack::new().await;
    s.register(&s.replica()).await;
    put_hook_secret(&s.secrets, 77, b"left-behind").await;
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };

    let delete = api("DELETE", "/v1/orgs/globex/github-apps/77", None);
    assert_eq!(status_of(&s.replica(), delete).await, StatusCode::NOT_FOUND);
    assert!(s
        .secrets
        .get(&scope, "github-app-77-hook-hmac")
        .await
        .is_ok());

    let clock: Arc<dyn scarab_engine::Clock> = s.clock.clone();
    let mut seen = scarab_server::retention::OrphanedAppSecrets::default();
    // Found with no registration: kept until it has had none for the
    // grace (round-2 N6), then removed.
    assert_eq!(
        scarab_server::retention::sweep_orphaned_github_app_secrets(
            s.db.as_ref(),
            s.db.as_ref(),
            s.secrets.as_ref(),
            &clock,
            "replica-a",
            &mut seen,
        )
        .await
        .unwrap(),
        0
    );
    assert!(s
        .secrets
        .get(&scope, "github-app-77-hook-hmac")
        .await
        .is_ok());
    s.clock
        .advance(scarab_server::retention::ORPHANED_APP_SECRET_GRACE_MS);
    assert_eq!(
        scarab_server::retention::sweep_orphaned_github_app_secrets(
            s.db.as_ref(),
            s.db.as_ref(),
            s.secrets.as_ref(),
            &clock,
            "replica-a",
            &mut seen,
        )
        .await
        .unwrap(),
        1
    );
    assert!(s
        .secrets
        .get(&scope, "github-app-77-hook-hmac")
        .await
        .is_err());
    assert!(s.secrets.get(&scope, "github-app-42-key").await.is_ok());
    assert!(s
        .secrets
        .get(&scope, "github-app-42-hook-hmac")
        .await
        .is_ok());
}

/// The App registry over the InMemoryDb, where an org admin assigns an
/// installation's connection to the org just before a refused delivery's
/// clean-up of it runs: the order red team B7 found.
struct AssignedMeanwhile(Arc<InMemoryDb>);

#[async_trait::async_trait]
impl GithubAppStore for AssignedMeanwhile {
    async fn insert_github_app(
        &self,
        app: &scarab_forge::RegisteredGithubApp,
    ) -> Result<bool, scarab_forge::RegistryError> {
        self.0.insert_github_app(app).await
    }
    async fn github_app(
        &self,
        app_id: u64,
    ) -> Result<Option<scarab_forge::RegisteredGithubApp>, scarab_forge::RegistryError> {
        self.0.github_app(app_id).await
    }
    async fn github_apps_of(
        &self,
        org: &str,
    ) -> Result<Vec<scarab_forge::RegisteredGithubApp>, scarab_forge::RegistryError> {
        self.0.github_apps_of(org).await
    }
    async fn github_app_key_replaced(
        &self,
        app_id: u64,
        at: i64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        self.0.github_app_key_replaced(app_id, at).await
    }
    async fn set_github_app_hook(
        &self,
        app_id: u64,
        previous_hook_secret_until: Option<i64>,
        hook_confirmed: bool,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.0
            .set_github_app_hook(app_id, previous_hook_secret_until, hook_confirmed)
            .await
    }
    async fn claim_github_app_hook(
        &self,
        app_id: u64,
        now: i64,
        until: i64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        self.0.claim_github_app_hook(app_id, now, until).await
    }
    async fn release_github_app_hook(
        &self,
        app_id: u64,
        until: i64,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.0.release_github_app_hook(app_id, until).await
    }
    async fn insert_app_connection(
        &self,
        conn: &ForgeConnection,
    ) -> Result<bool, scarab_forge::RegistryError> {
        self.0.insert_app_connection(conn).await
    }
    async fn delete_unassigned_app_connection(
        &self,
        id: &str,
        app_id: u64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        let assigned = self
            .0
            .assign_connection_org(
                id,
                "acme",
                scarab_forge::ConnectionChange { by: "test", at: 0 },
                &|_| None,
            )
            .await?;
        assert!(assigned.is_ok(), "the admin's assignment goes through");
        self.0.delete_unassigned_app_connection(id, app_id).await
    }
    async fn delete_github_app(
        &self,
        app_id: u64,
    ) -> Result<scarab_forge::GithubAppDelete, scarab_forge::RegistryError> {
        self.0.delete_github_app(app_id).await
    }
    async fn connections_of_github_app(
        &self,
        app_id: u64,
    ) -> Result<Vec<String>, scarab_forge::RegistryError> {
        self.0.connections_of_github_app(app_id).await
    }
    async fn set_connection_github_app(
        &self,
        id: &str,
        app_id: Option<u64>,
        server_credential_ref: &str,
    ) -> Result<(), scarab_forge::RegistryError> {
        self.0
            .set_connection_github_app(id, app_id, server_credential_ref)
            .await
    }
}

/// A delivery refused for an installation removes its connection only while
/// nobody assigned it: one an org admin assigned in the meantime keeps its
/// row and its org (red team B7).
#[tokio::test]
async fn a_refused_delivery_keeps_a_connection_assigned_meanwhile() {
    let s = Stack::new().await;
    let secret = s.register(&s.replica()).await;
    s.github.script(
        "GET /app/installations/6",
        200,
        r#"{ "id": 6, "account": { "login": "globex", "id": 99 } }"#,
    );
    let app = router(
        s.state()
            .with_github_apps(Arc::new(AssignedMeanwhile(s.db.clone()))),
    );
    let install = delivery(
        Some(APP),
        "installation",
        "r1",
        &installation_body(6, "created", "globex"),
        secret.as_bytes(),
    );
    assert_eq!(status_of(&app, install).await, StatusCode::OK);
    let conn =
        s.db.get_connection("github-install-6")
            .await
            .unwrap()
            .expect("the assigned connection is kept");
    assert_eq!(conn.org.as_deref(), Some("acme"));
}

/// Find installations registers an installation on an account known to be
/// the org's only by its login once the admin confirms that installation:
/// until then it is answered `needs_confirmation` and no connection is made
/// (red team B8).
#[tokio::test]
async fn find_installations_asks_before_registering_by_login() {
    let s = Stack::new().await;
    let app = s.replica();
    s.register(&app).await;
    let listed = r#"[{ "id": 6, "account": { "login": "acme", "id": 99 } }]"#;
    s.github.script("GET /app/installations", 200, listed);
    s.github.script("GET /app/installations", 200, listed);
    let sync = |query: &str| {
        api(
            "POST",
            &format!("/v1/orgs/acme/github-apps/42/sync{query}"),
            None,
        )
    };

    let resp = app.clone().oneshot(sync("")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    let found = &body["installations"][0];
    assert_eq!(found["outcome"], "needs_confirmation", "{body}");
    assert_eq!(found["account_id"], 99);
    assert!(s
        .db
        .get_connection("github-install-6")
        .await
        .unwrap()
        .is_none());

    let resp = app.clone().oneshot(sync("?confirm=6")).await.unwrap();
    let body: serde_json::Value = serde_json::from_str(&text(resp).await).unwrap();
    assert_eq!(body["installations"][0]["outcome"], "registered", "{body}");
    let conn =
        s.db.get_connection("github-install-6")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(conn.org.as_deref(), Some("acme"));
    assert_eq!(conn.account_id, Some(99));
}

/// A rotation whose GitHub call is held back by rate limits stops before
/// its two-minute claim lapses, so no PATCH of it lands after another
/// rotation's (round-2 N3): GitHub answers 429 with `retry-after: 60`
/// three times, which the client would wait out for two minutes. The
/// rotation answers 502 at 90 seconds, sends nothing after, and the old
/// secret still verifies.
///
/// Tokio time is paused once the App is registered, and the test moves it
/// one second at a time: the stub answers over a real socket, and tokio
/// would otherwise jump paused time to the next timer while a request is
/// on the wire, firing the client's 30-second timeout. Tokio does not move
/// paused time on its own while a blocking task runs, so one is held open
/// for the length of the test.
#[tokio::test]
async fn a_rotation_held_back_by_rate_limits_ends_inside_its_claim() {
    let s = Stack::new().await;
    let app = s.replica();
    let old = s.register(&app).await;
    for _ in 0..3 {
        s.github.script_with(
            "PATCH /app/hook/config",
            429,
            "slow down",
            Some(("retry-after", "60".into())),
        );
    }
    tokio::time::pause();
    let (hold, held) = std::sync::mpsc::channel::<()>();
    let inhibit = tokio::task::spawn_blocking(move || held.recv());
    let patches = || s.github.seen("PATCH /app/hook/config").len();

    let started = tokio::time::Instant::now();
    let rotation = tokio::spawn({
        let app = app.clone();
        let req = api("POST", "/v1/orgs/acme/github-apps/42/webhook-secret", None);
        async move { (status_of(&app, req).await, started.elapsed()) }
    });
    for _ in 0..200 {
        // Let the request on the wire, if any, reach the stub and come
        // back before the clock moves.
        for _ in 0..256 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
    }
    let (status, took) = rotation.await.unwrap();
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(took <= std::time::Duration::from_secs(91), "{took:?}");
    // The registration's PATCH, then the rotation's at 0 and 60 seconds;
    // the one due at 120 seconds is never sent.
    assert_eq!(patches(), 3);

    hold.send(()).unwrap();
    inhibit.await.unwrap().unwrap();
    let ping = delivery(Some(APP), "ping", "rl1", b"{}", old.as_bytes());
    assert_eq!(status_of(&app, ping).await, StatusCode::OK);
}
