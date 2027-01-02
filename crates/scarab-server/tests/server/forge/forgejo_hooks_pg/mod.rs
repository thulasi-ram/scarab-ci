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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgeKind, ForgePort, RepoHook, RepoRef,
};
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_server::forge::router::RegistryForge;
use scarab_server::forgejo_hook_move::{
    spawn_hook_move, HookMove, HookMoveReport, HOOK_MOVE_LEASE,
};
use scarab_server::{router, AppState, LogService, FORGE_CREDENTIALS_ORG};
use scarab_testkit::{FakeClock, FakeForge, InMemoryObjectStore};

mod bulk_moves;
mod connection_moves;
mod endpoints;
mod identity;
mod moves;
mod registration;
mod repairs;

const PUBLIC_URL: &str = "https://scarab.test";

/// The forge account id that owns every repository the stub serves.
const OWNER_ID: u64 = 7;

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
    /// `owner/name` → the id `GET /repos/{owner}/{name}` answers; a
    /// repository with none is 404.
    repo_ids: BTreeMap<String, u64>,
    /// The id `GET /orgs/{org}` answers for every org; 404 when `None`.
    org_id: Option<u64>,
    /// `owner/name` → the owner id its answer names, when not [`OWNER_ID`].
    owner_ids: BTreeMap<String, u64>,
    /// Every hook create is answered 500.
    refuse_hooks: bool,
    /// `owner/name` whose `GET /repos/{owner}/{name}` is answered 429.
    limited: BTreeSet<String>,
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
                // `retry-after: 0`: the adapter's retries do not sleep.
                (Method::GET, ["repos", o, n]) if st.limited.contains(&format!("{o}/{n}")) => {
                    (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")]).into_response()
                }
                (Method::GET, ["repos", o, n]) => match st.repo_ids.get(&format!("{o}/{n}")) {
                    Some(id) => axum::Json(json!({
                        "id": id,
                        "full_name": format!("{o}/{n}"),
                        "owner": {
                            "id": st.owner_ids.get(&format!("{o}/{n}")).copied().unwrap_or(OWNER_ID),
                            "login": o
                        },
                        "created_at": "2026-12-07T08:30:00Z"
                    }))
                    .into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                },
                (Method::GET, ["orgs", o]) => match st.org_id {
                    Some(id) => axum::Json(json!({ "id": id, "username": o })).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                },
                // The repository with an id, whatever its name is now.
                (Method::GET, ["repositories", id]) => {
                    let id: u64 = id.parse().unwrap_or_default();
                    match st.repo_ids.iter().find(|(_, v)| **v == id) {
                        Some((full, _)) => {
                            let (o, n) = full.split_once('/').unwrap();
                            axum::Json(json!({
                                "id": id,
                                "name": n,
                                "full_name": full,
                                "owner": { "id": OWNER_ID, "login": o }
                            }))
                            .into_response()
                        }
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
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
                (Method::POST, ["repos", _, _, "hooks"]) if st.refuse_hooks => {
                    StatusCode::INTERNAL_SERVER_ERROR.into_response()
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
    /// The state `app` serves.
    state: AppState,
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
    gate: Option<Arc<ReadGate>>,
}

/// Holds one read of a webhook secret, the `at`th from 1, before it happens.
struct ReadGate {
    at: usize,
    reached: tokio::sync::Notify,
    go: tokio::sync::Notify,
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
            let read = self.hook_secret_reads.fetch_add(1, Ordering::SeqCst) + 1;
            if let Some(gate) = self.gate.as_ref().filter(|g| g.at == read) {
                gate.reached.notify_one();
                gate.go.notified().await;
            }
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
    /// The server over the stack's stores with `diagnoses` as its Diagnosis
    /// store.
    fn app_with(&self, diagnoses: Arc<dyn scarab_project::repair::DiagnosisStore>) -> axum::Router {
        router(state(&self.pg, self.secrets.clone(), &self.registry).with_diagnoses(diagnoses))
    }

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
        self.move_hooks_with(self.secrets.clone()).await
    }

    async fn move_hooks_with(&self, secrets: Arc<dyn SecretProvider>) -> HookMoveReport {
        spawn_hook_move(HookMove {
            db: self.pg.clone(),
            connections: self.pg.clone(),
            secrets,
            adapters: self.registry.clone(),
            public_url: PUBLIC_URL.into(),
            owner: "replica-a".into(),
            shared_secret_set: true,
        })
        .await
        .unwrap()
    }
}

/// The server's state over the stack's stores, before its Diagnosis store
/// is set.
fn state(
    pg: &Arc<PostgresDb>,
    secrets: Arc<dyn SecretProvider>,
    registry: &Arc<RegistryForge>,
) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    // `.scarab/` and a tag's commit are read through a fake (an external);
    // hooks go through the real adapter to the stub. Tag `v1` names a commit:
    // a tag delivery resolves it before it starts a Run.
    let fake = FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML);
    fake.set_commit("refs/tags/v1", "c".repeat(40));
    let reads: Arc<dyn ForgePort> = Arc::new(fake);
    AppState::new(pg.clone(), Arc::new(FakeClock::new(1_000)), logs)
        .with_public_url(PUBLIC_URL)
        .with_forgejo_webhook_secret(SHARED_SECRET.to_vec())
        .with_forge_connections(pg.clone())
        .with_secrets(secrets)
        .with_forge(reads)
        .with_forge_adapters(registry.clone())
        .with_security_events(pg.clone())
}

async fn stack() -> Option<Stack> {
    let Some(tdb) = migrated_db().await else {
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
    let hook_secret_reads = Arc::new(AtomicUsize::new(0));
    let secret_race = Arc::new(SecretRace::default());
    let counted = Arc::new(CountingSecrets {
        inner: secrets.clone(),
        hook_secret_reads: hook_secret_reads.clone(),
        race: secret_race.clone(),
        gate: None,
    });
    let state = state(&pg, counted, &registry).with_diagnoses(pg.clone());
    Some(Stack {
        tdb,
        app: router(state.clone()),
        state,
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
    .expect("the block has a list")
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
