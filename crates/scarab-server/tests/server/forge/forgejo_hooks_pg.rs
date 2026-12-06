//! Each Forgejo connection's own webhook secret and endpoint (flow audit A1),
//! on Postgres with the production secret store, the real router and the
//! real Forgejo adapter.
//!
//! Before, one server-wide secret verified every Forgejo delivery at
//! `/webhooks/forgejo` and was given to every Forgejo host an org admin
//! connected, so the admin of one host could sign a push naming another
//! org's repository. Now a connection's hooks post to
//! `/webhooks/forgejo/{id}` with a secret only it has, that endpoint takes a
//! delivery only for a repository bound through it, and the shared endpoint
//! takes only repositories whose hook has not moved yet.
//!
//! Forgejo is a stub HTTP server (a true external, ADR-0017) that keeps the
//! hooks it is given, with their secrets. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::{fresh_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgeKind, ForgePort, RepoHook, RepoRef,
};
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_server::forge_router::RegistryForge;
use scarab_server::forgejo_hook_move::{
    spawn_hook_move, HookMove, HookMoveReport, HOOK_MOVE_LEASE,
};
use scarab_server::{router, AppState, LogService, FORGE_CREDENTIALS_ORG};
use scarab_testkit::{FakeClock, FakeForge, InMemoryObjectStore};

const PUBLIC_URL: &str = "https://scarab.test";
/// The server-wide secret of the shared endpoint.
const SHARED_SECRET: &[u8] = b"shared-forgejo-secret";

const CI_YAML: &str = r#"
on:
  push: {}
  pull_request: {}
  tag: {}
  release: {}
  comment: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

/// A hook the stub holds.
#[derive(Clone, Debug)]
struct StubHook {
    id: u64,
    url: String,
    secret: Option<String>,
}

#[derive(Default)]
struct StubState {
    /// `owner/name` → its hooks.
    hooks: BTreeMap<String, Vec<StubHook>>,
    next_id: u64,
    /// Repos `/user/repos` lists.
    repos: Vec<(String, String)>,
    /// Every hook request, in the order served: `GET acme/app`,
    /// `POST acme/app 901` (the hook made), `DELETE acme/app 900 204`.
    log: Vec<String>,
    /// Every hook made, deleted or not.
    made: Vec<StubHook>,
    /// Holds hook creates for one repository until the set number arrive.
    post_gate: Option<PostGate>,
}

/// Holds the first `left` hook creates for `repo`, each until all of them
/// have arrived, so the registrations making them are under way at once.
/// `arrived` is told of each.
struct PostGate {
    repo: String,
    left: usize,
    barrier: Arc<tokio::sync::Barrier>,
    arrived: Arc<tokio::sync::Notify>,
}

type Stub = Arc<Mutex<StubState>>;

/// A Forgejo that keeps the hooks it is given.
async fn stub_forgejo(repos: &[(&str, &str)]) -> (String, Stub) {
    let state: Stub = Arc::new(Mutex::new(StubState {
        next_id: 1,
        repos: repos
            .iter()
            .map(|(o, n)| (o.to_string(), n.to_string()))
            .collect(),
        ..Default::default()
    }));
    let s = state.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri, body: String| {
        let s = s.clone();
        async move {
            let path = uri.path().to_string();
            let parts: Vec<&str> = path.trim_start_matches("/api/v1/").split('/').collect();
            if let (true, ["repos", o, n, "hooks"]) = (method == Method::POST, parts.as_slice()) {
                let held = {
                    let mut st = s.lock().unwrap();
                    let repo = format!("{o}/{n}");
                    st.post_gate
                        .as_mut()
                        .filter(|g| g.repo == repo && g.left > 0)
                        .map(|g| {
                            g.left -= 1;
                            (g.barrier.clone(), g.arrived.clone())
                        })
                };
                if let Some((barrier, arrived)) = held {
                    arrived.notify_one();
                    barrier.wait().await;
                }
            }
            let mut st = s.lock().unwrap();
            let answer: Response = match (method, parts.as_slice()) {
                (Method::GET, ["user", "repos"]) => {
                    let page = uri.query().unwrap_or_default().contains("page=1&");
                    let items: Vec<Value> = if page {
                        st.repos
                            .iter()
                            .map(|(o, n)| json!({ "name": n, "owner": { "login": o } }))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    axum::Json(items).into_response()
                }
                (Method::GET, ["repos", o, n, "hooks"]) => {
                    st.log.push(format!("GET {o}/{n}"));
                    // Every hook on the first page, none after it.
                    let later = uri
                        .query()
                        .unwrap_or_default()
                        .split('&')
                        .any(|kv| kv.starts_with("page=") && kv != "page=1");
                    let hooks = match later {
                        true => Vec::new(),
                        false => st
                            .hooks
                            .get(&format!("{o}/{n}"))
                            .cloned()
                            .unwrap_or_default(),
                    };
                    let listed: Vec<Value> = hooks
                        .iter()
                        .map(|h| json!({ "id": h.id, "url": h.url }))
                        .collect();
                    axum::Json(listed).into_response()
                }
                (Method::POST, ["repos", o, n, "hooks"]) => {
                    let repo = format!("{o}/{n}");
                    let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let id = st.next_id;
                    st.log.push(format!("POST {repo} {id}"));
                    st.next_id += 1;
                    let made = StubHook {
                        id,
                        url: body["config"]["url"].as_str().unwrap_or_default().into(),
                        secret: body["config"]["secret"].as_str().map(str::to_string),
                    };
                    st.made.push(made.clone());
                    st.hooks.entry(repo).or_default().push(made);
                    (StatusCode::CREATED, axum::Json(json!({ "id": id }))).into_response()
                }
                (Method::DELETE, ["repos", o, n, "hooks", id]) => {
                    let id: u64 = id.parse().unwrap_or_default();
                    let hooks = st.hooks.entry(format!("{o}/{n}")).or_default();
                    let held = hooks.len();
                    hooks.retain(|h| h.id != id);
                    // Forgejo answers 404 for a hook already gone.
                    let status = if hooks.len() < held {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::NOT_FOUND
                    };
                    st.log
                        .push(format!("DELETE {o}/{n} {id} {}", status.as_u16()));
                    status.into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            };
            answer
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state)
}

fn hooks_of(stub: &Stub, repo: &str) -> Vec<StubHook> {
    stub.lock()
        .unwrap()
        .hooks
        .get(repo)
        .cloned()
        .unwrap_or_default()
}

struct Stack {
    tdb: TestDb,
    app: axum::Router,
    pg: Arc<PostgresDb>,
    secrets: Arc<scarab_secrets_postgres::PostgresSecrets>,
    registry: Arc<RegistryForge>,
    /// Reads of a webhook secret through the server's secret store.
    hook_secret_reads: Arc<AtomicUsize>,
    /// The order two first writes of a webhook secret take, once armed.
    secret_race: Arc<SecretRace>,
}

/// The production secret store, counting the reads of webhook secrets.
struct CountingSecrets {
    inner: Arc<scarab_secrets_postgres::PostgresSecrets>,
    hook_secret_reads: Arc<AtomicUsize>,
    race: Arc<SecretRace>,
}

/// Puts two first writes of a connection's webhook secret in the order
/// that splits them, once armed: both read it as absent before either
/// writes, and the second writes only after the first has read back what
/// it wrote.
#[derive(Default)]
struct SecretRace {
    armed: std::sync::atomic::AtomicBool,
    reads: AtomicUsize,
    writes: AtomicUsize,
    both_read: tokio::sync::Notify,
    first_read_back: tokio::sync::Notify,
}

impl SecretRace {
    /// Called after a read of a webhook secret.
    async fn read(&self) {
        if !self.armed.load(Ordering::SeqCst) {
            return;
        }
        match self.reads.fetch_add(1, Ordering::SeqCst) {
            // The first two reads wait for each other.
            0 => self.both_read.notified().await,
            1 => self.both_read.notify_one(),
            2 => self.first_read_back.notify_one(),
            _ => {}
        }
    }

    /// Called before a write of a webhook secret.
    async fn write(&self) {
        if self.armed.load(Ordering::SeqCst) && self.writes.fetch_add(1, Ordering::SeqCst) == 1 {
            self.first_read_back.notified().await;
        }
    }
}

#[async_trait::async_trait]
impl SecretProvider for CountingSecrets {
    async fn get(
        &self,
        scope: &SecretScope,
        key: &str,
    ) -> Result<Secret, scarab_secrets::SecretError> {
        let hook_secret = key.ends_with("-webhook-secret");
        if hook_secret {
            self.hook_secret_reads.fetch_add(1, Ordering::SeqCst);
        }
        let read = self.inner.get(scope, key).await;
        if hook_secret {
            self.race.read().await;
        }
        read
    }
    async fn put(
        &self,
        scope: &SecretScope,
        secret: Secret,
    ) -> Result<(), scarab_secrets::SecretError> {
        if secret.key.ends_with("-webhook-secret") {
            self.race.write().await;
        }
        self.inner.put(scope, secret).await
    }
    async fn put_if_absent(
        &self,
        scope: &SecretScope,
        secret: Secret,
    ) -> Result<bool, scarab_secrets::SecretError> {
        if secret.key.ends_with("-webhook-secret") {
            self.race.write().await;
        }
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

impl Stack {
    async fn send(&self, req: Request<Body>) -> (StatusCode, String) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, String) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        let req = match body {
            Some(b) => req.body(Body::from(b.to_string())).unwrap(),
            None => req.body(Body::empty()).unwrap(),
        };
        self.send(req).await
    }

    /// Create a Forgejo connection for `org` on `base`; its id.
    async fn create(&self, org: &str, base: &str) -> String {
        let (st, b) = self
            .call(
                "POST",
                "/v1/connections",
                Some(
                    json!({ "org": org, "kind": "forgejo", "base_url": base, "credential": "tok" }),
                ),
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        v["id"].as_str().unwrap().to_string()
    }

    async fn bind(&self, id: &str, owner: &str, name: &str) -> String {
        let (st, b) = self
            .call(
                "POST",
                &format!("/v1/connections/{id}/repos"),
                Some(json!({ "owner": owner, "name": name })),
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let v: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["webhook_registered"], true, "{b}");
        b
    }

    async fn stored_secret(&self, id: &str) -> Option<String> {
        self.secrets
            .get(
                &SecretScope::Org {
                    org: FORGE_CREDENTIALS_ORG.into(),
                },
                &format!("{id}-webhook-secret"),
            )
            .await
            .ok()
            .map(|s| String::from_utf8(s.value).unwrap())
    }

    async fn runs(&self) -> usize {
        self.pg.active_runs().await.unwrap().len()
    }

    /// The server's startup move, run to its end: per connection, the
    /// repositories whose hook it left on the shared endpoint.
    async fn move_hooks(&self) -> BTreeMap<String, Vec<RepoRef>> {
        self.move_hooks_report().await.not_moved
    }

    /// The server's startup move, run to its end, as `replica-a`.
    async fn move_hooks_report(&self) -> HookMoveReport {
        spawn_hook_move(HookMove {
            db: self.pg.clone(),
            connections: self.pg.clone(),
            secrets: self.secrets.clone(),
            adapters: self.registry.clone(),
            public_url: PUBLIC_URL.into(),
            owner: "replica-a".into(),
            shared_secret_set: true,
        })
        .await
        .unwrap()
    }
}

async fn stack() -> Option<Stack> {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let secrets = Arc::new(scarab_secrets_postgres::PostgresSecrets::with_keys(
        tdb.pool.clone(),
        scarab_secrets_postgres::MasterKeySet::new(vec![[7u8; 32]]).unwrap(),
    ));
    secrets.migrate().await.unwrap();
    let registry = Arc::new(RegistryForge::new(pg.clone(), secrets.clone(), None, None));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    // `.scarab/` is read through a fake (an external); hooks go through the
    // real adapter to the stub.
    let reads: Arc<dyn ForgePort> =
        Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let hook_secret_reads = Arc::new(AtomicUsize::new(0));
    let secret_race = Arc::new(SecretRace::default());
    let counted = Arc::new(CountingSecrets {
        inner: secrets.clone(),
        hook_secret_reads: hook_secret_reads.clone(),
        race: secret_race.clone(),
    });
    let app = router(
        AppState::new(pg.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_public_url(PUBLIC_URL)
            .with_forgejo_webhook_secret(SHARED_SECRET.to_vec())
            .with_forge_connections(pg.clone())
            .with_secrets(counted)
            .with_forge(reads)
            .with_forge_adapters(registry.clone()),
    );
    Some(Stack {
        tdb,
        app,
        pg,
        secrets,
        registry,
        hook_secret_reads,
        secret_race,
    })
}

/// A push naming `owner/name`, posted to `uri` and signed with `secret`.
fn push(uri: &str, secret: &[u8], owner: &str, name: &str, delivery: &str) -> Request<Body> {
    let body = serde_json::to_vec(&json!({
        "ref": "refs/heads/main",
        "after": "c0ffee1",
        "repository": { "name": name, "owner": { "username": owner } },
        "sender": { "username": "pusher", "id": 7 }
    }))
    .unwrap();
    let sig = scarab_forge_forgejo::sign_hex(secret, &body);
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-forgejo-event", "push")
        .header("x-forgejo-delivery", delivery)
        .header("x-forgejo-signature", sig)
        .body(Body::from(body))
        .unwrap()
}

fn ignored(body: &str) -> String {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    v["ignored"].as_str().unwrap_or_default().to_string()
}

/// The audit's attack: the admin of one Forgejo host signs a push naming
/// another org's repository. With a secret per connection, a delivery
/// signed for connection A and naming a repository bound through B starts
/// nothing; B's own delivery runs; A's secret does not open B's endpoint;
/// and neither secret appears in any API response.
#[tokio::test]
async fn a_delivery_signed_for_one_connection_does_not_reach_another_connections_repo() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let a = s.create("acme", &base).await;
    let b = s.create("globex", &base).await;
    let bind_a = s.bind(&a, "acme", "app").await;
    let bind_b = s.bind(&b, "globex", "site").await;

    let site = hooks_of(&stub, "globex/site");
    assert_eq!(site.len(), 1, "{site:?}");
    assert_eq!(site[0].url, format!("{PUBLIC_URL}/webhooks/forgejo/{b}"));
    let secret_a = s.stored_secret(&a).await.expect("A has its own secret");
    let secret_b = s.stored_secret(&b).await.expect("B has its own secret");
    assert_ne!(secret_a, secret_b);
    assert_eq!(secret_b.len(), 64, "32 random bytes, hex-encoded");
    assert_eq!(site[0].secret.as_deref(), Some(secret_b.as_str()));
    assert_eq!(
        hooks_of(&stub, "acme/app")[0].secret.as_deref(),
        Some(secret_a.as_str())
    );

    // A's admin signs a push naming B's repository, on A's endpoint.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{a}"),
            secret_a.as_bytes(),
            "globex",
            "site",
            "forged-1",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");
    // ... on B's endpoint, with A's secret.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_a.as_bytes(),
            "globex",
            "site",
            "forged-2",
        ))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{body}");
    // ... on the shared endpoint, with the server-wide secret: B's hook was
    // made on its own endpoint, so the shared one does not take it.
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "globex",
            "site",
            "forged-3",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");
    // An unknown connection is answered as a bad signature.
    let (st, _) = s
        .send(push(
            "/webhooks/forgejo/forgejo-nope",
            secret_a.as_bytes(),
            "globex",
            "site",
            "forged-4",
        ))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(s.runs().await, 0, "no forged delivery started a Run");

    // B's own delivery runs.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_b.as_bytes(),
            "globex",
            "site",
            "real-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);

    // The secrets never leave.
    let (_, list) = s.call("GET", "/v1/connections", None).await;
    let (_, one) = s.call("GET", "/v1/connections?org=globex", None).await;
    for (what, raw) in [
        ("list", &list),
        ("list for globex", &one),
        ("bind a", &bind_a),
        ("bind b", &bind_b),
    ] {
        assert!(!raw.contains(&secret_a), "A's secret in {what}: {raw}");
        assert!(!raw.contains(&secret_b), "B's secret in {what}: {raw}");
    }
    s.tdb.cleanup().await;
}

/// A connection from before (no secret of its own, its repository's hook
/// on the shared endpoint, marked `shared` as migration 0125 marks it): the
/// shared endpoint takes its deliveries until the startup move, which
/// replaces the hook with one on the connection's endpoint and its own
/// secret; afterwards the shared endpoint refuses the repository. A second
/// start changes nothing, and a connection whose Forgejo cannot be reached
/// keeps its hook on the shared endpoint.
#[tokio::test]
async fn the_start_moves_a_shared_hook_and_the_shared_endpoint_then_refuses_it() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    let down = RepoRef {
        owner: "globex".into(),
        name: "site".into(),
    };
    for (id, org, url, repo) in [
        ("forgejo-old", "acme", base.as_str(), &app),
        // Nothing listens on port 9 here.
        ("forgejo-down", "globex", "http://127.0.0.1:9", &down),
    ] {
        s.pg.put_connection(&ForgeConnection {
            id: id.into(),
            kind: ForgeKind::Forgejo,
            base_url: url.into(),
            credential_ref: format!("{id}-credential"),
            org: Some(org.into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        s.secrets
            .put(
                &SecretScope::Org {
                    org: FORGE_CREDENTIALS_ORG.into(),
                },
                Secret {
                    key: format!("{id}-credential"),
                    value: b"tok".to_vec(),
                },
            )
            .await
            .unwrap();
        s.pg.bind_repo(id, repo, org, &repo.name).await.unwrap();
        s.pg.set_repo_hook(id, repo, RepoHook::Shared)
            .await
            .unwrap();
    }
    stub.lock().unwrap().hooks.insert(
        "acme/app".into(),
        vec![StubHook {
            id: 900,
            url: format!("{PUBLIC_URL}/webhooks/forgejo"),
            secret: Some("shared-forgejo-secret".into()),
        }],
    );
    stub.lock().unwrap().next_id = 901;

    // Before the move the shared endpoint takes it.
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "old-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);

    // Enabled by an older server during the rollout: no hook recorded,
    // and the move leaves it alone (its connection is not config-owned).
    let unhooked = RepoRef {
        owner: "acme".into(),
        name: "lib".into(),
    };
    s.pg.bind_repo("forgejo-old", &unhooked, "acme", "lib")
        .await
        .unwrap();

    let report = s.move_hooks_report().await;
    // What the start's warning lists (review RT-L2): only the one it could
    // not move, and the one with no hook (flow audit L22).
    assert_eq!(
        report.not_moved,
        BTreeMap::from([("forgejo-down".to_string(), vec![down.clone()])])
    );
    assert_eq!(
        report.no_hook,
        BTreeMap::from([("forgejo-old".to_string(), vec![unhooked.clone()])])
    );
    // The org's repositories page says where each hook posts, and that the
    // shared endpoint is open (flow audit M1, L22).
    for (org, repo, want) in [
        ("acme", "app", "own"),
        ("acme", "lib", "missing"),
        ("globex", "site", "shared"),
    ] {
        let (st, b) = s.call("GET", &format!("/v1/orgs/{org}/repos"), None).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let page: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(page["shared_webhook_open"], true, "{b}");
        let row = page["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == repo)
            .unwrap_or_else(|| panic!("{b}"))
            .clone();
        assert_eq!(row["webhook"], want, "{row}");
        assert_eq!(row["managed_by_config"], false, "{row}");
    }

    let secret = s
        .stored_secret("forgejo-old")
        .await
        .expect("made at the move");
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(hooks.len(), 1, "the shared hook is gone: {hooks:?}");
    assert_eq!(
        hooks[0].url,
        format!("{PUBLIC_URL}/webhooks/forgejo/forgejo-old")
    );
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    let recorded = s.pg.repo_hooks("forgejo-old").await.unwrap();
    assert_eq!(
        recorded,
        vec![(app.clone(), Some(RepoHook::Own)), (unhooked.clone(), None)]
    );
    // The move records when it moved the hook, which opens the hour its
    // endpoint takes the move's id.
    let moved = s.pg.resolve(&app).await.unwrap().unwrap();
    assert!(
        moved.hook_moved_age_ms.is_some(),
        "the move is timed: {moved:?}"
    );
    // The unreachable one stays where it was, and is tried next start.
    let recorded = s.pg.repo_hooks("forgejo-down").await.unwrap();
    assert_eq!(recorded, vec![(down.clone(), Some(RepoHook::Shared))]);

    // The shared endpoint now refuses the moved repository ...
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "old-2",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");
    assert_eq!(s.runs().await, 1);
    // ... and still takes the one whose hook did not move.
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "globex",
            "site",
            "old-3",
        ))
        .await;
    assert_ne!(ignored(&body), "repository not enabled", "{st} {body}");
    // The connection's endpoint takes the moved one: a later push (the
    // same payload within the hour would be a late copy of `old-1`).
    let (st, body) = s
        .send(forgejo_event(
            "/webhooks/forgejo/forgejo-old",
            secret.as_bytes(),
            "push",
            "new-1",
            &payload(json!({ "ref": "refs/heads/main", "after": "c0ffee2" })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");

    // A second start moves nothing.
    let made = stub.lock().unwrap().next_id;
    s.move_hooks().await;
    assert_eq!(stub.lock().unwrap().next_id, made, "no hook made again");
    s.tdb.cleanup().await;
}

/// A replica that starts while another holds the move's lease waits for
/// it, then runs the pass and reports the hooks left on the shared
/// endpoint, so each start warns (flow audit L23). Before, it returned at
/// once and warned of nothing.
#[tokio::test]
async fn a_replica_that_waits_for_the_lease_still_reports_hooks_left_on_the_shared_endpoint() {
    let Some(s) = stack().await else { return };
    let site = RepoRef {
        owner: "globex".into(),
        name: "site".into(),
    };
    s.pg.put_connection(&ForgeConnection {
        id: "forgejo-down".into(),
        kind: ForgeKind::Forgejo,
        // Nothing listens on port 9 here.
        base_url: "http://127.0.0.1:9".into(),
        credential_ref: "forgejo-down-credential".into(),
        org: Some("globex".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    s.pg.bind_repo("forgejo-down", &site, "globex", "site")
        .await
        .unwrap();
    s.pg.set_repo_hook("forgejo-down", &site, RepoHook::Shared)
        .await
        .unwrap();

    // Another replica is moving the hooks.
    s.pg.lease(HOOK_MOVE_LEASE, "replica-x", 60_000)
        .await
        .unwrap();
    let waiting = spawn_hook_move(HookMove {
        db: s.pg.clone(),
        connections: s.pg.clone(),
        secrets: s.secrets.clone(),
        adapters: s.registry.clone(),
        public_url: PUBLIC_URL.into(),
        owner: "replica-b".into(),
        shared_secret_set: true,
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "it waits for the lease");

    s.pg.release_lease(HOOK_MOVE_LEASE, "replica-x")
        .await
        .unwrap();
    let report = tokio::time::timeout(std::time::Duration::from_secs(30), waiting)
        .await
        .expect("it runs once the lease is free")
        .unwrap();
    assert!(report.led, "{report:?}");
    assert_eq!(
        report.not_moved,
        BTreeMap::from([("forgejo-down".to_string(), vec![site])])
    );
    s.tdb.cleanup().await;
}

/// A mover that loses its lease in the middle of a repository's move, and
/// the replica that takes the lease over and moves the same repository
/// (review A1). Both make a hook on the connection's endpoint before either
/// deletes one, as the stub holds the creates until both arrive. Each
/// repository ends with one hook, on the connection's endpoint, signed with
/// the stored secret, and marked moved; no repository is left without a
/// hook, and the hook that stays is never deleted. The old hook may be
/// deleted by both, and the second delete is answered 404.
/// Kills: a registration that keeps the hook it made and deletes only the
/// ones it listed before making it (two hooks on the connection's endpoint,
/// so every event is delivered twice and, once marked moved, starts two
/// Runs), and one that deletes every other hook at its URL (each racer
/// deletes the other's, leaving none).
#[tokio::test]
async fn a_mover_that_loses_its_lease_mid_move_and_its_successor_leave_one_hook_per_repo() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let id = "forgejo-old";
    s.pg.put_connection(&ForgeConnection {
        id: id.into(),
        kind: ForgeKind::Forgejo,
        base_url: base.clone(),
        credential_ref: format!("{id}-credential"),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: format!("{id}-credential"),
                value: b"tok".to_vec(),
            },
        )
        .await
        .unwrap();
    let repos = ["app", "lib"].map(|name| RepoRef {
        owner: "acme".into(),
        name: name.into(),
    });
    for (i, repo) in repos.iter().enumerate() {
        s.pg.bind_repo(id, repo, "acme", &repo.name).await.unwrap();
        s.pg.set_repo_hook(id, repo, RepoHook::Shared)
            .await
            .unwrap();
        stub.lock().unwrap().hooks.insert(
            format!("acme/{}", repo.name),
            vec![StubHook {
                id: 900 + i as u64,
                url: format!("{PUBLIC_URL}/webhooks/forgejo"),
                secret: Some("shared-forgejo-secret".into()),
            }],
        );
    }
    let arrived = Arc::new(tokio::sync::Notify::new());
    {
        let mut st = stub.lock().unwrap();
        st.next_id = 910;
        st.post_gate = Some(PostGate {
            repo: "acme/app".into(),
            left: 2,
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
            arrived: arrived.clone(),
        });
    }
    let mover = |owner: &str| {
        spawn_hook_move(HookMove {
            db: s.pg.clone(),
            connections: s.pg.clone(),
            secrets: s.secrets.clone(),
            adapters: s.registry.clone(),
            public_url: PUBLIC_URL.into(),
            owner: owner.into(),
            shared_secret_set: true,
        })
    };

    // A lists `acme/app`'s hooks and is held making its own; its lease
    // lapses there, and B takes it over and moves the same repositories.
    let a = mover("replica-a");
    tokio::time::timeout(std::time::Duration::from_secs(10), arrived.notified())
        .await
        .expect("A reaches the create");
    s.pg.release_lease(HOOK_MOVE_LEASE, "replica-a")
        .await
        .unwrap();
    let b = mover("replica-b");
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        (a.await.unwrap(), b.await.unwrap())
    })
    .await
    .expect("both movers end");
    assert!(a.led && b.led, "{a:?} {b:?}");

    let log = stub.lock().unwrap().log.clone();
    let app_log: Vec<&String> = log.iter().filter(|l| l.contains("acme/app")).collect();
    let posts: Vec<usize> = (0..app_log.len())
        .filter(|&i| app_log[i].starts_with("POST"))
        .collect();
    let first_delete = app_log.iter().position(|l| l.starts_with("DELETE"));
    assert!(
        posts.len() == 2 && first_delete.is_some_and(|d| posts[1] < d),
        "both made a hook before either deleted one: {log:?}"
    );

    let secret = s.stored_secret(id).await.unwrap();
    for repo in &repos {
        let name = format!("acme/{}", repo.name);
        let hooks = hooks_of(&stub, &name);
        assert_eq!(hooks.len(), 1, "{name}: {hooks:?}; {log:?}");
        assert_eq!(hooks[0].url, format!("{PUBLIC_URL}/webhooks/forgejo/{id}"));
        assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
        let kept = format!("DELETE {name} {} ", hooks[0].id);
        assert!(
            !log.iter().any(|l| l.starts_with(&kept)),
            "{name}: the hook that stays was never deleted: {log:?}"
        );
    }
    let recorded = s.pg.repo_hooks(id).await.unwrap();
    assert_eq!(
        recorded,
        repos
            .iter()
            .map(|r| (r.clone(), Some(RepoHook::Own)))
            .collect::<Vec<_>>()
    );
    s.tdb.cleanup().await;
}

/// Register webhook (`POST …/repos/{owner}/{name}/webhook`) makes the hook
/// again with the connection's current secret, and a re-sync of the
/// connection moves a hook still on the shared endpoint.
#[tokio::test]
async fn registering_again_and_a_resync_put_the_hook_on_the_connections_endpoint() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[("acme", "app"), ("acme", "lib")]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let first = hooks_of(&stub, "acme/app");
    assert_eq!(first.len(), 1);

    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(!b.contains(&secret), "{b}");
    let again = hooks_of(&stub, "acme/app");
    assert_eq!(again.len(), 1, "{again:?}");
    assert_ne!(again[0].id, first[0].id, "made again");
    assert_eq!(again[0].secret.as_deref(), Some(secret.as_str()));

    // `acme/lib` was enabled by an older server: hook on the shared
    // endpoint, marked so.
    let lib = RepoRef {
        owner: "acme".into(),
        name: "lib".into(),
    };
    s.pg.bind_repo(&id, &lib, "acme", "lib").await.unwrap();
    s.pg.set_repo_hook(&id, &lib, RepoHook::Shared)
        .await
        .unwrap();
    {
        let mut st = stub.lock().unwrap();
        st.hooks.insert(
            "acme/lib".into(),
            vec![StubHook {
                id: 500,
                url: format!("{PUBLIC_URL}/webhooks/forgejo"),
                secret: Some("shared-forgejo-secret".into()),
            }],
        );
    }
    let (st, b) = s
        .call("POST", &format!("/v1/connections/{id}/resync"), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let hooks = hooks_of(&stub, "acme/lib");
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0].url, format!("{PUBLIC_URL}/webhooks/forgejo/{id}"));
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    let recorded = s.pg.repo_hooks(&id).await.unwrap();
    assert!(
        recorded.iter().all(|(_, h)| *h == Some(RepoHook::Own)),
        "{recorded:?}"
    );
    s.tdb.cleanup().await;
}

/// A Project is one repository whatever the case of its name (flow audit
/// B16), so a bind of a second spelling of a bound repository is a 409
/// naming the bound one (review RT-L5). It made a second Project that shared
/// the first one's overlays and Policies. The same spelling again is a
/// re-bind and still answers 200.
#[tokio::test]
async fn binding_a_second_spelling_of_a_bound_repository_is_a_409() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "Web-API").await;

    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos"),
            Some(json!({ "owner": "acme", "name": "web-api" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.contains("Web-API"), "{b}");
    let bound = s.pg.repos_of(&id).await.unwrap();
    assert_eq!(bound.len(), 1, "{bound:?}");
    assert_eq!(bound[0].name, "Web-API");

    s.bind(&id, "acme", "Web-API").await;

    // The store refuses it too, so the paths that skip the handler's check
    // (configuration at boot, a re-sync) cannot bind it (flow audit L29).
    let err =
        s.pg.bind_repo(
            &id,
            &RepoRef {
                owner: "acme".into(),
                name: "WEB-api".into(),
            },
            "acme",
            "WEB-api",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, scarab_forge::RegistryError::SpelledOtherwise { .. }),
        "{err}"
    );
    assert_eq!(s.pg.repos_of(&id).await.unwrap().len(), 1);
    s.tdb.cleanup().await;
}

/// The `connections:` block of a config-declared Forgejo connection
/// `forgejo-cfg` serving `acme` on `base`, declaring `repos`.
fn config_specs(base: &str, repos: &[&str]) -> Vec<scarab_server::config::ConnectionSpec> {
    let list: String = repos.iter().map(|r| format!("\n      - {r}")).collect();
    let block = format!(
        "connections:\n  - id: forgejo-cfg\n    kind: forgejo\n    org: acme\n    base_url: {base}\n    credential:\n      env: CFG_TOKEN\n    repos:{list}\n"
    );
    scarab_server::config::connections_from_env(&move |k: &str| match k {
        "SCARAB_CONNECTIONS" => Some(block.clone()),
        "CFG_TOKEN" => Some("tok".to_string()),
        _ => None,
    })
    .expect("the block is valid")
}

/// Two spellings of one repository bound before 0.14.0 refused a second
/// one (a repository renamed `web` -> `Web` on the forge and in the config,
/// which never unbinds) stopped 0.14.0 from starting: provisioning binds
/// every declared repository at each start, and the store refused even the
/// row that already existed (pre-release review 0.14.0 C-2). Now a binding
/// that exists is bound again whatever other spelling there is, the start
/// names both rows, and a new second spelling in the config is left
/// unbound and named instead of stopping the start.
#[tokio::test]
async fn two_spellings_bound_before_the_upgrade_do_not_stop_the_start() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    scarab_server::connections_config::provision(
        s.pg.as_ref(),
        s.secrets.as_ref(),
        &config_specs(&base, &["acme/web"]),
    )
    .await
    .unwrap();
    // What a 0.13 server left: the second spelling beside the first.
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('forgejo-cfg', 'acme', 'Web', 'acme', 'Web')",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();

    for declared in [&["acme/Web"][..], &["acme/web", "acme/Web"][..]] {
        let done = scarab_server::connections_config::provision(
            s.pg.as_ref(),
            s.secrets.as_ref(),
            &config_specs(&base, declared),
        )
        .await
        .unwrap_or_else(|e| panic!("{declared:?}: {e}"));
        assert!(done.refused_spellings.is_empty(), "{done:?}");
        assert!(
            done.twice_bound
                .contains(&("acme/Web".to_string(), "acme/web".to_string())),
            "{done:?}"
        );
    }

    // A third spelling the config adds is a new second spelling: left
    // unbound, and named.
    let done = scarab_server::connections_config::provision(
        s.pg.as_ref(),
        s.secrets.as_ref(),
        &config_specs(&base, &["acme/WEB"]),
    )
    .await
    .unwrap();
    assert_eq!(done.refused_spellings.len(), 1, "{done:?}");
    assert_eq!(done.refused_spellings[0].0, "acme/WEB");
    let mut bound: Vec<String> =
        s.pg.repos_of("forgejo-cfg")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
    bound.sort();
    assert_eq!(bound, vec!["Web".to_string(), "web".to_string()]);
    s.tdb.cleanup().await;
}

/// Orgs are named exactly (`Acme` is another Org than `acme`), so a
/// repository of one is not a second spelling of the other's
/// (pre-release review 0.14.0 C-3). The check read every Org's bindings: it
/// refused `Acme/web` because `acme/web` was enabled, naming the other
/// tenant's repository in the refusal, and two binds into the two Orgs took
/// different locks.
#[tokio::test]
async fn a_repository_of_another_org_is_not_a_second_spelling() {
    let Some(s) = stack().await else { return };
    for (id, org) in [("fj-lower", "acme"), ("fj-upper", "Acme")] {
        s.pg.put_connection(&ForgeConnection {
            id: id.into(),
            kind: ForgeKind::Forgejo,
            base_url: format!("https://{id}.test"),
            credential_ref: format!("{id}-credential"),
            org: Some(org.into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        let repo = RepoRef {
            owner: org.into(),
            name: "web".into(),
        };
        s.pg.bind_repo(id, &repo, org, "web")
            .await
            .unwrap_or_else(|e| panic!("{org}/web: {e}"));
    }
    assert_eq!(s.pg.repos_of("fj-upper").await.unwrap().len(), 1);
    s.tdb.cleanup().await;
}

/// The move makes the new hook before it deletes the old one, so a push in
/// between is sent to both, with two delivery ids (review A1). While the
/// repository is still marked `shared`, the second copy is answered as a
/// duplicate and starts no Run. A copy the connection's endpoint takes only
/// after the repository is marked moved is a duplicate too, for an hour
/// after the first copy arrived; after that a push with the same payload
/// is a push of its own and runs.
/// Kills: using the delivery id once the repository is marked moved (the
/// late copy starts a second Run), and a match with no bound (the later
/// push is swallowed).
#[tokio::test]
async fn a_push_sent_to_both_hooks_during_the_move_starts_one_run() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    // Mid-move: the hook on the connection's endpoint is made, the old one
    // is not deleted yet, and the repository is still marked shared.
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let own = format!("/webhooks/forgejo/{id}");

    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "old-hook-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let (st, body) = s
        .send(push(&own, secret.as_bytes(), "acme", "app", "new-hook-1"))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "duplicate delivery", "{body}");
    assert_eq!(s.runs().await, 1);

    // The move finishes; the connection's endpoint takes a copy of the
    // push only now.
    s.pg.set_repo_hook(&id, &app, RepoHook::Own).await.unwrap();
    let (st, body) = s
        .send(push(
            &own,
            secret.as_bytes(),
            "acme",
            "app",
            "new-hook-late",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "duplicate delivery", "{body}");
    assert_eq!(s.runs().await, 1);

    // Two hours on, the same payload is another push.
    sqlx::query(
        "UPDATE webhook_deliveries SET at = at - 2 * 60 * 60 * 1000
         WHERE starts_with(id, 'hook-move:')",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, body) = s
        .send(push(&own, secret.as_bytes(), "acme", "app", "new-hook-2"))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 2);
    s.tdb.cleanup().await;
}

/// A delivery of Forgejo event `event` with `body`, posted to `uri` and
/// signed with `secret`.
fn forgejo_event(
    uri: &str,
    secret: &[u8],
    event: &str,
    delivery: &str,
    body: &Value,
) -> Request<Body> {
    let body = serde_json::to_vec(body).unwrap();
    let sig = scarab_forge_forgejo::sign_hex(secret, &body);
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("x-forgejo-event", event)
        .header("x-forgejo-delivery", delivery)
        .header("x-forgejo-signature", sig)
        .body(Body::from(body))
        .unwrap()
}

/// `acme/app` as a Forgejo payload names it, and who sent the event.
fn payload(fields: Value) -> Value {
    let mut body = json!({
        "repository": { "name": "app", "owner": { "username": "acme" }, "full_name": "acme/app" },
        "sender": { "username": "pusher", "id": 7 }
    });
    for (k, v) in fields.as_object().unwrap() {
        body[k] = v.clone();
    }
    body
}

/// Pull request #7 of `acme/app`, `action` at `head`, as Forgejo sends it.
fn pull_request(action: &str, head: &str, updated_at: &str) -> Value {
    payload(json!({
        "action": action,
        "number": 7,
        "pull_request": {
            "number": 7,
            "title": "feat: the widget",
            "updated_at": updated_at,
            "base": { "ref": "main" },
            "head": { "sha": head, "ref": "widget", "repo": { "full_name": "acme/app" } }
        }
    }))
}

/// A push of tag `v1` at `after`.
fn tag(after: &str) -> Value {
    payload(json!({
        "ref": "refs/tags/v1",
        "before": "0000000000000000000000000000000000000000",
        "after": after
    }))
}

/// Release `id` of tag `v1`, published.
fn release(id: u64) -> Value {
    payload(json!({ "action": "published", "release": { "id": id, "tag_name": "v1" } }))
}

/// Comment `id` on issue #3, reading `/retest`.
fn comment(id: u64) -> Value {
    payload(json!({
        "action": "created",
        "is_pull": false,
        "issue": { "number": 3 },
        "comment": { "id": id, "body": "/retest" }
    }))
}

/// Every event kind a Forgejo delivery can start a Run from, sent to both
/// hooks during the move (review A1): each pair of copies starts one Run,
/// and a second event of the same kind that differs in what identifies it
/// (the pull request at a new head, the tag at a new commit, another
/// release, another comment with the same text) starts its own.
/// Kills: a key per kind that leaves a kind out (its copy starts a second
/// Run), and a key built from the normalized event (a tag carries no
/// commit and a comment no id there, so the second event is taken for a
/// copy).
#[tokio::test]
async fn every_event_sent_to_both_hooks_during_the_move_starts_one_run() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let own = format!("/webhooks/forgejo/{id}");

    let events = [
        (
            "pull_request",
            pull_request("opened", "aaaa001", "2026-12-06T10:00:00Z"),
            pull_request("synchronized", "aaaa002", "2026-12-06T10:05:00Z"),
        ),
        ("push", tag("bbbb001"), tag("bbbb002")),
        ("release", release(41), release(42)),
        ("issue_comment", comment(51), comment(52)),
    ];
    let mut runs = 0;
    for (i, (event, first, second)) in events.iter().enumerate() {
        let (st, body) = s
            .send(forgejo_event(
                "/webhooks/forgejo",
                SHARED_SECRET,
                event,
                &format!("old-hook-{i}"),
                first,
            ))
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{event}: {body}");
        runs += 1;
        let (st, body) = s
            .send(forgejo_event(
                &own,
                secret.as_bytes(),
                event,
                &format!("new-hook-{i}"),
                first,
            ))
            .await;
        assert_eq!(st, StatusCode::OK, "{event}: {body}");
        assert_eq!(ignored(&body), "duplicate delivery", "{event}: {body}");
        assert_eq!(s.runs().await, runs, "{event}: one Run for both copies");

        let (st, body) = s
            .send(forgejo_event(
                &own,
                secret.as_bytes(),
                event,
                &format!("new-hook-{i}-next"),
                second,
            ))
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{event}: {body}");
        runs += 1;
        assert_eq!(s.runs().await, runs, "{event}: the next event runs");
    }
    s.tdb.cleanup().await;
}

/// A post to a connection's endpoint is unauthenticated until its signature
/// is checked, so it must cost little before that (review RT-L4). A post
/// with no signature, or one that is not 64 hex digits, reads no secret;
/// a burst of well-formed wrong signatures reads the connection's secret
/// once and then uses the copy the server keeps for a minute. A signed
/// delivery still runs.
#[tokio::test]
async fn unsigned_and_repeated_bad_posts_do_not_read_the_secret_each_time() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    s.hook_secret_reads.store(0, Ordering::SeqCst);

    let mut unsigned = push(&own, b"x", "acme", "app", "u-1");
    unsigned.headers_mut().remove("x-forgejo-signature");
    let (st, _) = s.send(unsigned).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let mut short = push(&own, b"x", "acme", "app", "u-2");
    short
        .headers_mut()
        .insert("x-forgejo-signature", "abc".parse().unwrap());
    let (st, _) = s.send(short).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(s.hook_secret_reads.load(Ordering::SeqCst), 0);

    for i in 0..20 {
        let (st, _) = s
            .send(push(&own, b"wrong", "acme", "app", &format!("bad-{i}")))
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(s.hook_secret_reads.load(Ordering::SeqCst), 1);

    let (st, body) = s
        .send(push(&own, secret.as_bytes(), "acme", "app", "real-1"))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    s.tdb.cleanup().await;
}

/// The shared endpoint closes seven days after migration 0125 ran (flow
/// audit M1, owner decision). Before, it takes a signed delivery for a
/// repository whose hook has not moved; after, the same delivery is
/// answered 410 naming the date, is recorded as finished, and starts no
/// Run, and the org page says the endpoint is closed. The connection's own
/// endpoint is not affected.
#[tokio::test]
async fn the_shared_endpoint_closes_seven_days_after_the_upgrade() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();

    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "early-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);
    let (_, b) = s.call("GET", "/v1/orgs/acme/repos", None).await;
    let page: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(page["shared_webhook_open"], true, "{b}");
    let closes_at = page["shared_webhook_closes_at"].as_i64().expect("known");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let week = 7 * 24 * 60 * 60 * 1000;
    assert!(
        (closes_at - (now_ms + week)).abs() < 10 * 60 * 1000,
        "a week from the migration: {closes_at} vs {now_ms}"
    );

    // Eight days later.
    sqlx::query(
        "UPDATE _sqlx_migrations SET installed_on = installed_on - interval '8 days'
         WHERE version = 125",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "late-1",
        ))
        .await;
    assert_eq!(st, StatusCode::GONE, "{body}");
    assert!(body.contains("/webhooks/forgejo closed on "), "{body}");
    assert!(body.contains("UTC"), "{body}");
    assert_eq!(s.runs().await, 1, "no Run after the cutoff");
    let recorded =
        s.pg.delivery_record(ForgeKind::Forgejo, "late-1")
            .await
            .unwrap()
            .expect("the refused delivery is recorded");
    assert!(recorded.finished, "{recorded:?}");
    // A wrong signature is still 401, and records nothing.
    let (st, _) = s
        .send(push("/webhooks/forgejo", b"wrong", "acme", "app", "late-2"))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(s
        .pg
        .delivery_record(ForgeKind::Forgejo, "late-2")
        .await
        .unwrap()
        .is_none());
    let (_, b) = s.call("GET", "/v1/orgs/acme/repos", None).await;
    let page: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(page["shared_webhook_open"], false, "{b}");

    // The connection's endpoint still takes the repository's deliveries
    // once its hook has moved.
    s.pg.set_repo_hook(&id, &app, RepoHook::Own).await.unwrap();
    let (st, body) = s
        .send(forgejo_event(
            &format!("/webhooks/forgejo/{id}"),
            secret.as_bytes(),
            "push",
            "own-1",
            &payload(json!({ "ref": "refs/heads/main", "after": "c0ffee9" })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    s.tdb.cleanup().await;
}

/// The forge requests the UI sends, from the fixture its suite checks the
/// client against (`ui/scarab-web-ui/src/fixtures/forge-requests.json`,
/// flow audit L31): each is sent in order, with the content type it names,
/// and answers the status it names. A case this test does not know fails it.
#[tokio::test]
async fn forge_requests_contract() {
    const CONTRACT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ui/scarab-web-ui/src/fixtures/forge-requests.json"
    ));
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[("acme", "app")]).await;
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let mut connection = String::new();
    for case in contract["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let fill = |v: &str| {
            v.replace("{connection}", &connection)
                .replace("{forgejo}", &base)
        };
        let path = fill(case["path"].as_str().unwrap());
        let mut req = Request::builder()
            .method(case["method"].as_str().unwrap())
            .uri(&path);
        if let Some(t) = case["content_type"].as_str() {
            req = req.header("content-type", t);
        }
        let req = match &case["body"] {
            Value::Null => req.body(Body::empty()).unwrap(),
            body => req.body(Body::from(fill(&body.to_string()))).unwrap(),
        };
        let (st, body) = s.send(req).await;
        assert_eq!(
            st.as_u16() as u64,
            case["status"].as_u64().unwrap(),
            "{name}: {path}: {body}"
        );
        match name {
            "create connection" => {
                let v: Value = serde_json::from_str(&body).unwrap();
                connection = v["id"].as_str().unwrap().to_string();
            }
            "list connections" | "list repositories" | "disable" | "remove connection" => {}
            "enable" | "register webhook" => {
                let v: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["webhook_registered"], true, "{name}: {body}");
            }
            other => panic!("no expectation for the fixture's case `{other}`"),
        }
    }
    s.tdb.cleanup().await;
}

/// A delivery on a connection's endpoint is recorded under an id scoped to
/// that connection (flow audit L28): a sender holding connection A's secret
/// who records, ahead of it, the id of a delivery B's Forgejo will send does
/// not have B's delivery answered as a duplicate.
#[tokio::test]
async fn a_delivery_id_recorded_on_one_connection_does_not_stop_anothers() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let a = s.create("acme", &base).await;
    let b = s.create("globex", &base).await;
    s.bind(&a, "acme", "app").await;
    s.bind(&b, "globex", "site").await;
    let secret_a = s.stored_secret(&a).await.unwrap();
    let secret_b = s.stored_secret(&b).await.unwrap();

    // A's secret, B's repository, the id B's next delivery will carry.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{a}"),
            secret_a.as_bytes(),
            "globex",
            "site",
            "next-uuid",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");

    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_b.as_bytes(),
            "globex",
            "site",
            "next-uuid",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);
    // A redelivery on B's endpoint is still a duplicate.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_b.as_bytes(),
            "globex",
            "site",
            "next-uuid",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "duplicate delivery", "{body}");
    s.tdb.cleanup().await;
}

/// Both Forgejo endpoints answer a delivery with no delivery id 400, and
/// one with no signature 401, before the signature is checked (flow audit
/// L24): the shared endpoint verified first and answered 401.
#[tokio::test]
async fn both_forgejo_endpoints_refuse_a_delivery_with_no_id_before_its_signature() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    let own = format!("/webhooks/forgejo/{id}");
    for uri in [own.as_str(), "/webhooks/forgejo"] {
        let mut no_id = push(uri, b"wrong", "acme", "app", "unused");
        no_id.headers_mut().remove("x-forgejo-delivery");
        let (st, body) = s.send(no_id).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {body}");
        let mut unsigned = push(uri, SHARED_SECRET, "acme", "app", "u-1");
        unsigned.headers_mut().remove("x-forgejo-signature");
        let (st, body) = s.send(unsigned).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{uri}: {body}");
    }
    s.tdb.cleanup().await;
}

/// The id a delivery is recorded under during a hook move is made by the
/// server, so a delivery id a sender chose may not take its form (review
/// A1): the signature covers only the body, and anyone holding any
/// connection's secret could send a signed no-op under another
/// connection's move id and mark it finished, so the real copies of that
/// event would be answered as duplicates. Such a delivery is refused 400
/// on both endpoints and under both headers, before it is recorded, and
/// the event it names still runs.
/// Kills: recording a header id in the move ids' namespace.
#[tokio::test]
async fn a_delivery_id_in_the_form_of_a_move_id_is_refused() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    let forged = format!("hook-move:{id}:{}", "0".repeat(64));

    let body = tag("cccc001");
    for (uri, key) in [
        (own.as_str(), secret.as_bytes()),
        ("/webhooks/forgejo", SHARED_SECRET),
    ] {
        let (st, answer) = s
            .send(forgejo_event(uri, key, "push", &forged, &body))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {answer}");
        let mut gitea = forgejo_event(uri, key, "push", "unused", &body);
        gitea.headers_mut().remove("x-forgejo-delivery");
        gitea
            .headers_mut()
            .insert("x-gitea-delivery", forged.parse().unwrap());
        let (st, answer) = s.send(gitea).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri} (gitea): {answer}");
    }
    let (st, answer) = s
        .send(forgejo_event(
            &own,
            secret.as_bytes(),
            "push",
            "real-1",
            &body,
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    s.tdb.cleanup().await;
}

/// A connection's endpoint records a delivery as `{connection}:{id}`, so a
/// sender holding the shared secret could record, ahead of it, the id a
/// connection's delivery will be recorded under, by sending that text as
/// its own delivery id (pre-release review 0.14.0 C-12). A delivery id with
/// a `:` is refused 400 on every endpoint before it is recorded, and the
/// connection's own delivery under the same UUID then runs.
#[tokio::test]
async fn a_delivery_id_with_a_colon_is_refused() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    let uuid = "6d1c2a3e-0000-4000-8000-000000000001";
    let aliased = format!("{id}:{uuid}");
    let body = tag("dddd001");
    for (uri, key) in [
        ("/webhooks/forgejo", SHARED_SECRET),
        (own.as_str(), secret.as_bytes()),
    ] {
        let (st, answer) = s
            .send(forgejo_event(uri, key, "push", &aliased, &body))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {answer}");
    }
    let (st, answer) = s
        .send(forgejo_event(&own, secret.as_bytes(), "push", uuid, &body))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 1);
    s.tdb.cleanup().await;
}

/// Enabling a repository that moves off another Forgejo connection (a
/// legacy unassigned one) replaces that connection's hook, as a re-sync's
/// move does (pre-release review 0.14.0 C-7). The bind registered the new
/// hook with nothing to replace, so the repository kept a hook posting to
/// the old connection's endpoint, answered "repository not enabled" with a
/// warning for every event.
#[tokio::test]
async fn enabling_a_repository_moved_off_another_connection_replaces_its_hook() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[("acme", "app")]).await;
    s.pg.put_connection(&ForgeConnection {
        id: "forgejo-old".into(),
        kind: ForgeKind::Forgejo,
        base_url: base.clone(),
        credential_ref: "forgejo-old-credential".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.bind_repo("forgejo-old", &app, "acme", "app")
        .await
        .unwrap();
    s.pg.set_repo_hook("forgejo-old", &app, RepoHook::Own)
        .await
        .unwrap();
    stub.lock().unwrap().hooks.insert(
        "acme/app".into(),
        vec![StubHook {
            id: 700,
            url: format!("{PUBLIC_URL}/webhooks/forgejo/forgejo-old"),
            secret: Some("old-connections-secret".into()),
        }],
    );

    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let urls: Vec<String> = hooks_of(&stub, "acme/app")
        .into_iter()
        .map(|h| h.url)
        .collect();
    assert_eq!(urls, vec![format!("{PUBLIC_URL}/webhooks/forgejo/{id}")]);
    s.tdb.cleanup().await;
}

/// While a repository stays marked `shared` (a move that keeps failing),
/// a payload is matched to the first copy only for an hour after that copy
/// arrived, as on the connection's endpoint after the move: past it, a
/// push with the same payload (a replay from Forgejo, a tag pushed again at
/// the same commit) runs.
/// Kills: a move id with no bound on the shared side (the later push is
/// answered as a duplicate for as long as deliveries are kept).
#[tokio::test]
async fn a_move_id_is_matched_for_an_hour_while_the_repo_stays_shared() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let body = tag("dddd001");
    let (st, answer) = s
        .send(forgejo_event(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "push",
            "old-1",
            &body,
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    let (st, answer) = s
        .send(forgejo_event(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "push",
            "old-2",
            &body,
        ))
        .await;
    assert_eq!(ignored(&answer), "duplicate delivery", "{st} {answer}");
    assert_eq!(s.runs().await, 1);

    sqlx::query(
        "UPDATE webhook_deliveries SET at = at - 2 * 60 * 60 * 1000
         WHERE starts_with(id, 'hook-move:')",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, answer) = s
        .send(forgejo_event(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "push",
            "old-3",
            &body,
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 2);
    s.tdb.cleanup().await;
}

/// A Forgejo connection `forgejo-old` of `acme` on `base`, made as a server
/// before connections had their own webhook secrets made it (with none),
/// and `acme/app` bound through it; the connection's id.
async fn connection_from_before(s: &Stack, base: &str) -> &'static str {
    let id = "forgejo-old";
    s.pg.put_connection(&ForgeConnection {
        id: id.into(),
        kind: ForgeKind::Forgejo,
        base_url: base.into(),
        credential_ref: format!("{id}-credential"),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: format!("{id}-credential"),
                value: b"tok".to_vec(),
            },
        )
        .await
        .unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.bind_repo(id, &app, "acme", "app").await.unwrap();
    id
}

/// Two registrations of a repository whose connection has no webhook secret
/// yet (one from before), at once: both read it as absent and each makes
/// one. The first value stored is the one both sign their hook with, so the
/// hook that stays carries the stored secret, whichever registration made
/// it.
/// Kills: a write that replaces a value another registration stored and
/// signed a hook with (that hook, if it is the one kept, fails every
/// delivery with 401 while the repository is marked moved).
#[tokio::test]
async fn two_first_registrations_sign_their_hooks_with_the_secret_that_is_stored() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let id = connection_from_before(&s, &base).await;
    assert!(s.stored_secret(id).await.is_none());
    s.secret_race.armed.store(true, Ordering::SeqCst);

    let uri = format!("/v1/connections/{id}/repos/acme/app/webhook");
    let ((st_a, a), (st_b, b)) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(s.call("POST", &uri, None), s.call("POST", &uri, None))
    })
    .await
    .expect("both registrations end");
    assert_eq!((st_a, st_b), (StatusCode::OK, StatusCode::OK), "{a} {b}");

    let secret = s.stored_secret(id).await.unwrap();
    let made = stub.lock().unwrap().made.clone();
    assert_eq!(made.len(), 2, "{made:?}");
    for hook in &made {
        assert_eq!(hook.secret.as_deref(), Some(secret.as_str()), "{made:?}");
    }
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    s.tdb.cleanup().await;
}

/// A connection whose stored webhook secret is empty has none (a
/// zero-length HMAC key is no secret), so registering a hook stores a new
/// one in its place and signs the hook with it.
/// Kills: a first write that does nothing over the empty value
/// (registration then reads back no secret and fails, and no hook is
/// made).
#[tokio::test]
async fn registering_a_hook_replaces_an_empty_stored_webhook_secret() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let id = connection_from_before(&s, &base).await;
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: format!("{id}-webhook-secret"),
                value: Vec::new(),
            },
        )
        .await
        .unwrap();

    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");

    let secret = s.stored_secret(id).await.unwrap();
    assert!(!secret.is_empty());
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    s.tdb.cleanup().await;
}

/// For an hour after a repository is marked moved, a delivery on its
/// connection's endpoint takes the move's id even when none is recorded
/// under it yet, so a copy that reached the endpoint after the mark and one
/// that read the repository as not moved before it meet on one id. Past
/// the hour, a delivery with no copy recorded takes its own id.
/// Kills: a store that does not record when the hook moved, or does not
/// read it back (the second copy here starts a second Run); a window that
/// never closes (the later pair is taken for one event).
#[tokio::test]
async fn a_repo_marked_moved_within_the_hour_takes_the_moves_id_on_its_endpoint() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    s.pg.set_repo_hook(&id, &app, RepoHook::Own).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    let send = |delivery: &'static str, body: Value| {
        let (s, own, secret) = (&s, &own, &secret);
        async move {
            s.send(forgejo_event(
                own,
                secret.as_bytes(),
                "push",
                delivery,
                &body,
            ))
            .await
        }
    };

    let (st, answer) = send("new-1", tag("eeee001")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    let (st, answer) = send("new-2", tag("eeee001")).await;
    assert_eq!(ignored(&answer), "duplicate delivery", "{st} {answer}");
    assert_eq!(s.runs().await, 1);

    sqlx::query(
        "UPDATE forge_repos SET hook_moved_at = hook_moved_at - 2 * 60 * 60 * 1000
         WHERE connection_id = $1",
    )
    .bind(&id)
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, answer) = send("new-3", tag("eeee002")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    let (st, answer) = send("new-4", tag("eeee002")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 3);
    s.tdb.cleanup().await;
}

/// Creates of one Forgejo for one Org that run at once leave one
/// connection: the checks made before the write read no lock, so each
/// create is assigned to the Org under its lock and the others are refused
/// with what they wrote removed (flow audit 0.14.0 L32). Before the fix
/// several answered 201 and the Org had a connection for each.
#[tokio::test]
async fn creates_of_one_forgejo_at_once_leave_one_connection() {
    let Some(s) = stack().await else { return };
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    let before = s.secrets.list_scoped(&scope).await.unwrap();
    let create = || {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/connections")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "kind": "forgejo",
                    "org": "acme",
                    "base_url": "https://git.race.test",
                    "credential": "tok",
                })
                .to_string(),
            ))
            .unwrap();
        let app = s.app.clone();
        tokio::spawn(async move { app.oneshot(req).await.unwrap().status() })
    };
    let tries: Vec<_> = (0..8).map(|_| create()).collect();
    let mut statuses = Vec::new();
    for t in tries {
        statuses.push(t.await.unwrap());
    }
    let created = statuses
        .iter()
        .filter(|s| **s == StatusCode::CREATED)
        .count();
    assert_eq!(created, 1, "{statuses:?}");
    assert!(
        statuses
            .iter()
            .all(|s| *s == StatusCode::CREATED || *s == StatusCode::CONFLICT),
        "{statuses:?}"
    );
    let left: Vec<_> =
        s.pg.list_connections()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.base_url == "https://git.race.test")
            .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].org.as_deref(), Some("acme"));
    let mut added: Vec<_> = s
        .secrets
        .list_scoped(&scope)
        .await
        .unwrap()
        .into_iter()
        .filter(|k| !before.contains(k))
        .collect();
    added.sort();
    let id = &left[0].id;
    assert_eq!(
        added,
        vec![format!("{id}-credential"), format!("{id}-webhook-secret")]
    );
}
