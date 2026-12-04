//! Framed plugin UI over HTTP: the web UI mints a frame session for a Run,
//! the frame's static files are served with no credential, and its data
//! calls carry the session's token and reach the plugin with the Run's
//! context.
//!
//! Real admission, scheduler and Postgres for every store. The fakes are the
//! true externals: the login provider, the manifest's host
//! (`StaticFetcher`), the clock, and the plugin itself, a stand-in HTTP
//! server on a local socket reached through `with_plugin_endpoint_upstream`
//! (no network). Each test gets its own database and skips when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderName, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::{fresh_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::{Clock, RunId, Scheduler, StepId};
use scarab_forge::{Event, RepoRef};
use scarab_identity::{Binding, BindingOrigin, Principal, RbacStore, Role, Scope};
use scarab_plugin::{InstallationState, PluginStore, RuntimeStatus};
use scarab_server::config::ClientAddresses;
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::test_support::{
    manifest_sha256, StaticFetcher, ARGOCD_MANIFEST, ARGOCD_MANIFEST_SOURCE,
};
use scarab_server::{router, trigger_runs_from_event, AdmissionPorts, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeExecutor, FakeForge, InMemoryObjectStore, InMemorySessions,
};

const CLOCK_START_MS: i64 = 1_000_000;
const PUBLIC: &str = "https://ci.example.com";
const NAMESPACE: &str = "scarab-plugins";
const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const IMAGE: &str = "ghcr.io/acme/web@sha256:abc";

const PIPELINE: &str = r#"
on: { push: {} }
steps:
  - { id: bump, image: alpine }
  - id: live
    needs: [bump]
    invoke: plugin:argocd-prod/wait-live
    with: { app: web, image: "${{ outputs.bump.image }}" }
    gate_expires_after: 600
  - id: stage
    needs: [bump]
    invoke: plugin:argocd-stage/wait-live
    with: { app: web, image: x }
    gate_expires_after: 600
"#;

/// The Argo CD fixture manifest with `contribute_ui`, a page at each place,
/// and two link slots: `dashboard`, prefilled from the `argocd`
/// connection, and `docs`.
fn ui_manifest() -> String {
    let mut m = ui_manifest_value();
    m["links"] = json!({
        "dashboard": { "description": "The Application in Argo CD", "prefill_from_connection": "argocd" },
        "docs": { "description": "The runbook" }
    });
    m.to_string()
}

/// [`ui_manifest`] without its `docs` link slot, and with `dashboard`
/// reworded and no longer prefilled: what [`LINKS_NARROWER_SOURCE`] reads.
fn ui_manifest_without_docs() -> String {
    let mut m = ui_manifest_value();
    m["links"] = json!({
        "dashboard": { "description": "The Application's tree in Argo CD" }
    });
    m.to_string()
}

fn ui_manifest_value() -> Value {
    let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    m["capabilities"]
        .as_array_mut()
        .unwrap()
        .push(json!("contribute_ui"));
    m["ui"] = json!([
        { "point": "step_panel", "entry": "step.html", "height": 300 },
        { "point": "run_panel", "entry": "run.html", "height": 120 }
    ]);
    m
}

/// Where [`ui_manifest_without_docs`] is read from.
const LINKS_NARROWER_SOURCE: &str =
    "github.com/thulasi-ram/scarab-ci//crates/scarab-plugin-argocd/manifest.json@\
     0000000000000000000000000000000000000b11";

// ---------------------------------------------------------------------------
// The stand-in plugin
// ---------------------------------------------------------------------------

/// Every request the plugin got: its path and query, and its headers.
type Seen = Arc<Mutex<Vec<(String, HeaderMap)>>>;

async fn plugin_answer(State(seen): State<Seen>, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().to_string();
    seen.lock().unwrap().push((
        uri.path_and_query()
            .map(|p| p.to_string())
            .unwrap_or_default(),
        headers,
    ));
    match path.as_str() {
        "/ui/step.html" => (
            StatusCode::OK,
            [
                ("content-type", "text/html; charset=utf-8"),
                ("etag", "\"v1\""),
                ("set-cookie", "stolen=1"),
                ("cross-origin-resource-policy", "same-origin"),
            ],
            "<!doctype html><p>step</p>",
        )
            .into_response(),
        "/ui/api/data" => Json(json!({ "ok": true })).into_response(),
        "/ui/plain.txt" => (StatusCode::OK, [("content-type", "text/plain")], "x").into_response(),
        "/ui/api/html" => (StatusCode::OK, [("content-type", "text/html")], "<p>").into_response(),
        "/ui/api/missing" => (
            StatusCode::NOT_FOUND,
            [("content-type", "text/plain")],
            "no such deployment at internal-host:8080",
        )
            .into_response(),
        "/ui/api/bad" => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "since must be a number" })),
        )
            .into_response(),
        "/ui/moved.html" => (
            StatusCode::FOUND,
            [("location", "http://127.0.0.1:9/elsewhere")],
        )
            .into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

// ---------------------------------------------------------------------------
// The world
// ---------------------------------------------------------------------------

fn principal(subject: &str, roles: Vec<Role>) -> Principal {
    Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles,
    }
}

/// The server's state. `signed_in: false` is the dev-insecure posture: no
/// login, so nobody can mint a frame.
fn state(
    pg: &Arc<PostgresDb>,
    clock: &Arc<FakeClock>,
    upstream: &str,
    signed_in: bool,
) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let fetcher = StaticFetcher::new();
    fetcher.serve(ARGOCD_MANIFEST_SOURCE, &ui_manifest());
    fetcher.serve(LINKS_NARROWER_SOURCE, &ui_manifest_without_docs());
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("ada-code", principal("ada", vec![Role::Owner]))
            .with_credential("eve-code", principal("eve", vec![])),
    );
    let st = AppState::new(pg.clone(), clock.clone(), logs);
    let st = if signed_in {
        st.with_auth(auth, Arc::new(InMemorySessions::new()))
    } else {
        st
    };
    st.with_org_environments(pg.clone())
        .with_plugins(
            pg.clone(),
            PluginPolicy {
                enabled: true,
                namespace: NAMESPACE.into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_api_tokens(pg.clone())
        .with_rbac(pg.clone())
        .with_frame_sessions(pg.clone())
        .with_public_url(PUBLIC)
        .with_plugin_endpoint_upstream(upstream)
        .with_library_fetcher(Arc::new(fetcher))
}

/// A response: its status, headers and body.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Answer {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        headers,
        body,
    }
}

/// A person signed in: the session id and its CSRF token.
struct Login {
    session: String,
    csrf: String,
}

impl Login {
    fn cookie(&self) -> Vec<(&'static str, String)> {
        vec![
            ("cookie", format!("scarab_session={}", self.session)),
            ("x-csrf-token", self.csrf.clone()),
        ]
    }
    fn bearer(&self) -> String {
        format!("Bearer {}", self.session)
    }
}

async fn login(app: &Router, credential: &str) -> Login {
    let a = call(
        app,
        "POST",
        "/v1/auth/login",
        &[],
        Some(json!({ "credential": credential })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let v = a.json();
    Login {
        session: v["session"].as_str().unwrap().to_string(),
        csrf: v["csrf"].as_str().unwrap().to_string(),
    }
}

struct World {
    tdb: TestDb,
    pg: Arc<PostgresDb>,
    clock: Arc<FakeClock>,
    app: Router,
    seen: Seen,
    /// The stand-in plugin's base URL.
    upstream: String,
    run: RunId,
    ada: Login,
    /// `argocd-prod` in `acme`, which releases `live`.
    prod: String,
    /// `argocd-stage` in `acme`, which releases `stage`.
    stage: String,
    /// `argocd-prod` in org `other`.
    other_org_prod: String,
}

impl World {
    /// Drive the Run until its gates wait, with `bump`'s result `image`.
    async fn reach_the_gates(&self) {
        self.reach_the_gates_with(IMAGE).await;
    }

    /// Drive the Run until its gates wait, with `bump`'s result `image` set
    /// to `image`.
    async fn reach_the_gates_with(&self, image: &str) {
        let exec = FakeExecutor::new();
        exec.script_outcome(ExecState::Succeeded);
        let sched = Scheduler::new(
            self.pg.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            &exec,
            "sched",
        );
        sched.tick(&self.run).await.unwrap();
        sqlx::query("UPDATE step_runs SET results = $2 WHERE run_id = $1 AND step_id = 'bump'")
            .bind(&self.run.0)
            .bind(json!({ "image": image }))
            .execute(&self.tdb.pool)
            .await
            .unwrap();
        for _ in 0..3 {
            sched.tick(&self.run).await.unwrap();
        }
    }

    /// Three scheduler passes.
    async fn tick(&self) {
        let exec = FakeExecutor::new();
        exec.script_outcome(ExecState::Succeeded);
        let sched = Scheduler::new(
            self.pg.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            &exec,
            "sched",
        );
        for _ in 0..3 {
            sched.tick(&self.run).await.unwrap();
        }
    }

    /// The Run detail, as ada reads it.
    async fn run_detail(&self) -> Value {
        let bearer = self.ada.bearer();
        let a = call(
            &self.app,
            "GET",
            &format!("/v1/runs/{}", self.run.0),
            &[("authorization", bearer.as_str())],
            None,
        )
        .await;
        assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
        a.json()
    }

    /// Step `step`'s `gate_state` in the Run detail.
    async fn gate_state(&self, step: &str) -> Value {
        let detail = self.run_detail().await;
        detail["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == step)
            .map(|s| s["gate_state"].clone())
            .unwrap_or(Value::Null)
    }

    /// Mint with `headers` (a cookie session's) for `body`.
    async fn mint(&self, headers: &[(&str, &str)], body: Value) -> Answer {
        call(
            &self.app,
            "POST",
            &format!("/v1/runs/{}/plugin-frames", self.run.0),
            headers,
            Some(body),
        )
        .await
    }

    /// Ada's `step_panel` session for `live`: its token.
    async fn ada_live_token(&self) -> String {
        self.token_of(
            &self.ada,
            json!({ "installation_id": self.prod, "point": "step_panel", "step": "live" }),
        )
        .await
    }

    /// `who`'s session for `body`: its token.
    async fn token_of(&self, who: &Login, body: Value) -> String {
        let cookie = who.cookie();
        let headers: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let a = self.mint(&headers, body).await;
        assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
        a.json()["token"].as_str().unwrap().to_string()
    }

    /// A static file request for `path` of `prod`, with `headers`.
    async fn file(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Answer {
        call(
            &self.app,
            method,
            &format!("/v1/plugin-frames/{}/{path}", self.prod),
            headers,
            None,
        )
        .await
    }

    /// Mark `argocd-prod` held by the plugin runtime: its probe failed.
    async fn hold_prod(&self) {
        let now = PluginStore::installation(&*self.pg, "acme", "argocd-prod")
            .await
            .unwrap()
            .unwrap();
        assert!(PluginStore::set_runtime_status(
            &*self.pg,
            &self.prod,
            InstallationState::Enabled,
            now.state_version,
            RuntimeStatus::ProbeFailed,
            "network policy not enforced",
            None,
        )
        .await
        .unwrap());
    }

    /// A data call with `token`.
    async fn data(&self, token: &str, path: &str) -> Answer {
        let bearer = format!("Bearer {token}");
        let cookie = format!("scarab_session={}", self.ada.session);
        call(
            &self.app,
            "GET",
            &format!("/v1/plugin-frames/{}/api/{path}", self.prod),
            &[
                ("authorization", bearer.as_str()),
                ("cookie", cookie.as_str()),
                ("x-request-id", "chosen-by-the-frame"),
            ],
            None,
        )
        .await
    }

    /// The requests the plugin got, and forget them.
    fn plugin_saw(&self) -> Vec<(String, HeaderMap)> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }

    async fn cleanup(self) {
        self.tdb.cleanup().await;
    }
}

async fn install(app: &Router, ada: &Login, org: &str, name: &str) -> String {
    let bearer = ada.bearer();
    let a = call(
        app,
        "POST",
        &format!("/v1/orgs/{org}/plugins"),
        &[("authorization", bearer.as_str())],
        Some(json!({
            "name": name,
            "image": format!("ghcr.io/thulasi-ram/scarab-plugin-argocd@sha256:{}", "a".repeat(64)),
            "source": ARGOCD_MANIFEST_SOURCE,
            "manifest_sha256": manifest_sha256(&ui_manifest()),
        })),
    )
    .await;
    assert_eq!(a.status, StatusCode::CREATED, "{:?}", a.json());
    a.json()["id"].as_str().unwrap().to_string()
}

/// `argocd-prod` and `argocd-stage` in `acme` and an `argocd-prod` in
/// `other`, each with pages; a Run in `acme/web` whose gates are not
/// reached yet; the stand-in plugin up.
async fn world() -> Option<World> {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let clock = Arc::new(FakeClock::new(CLOCK_START_MS));

    let seen: Seen = Arc::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let plugin_app = Router::new()
        .fallback(plugin_answer)
        .with_state(seen.clone());
    tokio::spawn(async move {
        axum::serve(listener, plugin_app).await.unwrap();
    });

    let app = router(state(&pg, &clock, &upstream, true));
    let ada = login(&app, "ada-code").await;
    let prod = install(&app, &ada, "acme", "argocd-prod").await;
    let stage = install(&app, &ada, "acme", "argocd-stage").await;
    let other_org_prod = install(&app, &ada, "other", "argocd-prod").await;

    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", PIPELINE)
        .with_commit("refs/heads/main", SHA);
    let ports = AdmissionPorts {
        plugins: Some(pg.as_ref()),
        ..Default::default()
    };
    let push = Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    };
    let out = trigger_runs_from_event(&forge, pg.as_ref(), clock.as_ref(), ports, &push)
        .await
        .unwrap();
    assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
    Some(World {
        tdb,
        pg,
        clock,
        app,
        seen,
        upstream,
        run: out.runs[0].clone(),
        ada,
        prod,
        stage,
        other_org_prod,
    })
}

/// The context header the plugin got, decoded.
fn context_of(headers: &HeaderMap) -> Value {
    let raw = headers
        .get("x-scarab-frame-context")
        .expect("a context header")
        .to_str()
        .unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

/// Only a person's browser session mints, for a Run they can read, an
/// installation of the Run's org, and a gate that installation releases.
/// The Run detail lists the frames a mint accepts.
#[tokio::test]
async fn a_frame_is_minted_for_a_browser_session_and_a_gate_the_plugin_releases() {
    let Some(w) = world().await else { return };
    let ada_cookie = w.ada.cookie();
    let ada: Vec<(&str, &str)> = ada_cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let live = json!({ "installation_id": w.prod, "point": "step_panel", "step": "live" });

    // A Bearer session is not a browser.
    let bearer = w.ada.bearer();
    let a = w
        .mint(&[("authorization", bearer.as_str())], live.clone())
        .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{:?}", a.json());
    // Nor is an API token. Minting one needs a role binding in the org.
    w.pg.grant(
        &Binding {
            subject: "ada".into(),
            scope: Scope::Org("acme".into()),
            role: Role::Owner,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let minted = call(
        &w.app,
        "POST",
        "/v1/me/tokens",
        &[("authorization", bearer.as_str())],
        Some(json!({ "org": "acme", "name": "ci", "role": "member", "expires_in_days": 1 })),
    )
    .await;
    assert_eq!(minted.status, StatusCode::CREATED, "{:?}", minted.json());
    let pat = format!("Bearer {}", minted.json()["token"].as_str().unwrap());
    let a = w
        .mint(&[("authorization", pat.as_str())], live.clone())
        .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{:?}", a.json());
    // A cookie without its CSRF token is refused.
    let a = w.mint(&ada[..1], live.clone()).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    // A viewer who cannot read the Run.
    let eve = login(&w.app, "eve-code").await;
    let eve_cookie = eve.cookie();
    let eve: Vec<(&str, &str)> = eve_cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = w.mint(&eve, live.clone()).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    // An installation of another org.
    let a = w
        .mint(
            &ada,
            json!({ "installation_id": w.other_org_prod, "point": "step_panel", "step": "live" }),
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    // A step that is not a gate, and a gate another installation releases.
    for step in ["bump", "stage"] {
        let a = w
            .mint(
                &ada,
                json!({ "installation_id": w.prod, "point": "step_panel", "step": step }),
            )
            .await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{step}");
    }
    // A run_panel frame names no step.
    let a = w
        .mint(
            &ada,
            json!({ "installation_id": w.prod, "point": "run_panel", "step": "live" }),
        )
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);

    let a = w.mint(&ada, live.clone()).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let v = a.json();
    assert_eq!(
        v["frame_url"],
        format!("{PUBLIC}/v1/plugin-frames/{}/step.html", w.prod)
    );
    let token = v["token"].as_str().unwrap();
    assert!(!v["frame_url"].as_str().unwrap().contains(token));
    assert_eq!(v["expires_at"], CLOCK_START_MS + 10 * 60 * 1000);
    // No link slot is bound yet.
    assert_eq!(v["links"], json!({}));
    let a = w
        .mint(
            &ada,
            json!({ "installation_id": w.prod, "point": "run_panel" }),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(
        a.json()["frame_url"],
        format!("{PUBLIC}/v1/plugin-frames/{}/run.html", w.prod)
    );

    // The Run detail lists the frames of acme's installations only.
    let a = call(
        &w.app,
        "GET",
        &format!("/v1/runs/{}", w.run.0),
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    let mut frames: Vec<(String, String, Option<String>)> = a.json()["plugin_frames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["installation_name"].as_str().unwrap().to_string(),
                f["point"].as_str().unwrap().to_string(),
                f["step"].as_str().map(str::to_string),
            )
        })
        .collect();
    frames.sort();
    assert_eq!(
        frames,
        vec![
            ("argocd-prod".into(), "run_panel".into(), None),
            (
                "argocd-prod".into(),
                "step_panel".into(),
                Some("live".into())
            ),
            ("argocd-stage".into(), "run_panel".into(), None),
            (
                "argocd-stage".into(),
                "step_panel".into(),
                Some("stage".into())
            ),
        ]
    );

    // With no sign-in nobody could mint one, so none is listed.
    let insecure = router(state(&w.pg, &w.clock, &w.upstream, false));
    let a = call(
        &insecure,
        "GET",
        &format!("/v1/runs/{}", w.run.0),
        &[],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert!(a.json()["steps"].is_array());
    assert!(a.json().get("plugin_frames").is_none(), "{:?}", a.json());
    w.cleanup().await;
}

/// A data call reaches the plugin with the Run's context and none of the
/// viewer's credentials; the gate's inputs only once the gate is reached.
/// Every frame answer carries core's headers and no CORP.
#[tokio::test]
async fn a_data_call_carries_the_context_and_never_a_credential() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;

    let a = w.data(&token, "data?since=5").await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(a.json(), json!({ "ok": true }));
    let saw = w.plugin_saw();
    assert_eq!(saw.len(), 1);
    let (path, headers) = &saw[0];
    assert_eq!(path, "/ui/api/data?since=5");
    assert!(headers.get("cookie").is_none());
    assert!(headers.get("authorization").is_none());
    assert_ne!(
        headers.get("x-request-id").unwrap().to_str().unwrap(),
        "chosen-by-the-frame"
    );
    let ctx = context_of(headers);
    assert_eq!(ctx["v"], 1);
    assert_eq!(ctx["org"], "acme");
    assert_eq!(ctx["project"], "web");
    assert_eq!(ctx["run"], w.run.0);
    assert_eq!(ctx["point"], "step_panel");
    assert_eq!(ctx["step"], "live");
    assert_eq!(ctx["gate"]["state"], "not_reached");
    assert!(ctx["gate"].get("inputs").is_none(), "{ctx}");
    assert!(ctx["gate"].get("inputs_omitted").is_none(), "{ctx}");

    for (name, want) in [
        ("access-control-allow-origin", Some("*")),
        ("access-control-allow-credentials", None),
        ("cross-origin-resource-policy", None),
        ("referrer-policy", Some("no-referrer")),
        ("x-content-type-options", Some("nosniff")),
        ("cache-control", Some("no-store")),
        ("x-frame-options", None),
    ] {
        assert_eq!(a.header(name), want, "{name}");
    }
    let csp = a.header("content-security-policy").unwrap();
    assert!(
        csp.starts_with("sandbox allow-scripts; default-src 'none';"),
        "{csp}"
    );
    assert!(csp.contains(&format!(
        "connect-src {PUBLIC}/v1/plugin-frames/{}/;",
        w.prod
    )));
    assert!(a
        .header("permissions-policy")
        .unwrap()
        .contains("camera=()"));

    // Reached: the wait's inputs ride along once the check is made again.
    w.reach_the_gates().await;
    w.clock.advance(5_000);
    let a = w.data(&token, "data").await;
    assert_eq!(a.status, StatusCode::OK);
    let ctx = context_of(&w.plugin_saw()[0].1);
    assert_eq!(ctx["gate"]["state"], "open");
    assert_eq!(ctx["gate"]["resolved_at"], Value::Null);
    assert_eq!(ctx["gate"]["inputs"]["app"], "web");
    assert_eq!(ctx["gate"]["inputs"]["image"], IMAGE);
    assert!(ctx["gate"].get("inputs_omitted").is_none(), "{ctx}");
    assert!(ctx["attempt"].is_string());

    // A 4xx is passed on: a JSON body as it is, any other body replaced
    // by a fixed line that names only the status.
    let a = w.data(&token, "bad").await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.json(), json!({ "error": "since must be a number" }));
    let a = w.data(&token, "missing").await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(a.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(String::from_utf8_lossy(&a.body), "the plugin answered 404");
    assert_eq!(a.header("cache-control"), Some("no-store"));
    w.plugin_saw();

    // A data answer is JSON only.
    let a = w.data(&token, "html").await;
    assert_eq!(a.status, StatusCode::BAD_GATEWAY);
    assert_eq!(a.header("access-control-allow-origin"), Some("*"));
    // No token, another token, or a token of another installation's path.
    let cookie = format!("scarab_session={}", w.ada.session);
    let a = call(
        &w.app,
        "GET",
        &format!("/v1/plugin-frames/{}/api/data", w.prod),
        &[("cookie", cookie.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.header("access-control-allow-origin"), Some("*"));
    assert_eq!(
        w.data("not-a-token", "data").await.status,
        StatusCode::UNAUTHORIZED
    );
    let bearer = format!("Bearer {token}");
    let a = call(
        &w.app,
        "GET",
        &format!("/v1/plugin-frames/{}/api/data", w.other_org_prod),
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    w.cleanup().await;
}

/// Static files need no credential, carry no context, keep only the
/// plugin's `content-type` and `etag`, and load only inside a frame.
#[tokio::test]
async fn static_files_are_served_to_a_frame_with_no_credential() {
    let Some(w) = world().await else { return };
    let page = format!("/v1/plugin-frames/{}/step.html", w.prod);

    let cookie = format!("scarab_session={}", w.ada.session);
    let bearer = w.ada.bearer();
    let a = call(
        &w.app,
        "GET",
        &page,
        &[
            ("sec-fetch-dest", "iframe"),
            ("cookie", cookie.as_str()),
            ("authorization", bearer.as_str()),
        ],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(a.header("content-type"), Some("text/html; charset=utf-8"));
    assert_eq!(a.header("etag"), Some("\"v1\""));
    assert_eq!(a.header("cache-control"), Some("no-cache"));
    assert_eq!(a.header("set-cookie"), None);
    assert_eq!(a.header("cross-origin-resource-policy"), None);
    assert_eq!(a.header("access-control-allow-origin"), Some("*"));
    let saw = w.plugin_saw();
    assert_eq!(saw[0].0, "/ui/step.html");
    assert!(saw[0].1.get("x-scarab-frame-context").is_none());
    assert!(saw[0].1.get("cookie").is_none());
    assert!(saw[0].1.get("authorization").is_none());

    // HEAD is a GET without the body.
    let a = w.file("HEAD", "step.html", &[]).await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(a.header("etag"), Some("\"v1\""));
    assert!(a.body.is_empty());
    assert_eq!(w.plugin_saw()[0].0, "/ui/step.html");

    // Never as a page of its own.
    let a = call(
        &w.app,
        "GET",
        &page,
        &[("sec-fetch-dest", "document")],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    // A path that reads two ways, a media type not listed, a redirect.
    for (path, want) in [
        ("a/%2e%2e/step.html", StatusCode::BAD_REQUEST),
        ("a%2Fb.html", StatusCode::BAD_REQUEST),
        ("Api/data", StatusCode::BAD_REQUEST),
        ("api;x/data", StatusCode::BAD_REQUEST),
        ("api%20/data", StatusCode::BAD_REQUEST),
        ("api./data", StatusCode::BAD_REQUEST),
        ("_api/data", StatusCode::BAD_REQUEST),
        ("API/data", StatusCode::BAD_REQUEST),
        ("plain.txt", StatusCode::BAD_GATEWAY),
        ("moved.html", StatusCode::BAD_GATEWAY),
    ] {
        let a = call(
            &w.app,
            "GET",
            &format!("/v1/plugin-frames/{}/{path}", w.prod),
            &[],
            None,
        )
        .await;
        assert_eq!(a.status, want, "{path}");
    }
    // Only the two the plugin was asked for and passed nothing of.
    let asked: Vec<String> = w.plugin_saw().into_iter().map(|(p, _)| p).collect();
    assert_eq!(asked, vec!["/ui/plain.txt", "/ui/moved.html"]);

    // A refusal the frame can read: no such installation, or no id at all.
    for uri in [
        "/v1/plugin-frames/ffffffffff/step.html",
        "/v1/plugin-frames/not-an-id/step.html",
    ] {
        let a = call(&w.app, "GET", uri, &[], None).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(a.header("access-control-allow-origin"), Some("*"), "{uri}");
    }
    let unknown = call(
        &w.app,
        "GET",
        "/v1/plugin-frames/ffffffffff/step.html",
        &[],
        None,
    )
    .await;
    assert_eq!(unknown.json()["code"], "plugin_frame_unavailable");
    // A plugin that cannot be reached is the same 404, with the same body.
    let unreachable = router(state(&w.pg, &w.clock, "http://127.0.0.1:1", true));
    let a = call(&unreachable, "GET", &page, &[], None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(a.json(), unknown.json());

    // The CORS preflight of a data call.
    let a = call(
        &w.app,
        "OPTIONS",
        &format!("/v1/plugin-frames/{}/api/data", w.prod),
        &[
            ("origin", "null"),
            ("access-control-request-method", "GET"),
            ("access-control-request-headers", "authorization"),
        ],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    assert_eq!(a.header("access-control-allow-origin"), Some("*"));
    assert_eq!(
        a.header("access-control-allow-headers"),
        Some("authorization")
    );
    assert_eq!(a.header("access-control-allow-methods"), Some("GET"));
    assert_eq!(a.header("access-control-max-age"), Some("600"));
    assert_eq!(a.header("access-control-allow-credentials"), None);
    w.cleanup().await;
}

/// `method` on `path` of the org admin API as `who` (a Bearer session).
async fn admin_call(
    w: &World,
    who: &Login,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Answer {
    let bearer = who.bearer();
    call(
        &w.app,
        method,
        &format!("/v1/orgs/acme/plugins/{path}"),
        &[("authorization", bearer.as_str())],
        body,
    )
    .await
}

/// The `links` a mint of `prod`'s `live` frame hands ada's page.
async fn minted_links(w: &World) -> Value {
    let cookie = w.ada.cookie();
    let headers: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = w
        .mint(
            &headers,
            json!({ "installation_id": w.prod, "point": "step_panel", "step": "live" }),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    a.json()["links"].clone()
}

/// An org admin binds a manifest's link slots to base URLs, rebinds and
/// clears them; a mint hands the page the bound slots only. A slot the
/// manifest does not declare is 404, a malformed base URL 400, and someone
/// who is not an org admin is refused every link route.
#[tokio::test]
async fn link_slots_are_bound_by_an_org_admin_and_a_mint_hands_out_the_bound_ones() {
    let Some(w) = world().await else { return };
    let ada = &w.ada;
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(
        a.json(),
        json!([
            {
                "slot": "dashboard",
                "description": "The Application in Argo CD",
                "prefill_from_connection": "argocd",
                "binding": null
            },
            { "slot": "docs", "description": "The runbook", "prefill_from_connection": null, "binding": null }
        ])
    );
    assert_eq!(minted_links(&w).await, json!({}));

    // Not an org admin: every link route is refused.
    let eve = login(&w.app, "eve-code").await;
    let put = json!({ "base_url": "https://evil.example" });
    for (method, path, body) in [
        ("GET", "argocd-prod/links", None),
        ("PUT", "argocd-prod/links/dashboard", Some(put.clone())),
        ("DELETE", "argocd-prod/links/dashboard", None),
    ] {
        let a = admin_call(&w, &eve, method, path, body).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // A slot the manifest does not declare, and a malformed base URL.
    let a = admin_call(&w, ada, "PUT", "argocd-prod/links/logs", Some(put.clone())).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/logs", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    for bad in [
        "argocd.example.com",
        "ftp://argocd.example.com",
        "https://user:pw@argocd.example.com",
        "https://argocd.example.com/?x=1",
        "https://argocd.example.com/#x",
        "javascript:alert(1)",
    ] {
        let a = admin_call(
            &w,
            ada,
            "PUT",
            "argocd-prod/links/dashboard",
            Some(json!({ "base_url": bad })),
        )
        .await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(minted_links(&w).await, json!({}));

    // Bind: the trailing `/` goes; the mint hands out the bound slot only.
    let a = admin_call(
        &w,
        ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "https://argocd.example.com/argo/" })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let bound = a.json();
    assert_eq!(bound["slot"], json!("dashboard"));
    assert_eq!(
        bound["binding"]["base_url"],
        json!("https://argocd.example.com/argo")
    );
    assert_eq!(bound["binding"]["updated_at"], json!(CLOCK_START_MS));
    assert!(bound["binding"]["updated_by"].is_string(), "{bound}");
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://argocd.example.com/argo" })
    );

    // Rebind replaces it.
    let a = admin_call(
        &w,
        ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "http://argocd.internal:8080" })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "http://argocd.internal:8080" })
    );
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    assert_eq!(
        a.json()[0]["binding"]["base_url"],
        json!("http://argocd.internal:8080")
    );
    assert_eq!(a.json()[1]["binding"], Value::Null);

    // Clear: gone from the mint; a second clear finds nothing.
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(minted_links(&w).await, json!({}));
    w.cleanup().await;
}

/// A binding row for a slot the manifest does not declare (written behind
/// the API's back) is never handed out by a mint, and an org admin can still
/// clear it.
#[tokio::test]
async fn a_binding_of_an_undeclared_slot_is_not_minted_and_can_be_cleared() {
    let Some(w) = world().await else { return };
    let ada = &w.ada;
    let a = admin_call(
        &w,
        ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "https://argocd.example.com" })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    sqlx::query(
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ($1, 'logs', 'https://logs.example.com', 'ada', 1)",
    )
    .bind(&w.prod)
    .execute(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://argocd.example.com" })
    );
    // The list shows the manifest's slots only.
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    let slots: Vec<Value> = a
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["slot"].clone())
        .collect();
    assert_eq!(slots, vec![json!("dashboard"), json!("docs")]);

    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/logs", None).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plugin_link_bindings WHERE installation_id = $1 AND slot = 'logs'",
    )
    .bind(&w.prod)
    .fetch_one(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/logs", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    w.cleanup().await;
}

/// An upgrade to a manifest without a link slot deletes that slot's
/// binding and keeps the others; an uninstall deletes them all.
#[tokio::test]
async fn an_upgrade_that_drops_a_link_slot_deletes_its_binding() {
    let Some(w) = world().await else { return };
    let ada = &w.ada;
    for slot in ["dashboard", "docs"] {
        let a = admin_call(
            &w,
            ada,
            "PUT",
            &format!("argocd-prod/links/{slot}"),
            Some(json!({ "base_url": format!("https://{slot}.example.com") })),
        )
        .await;
        assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    }
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://dashboard.example.com", "docs": "https://docs.example.com" })
    );

    let a = admin_call(
        &w,
        ada,
        "POST",
        "argocd-prod/upgrade-fetch",
        Some(json!({ "source": LINKS_NARROWER_SOURCE })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let fetched = a.json();
    assert_eq!(
        fetched["diff"]["links"],
        json!({ "added": [], "removed": ["docs"], "unchanged": ["dashboard"] })
    );
    assert_eq!(
        fetched["diff"]["links_changed"],
        json!([{
            "name": "dashboard",
            "old_description": "The Application in Argo CD",
            "new_description": "The Application's tree in Argo CD",
            "old_prefill_from_connection": "argocd",
            "new_prefill_from_connection": null
        }])
    );
    assert_eq!(fetched["needs_step_up"], json!(false), "{fetched}");
    let a = admin_call(
        &w,
        ada,
        "POST",
        "argocd-prod/upgrade",
        Some(json!({
            "image": fetched["current_image"],
            "source": fetched["source"],
            "manifest_sha256": fetched["manifest_sha256"],
            "expected_current_sha256": fetched["current_manifest_sha256"],
        })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT slot FROM plugin_link_bindings WHERE installation_id = $1")
            .bind(&w.prod)
            .fetch_all(&w.tdb.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec!["dashboard".to_string()]);

    let a = admin_call(&w, ada, "DELETE", "argocd-prod", None).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM plugin_link_bindings WHERE installation_id = $1")
            .bind(&w.prod)
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    w.cleanup().await;
}

/// A kill answers a data call 503 and a static file 404, the answer of an
/// id that names nothing, with one body that names nothing; a logout and an
/// idle session end the data calls.
#[tokio::test]
async fn a_kill_a_logout_and_an_idle_session_end_the_frame() {
    let Some(w) = world().await else { return };
    let bearer = w.ada.bearer();
    let token = w.ada_live_token().await;
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);

    let a = call(
        &w.app,
        "POST",
        "/v1/orgs/acme/plugins/argocd-prod/kill",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    w.clock.advance(5_000);
    let data = w.data(&token, "data").await;
    let file = w.file("GET", "step.html", &[]).await;
    let unknown = call(
        &w.app,
        "GET",
        "/v1/plugin-frames/ffffffffff/step.html",
        &[],
        None,
    )
    .await;
    assert_eq!(data.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(file.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown.status, StatusCode::NOT_FOUND);
    // The same body as for an id that names nothing: no name, no state.
    assert_eq!(data.json(), unknown.json());
    assert_eq!(file.json(), unknown.json());
    assert_eq!(file.json()["code"], "plugin_frame_unavailable");
    let text = String::from_utf8_lossy(&file.body).to_string();
    assert!(!text.contains("argocd") && !text.contains("kill"), "{text}");
    let a = call(
        &w.app,
        "POST",
        "/v1/orgs/acme/plugins/argocd-prod/enable",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    w.clock.advance(5_000);
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);

    // Idle past its window: refused, and a fresh mint works.
    w.clock.advance(10 * 60 * 1000);
    assert_eq!(
        w.data(&token, "data").await.status,
        StatusCode::UNAUTHORIZED
    );
    let token = w.ada_live_token().await;
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);

    // The login session ends: so does the frame session, within the check
    // window.
    let a = call(
        &w.app,
        "POST",
        "/v1/auth/logout",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    w.clock.advance(5_000);
    assert_eq!(
        w.data(&token, "data").await.status,
        StatusCode::UNAUTHORIZED
    );
    w.cleanup().await;
}

/// A held installation is refused like a killed one on the frame routes: a
/// data call 503, a static file the 404 of an id that names nothing; the
/// mint, for a signed-in viewer of the Run, tells held apart.
#[tokio::test]
async fn a_held_installation_serves_no_frame() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    w.hold_prod().await;
    w.clock.advance(5_000);
    for (a, want) in [
        (
            w.data(&token, "data").await,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (w.file("GET", "step.html", &[]).await, StatusCode::NOT_FOUND),
    ] {
        assert_eq!(a.status, want);
        assert_eq!(a.json()["code"], "plugin_frame_unavailable");
        assert!(!String::from_utf8_lossy(&a.body).contains("held"));
    }
    let cookie = w.ada.cookie();
    let ada: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = w
        .mint(
            &ada,
            json!({ "installation_id": w.prod, "point": "step_panel", "step": "live" }),
        )
        .await;
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(a.json()["code"], "plugin_held");
    // The Run page lists no frame of it.
    let detail = w.run_detail().await;
    let names: Vec<&str> = detail["plugin_frames"]
        .as_array()
        .map(|f| {
            f.iter()
                .map(|f| f["installation_name"].as_str().unwrap())
                .collect()
        })
        .unwrap_or_default();
    assert!(!names.contains(&"argocd-prod"), "{names:?}");
    w.cleanup().await;
}

/// An uninstall ends its frame sessions and its static files.
#[tokio::test]
async fn an_uninstall_ends_the_frame() {
    let Some(w) = world().await else { return };
    let bearer = w.ada.bearer();
    let token = w.ada_live_token().await;
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);
    let a = call(
        &w.app,
        "DELETE",
        "/v1/orgs/acme/plugins/argocd-prod",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM plugin_frame_sessions WHERE installation_id = $1")
            .bind(&w.prod)
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    w.clock.advance(5_000);
    assert_eq!(
        w.data(&token, "data").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        w.file("GET", "step.html", &[]).await.status,
        StatusCode::NOT_FOUND
    );
    w.cleanup().await;
}

/// The context's `gate.state` and the Run detail's `gate_state` say the
/// same thing as a wait moves from not reached to open to its verdict:
/// passed and expired here; a `run_panel` frame gets every gate its
/// installation releases.
#[tokio::test]
async fn the_gate_state_follows_the_wait_to_passed_and_expired() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    assert_eq!(w.gate_state("live").await, "not_reached");
    assert_eq!(w.gate_state("bump").await, Value::Null);

    w.reach_the_gates().await;
    assert_eq!(w.gate_state("live").await, "open");
    assert_eq!(w.gate_state("stage").await, "open");

    scarab_engine::release_gate(
        w.pg.as_ref(),
        w.clock.as_ref(),
        &w.run,
        &StepId("live".into()),
    )
    .await
    .unwrap();
    w.tick().await;
    assert_eq!(w.gate_state("live").await, "passed");
    w.clock.advance(5_000);
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);
    let ctx = context_of(&w.plugin_saw()[0].1);
    assert_eq!(ctx["gate"]["state"], "passed");
    assert!(ctx["gate"]["resolved_at"].is_i64(), "{ctx}");
    assert_eq!(ctx["gate"]["inputs"]["image"], IMAGE);

    // `stage` waits past its 600 s.
    w.clock.advance(600_000);
    w.tick().await;
    assert_eq!(w.gate_state("stage").await, "expired");
    assert_eq!(w.gate_state("live").await, "passed");

    // A run_panel frame of argocd-prod: the one gate it releases.
    let run_token = w
        .token_of(
            &w.ada,
            json!({ "installation_id": w.prod, "point": "run_panel" }),
        )
        .await;
    assert_eq!(w.data(&run_token, "data").await.status, StatusCode::OK);
    let ctx = context_of(&w.plugin_saw()[0].1);
    assert_eq!(ctx["point"], "run_panel");
    assert!(ctx.get("step").is_none(), "{ctx}");
    let gates = ctx["gates"].as_array().unwrap();
    assert_eq!(gates.len(), 1, "{ctx}");
    assert_eq!(gates[0]["step"], "live");
    assert!(gates[0]["attempt"].is_string());
    assert_eq!(gates[0]["state"], "passed");
    assert_eq!(gates[0]["inputs"]["image"], IMAGE);
    w.cleanup().await;
}

/// A rejected wait is `failed`; a wait the Run's cancel ended is
/// `cancelled`.
#[tokio::test]
async fn the_gate_state_follows_the_wait_to_failed_and_cancelled() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    w.reach_the_gates().await;
    let rejected = scarab_engine::reject_gate(
        w.pg.as_ref(),
        w.clock.as_ref(),
        &w.run,
        &StepId("live".into()),
        "ada",
        "rolled back",
        None,
    )
    .await
    .unwrap();
    assert!(rejected);
    assert_eq!(w.gate_state("live").await, "failed");
    w.clock.advance(5_000);
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);
    let ctx = context_of(&w.plugin_saw()[0].1);
    assert_eq!(ctx["gate"]["state"], "failed");
    assert!(ctx["gate"]["resolved_at"].is_i64(), "{ctx}");

    let cancelled = scarab_engine::cancel_run_request(
        w.pg.as_ref(),
        w.clock.as_ref(),
        &w.run,
        Some("ada".into()),
        None,
    )
    .await
    .unwrap();
    assert!(cancelled, "the Run settled before the cancel");
    w.tick().await;
    assert_eq!(w.gate_state("stage").await, "cancelled");
    assert_eq!(w.gate_state("live").await, "failed");
    w.cleanup().await;
}

/// A context over 8 KiB goes without the gate's inputs, and says so.
#[tokio::test]
async fn inputs_too_large_for_the_context_are_left_out_and_marked() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    w.reach_the_gates_with(&"a".repeat(7_000)).await;
    let a = w.data(&token, "data").await;
    assert_eq!(a.status, StatusCode::OK);
    let saw = w.plugin_saw();
    let raw = saw[0].1.get("x-scarab-frame-context").unwrap();
    assert!(raw.len() <= 8 * 1024, "{}", raw.len());
    let ctx = context_of(&saw[0].1);
    assert_eq!(ctx["gate"]["state"], "open");
    assert!(ctx["gate"].get("inputs").is_none(), "{ctx}");
    assert_eq!(ctx["gate"]["inputs_omitted"], true);
    w.cleanup().await;
}

/// A session in use every few minutes still ends 8 hours after its mint.
#[tokio::test]
async fn a_frame_session_ends_eight_hours_after_its_mint() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    // 53 × 9 minutes: 7 h 57 min, each step within the 10-minute idle
    // window.
    for _ in 0..53 {
        w.clock.advance(9 * 60 * 1000);
        assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);
    }
    w.clock.advance(9 * 60 * 1000);
    assert_eq!(
        w.data(&token, "data").await.status,
        StatusCode::UNAUTHORIZED
    );
    w.cleanup().await;
}

/// A viewer whose role on the Run's org is revoked loses the frame within
/// the check window.
#[tokio::test]
async fn a_viewer_who_can_no_longer_read_the_run_loses_the_frame() {
    let Some(w) = world().await else { return };
    w.pg.grant(
        &Binding {
            subject: "eve".into(),
            scope: Scope::Org("acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let eve = login(&w.app, "eve-code").await;
    let token = w
        .token_of(
            &eve,
            json!({ "installation_id": w.prod, "point": "step_panel", "step": "live" }),
        )
        .await;
    assert_eq!(w.data(&token, "data").await.status, StatusCode::OK);
    w.pg.revoke("eve", &Scope::Org("acme".into()))
        .await
        .unwrap();
    // Within the window the kept check stands; after it, refused.
    w.clock.advance(5_000);
    assert_eq!(
        w.data(&token, "data").await.status,
        StatusCode::UNAUTHORIZED
    );
    w.cleanup().await;
}

/// A frame session makes at most 120 data calls a minute; the 121st is a
/// 429 the frame can read, and never reaches the plugin.
#[tokio::test]
async fn a_frame_session_is_limited_per_minute() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    for i in 0..120 {
        assert_eq!(w.data(&token, "data").await.status, StatusCode::OK, "{i}");
    }
    assert_eq!(w.plugin_saw().len(), 120);
    let a = w.data(&token, "data").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.json()["code"], "plugin_frame_rate_limited");
    assert_eq!(a.header("retry-after"), Some("10"));
    assert_eq!(a.header("access-control-allow-origin"), Some("*"));
    assert!(w.plugin_saw().is_empty());
    // Another session of the same viewer has its own count.
    let other = w
        .token_of(
            &w.ada,
            json!({ "installation_id": w.prod, "point": "run_panel" }),
        )
        .await;
    assert_eq!(w.data(&other, "data").await.status, StatusCode::OK);
    w.cleanup().await;
}

/// A login session holds at most 64 live frame sessions of one
/// installation; another installation still mints, and once they idle out
/// it mints again.
#[tokio::test]
async fn a_login_session_holds_a_bounded_number_of_frame_sessions_per_installation() {
    let Some(w) = world().await else { return };
    let cookie = w.ada.cookie();
    let ada: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let body = json!({ "installation_id": w.prod, "point": "run_panel" });
    assert_eq!(
        scarab_plugin::MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION,
        64
    );
    for i in 0..scarab_plugin::MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION {
        assert_eq!(
            w.mint(&ada, body.clone()).await.status,
            StatusCode::OK,
            "{i}"
        );
    }
    let a = w.mint(&ada, body.clone()).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.json()["code"], "plugin_frame_sessions_full");
    // `argocd-stage` has its own count.
    let stage = json!({ "installation_id": w.stage, "point": "run_panel" });
    assert_eq!(w.mint(&ada, stage).await.status, StatusCode::OK);
    w.clock.advance(10 * 60 * 1000);
    assert_eq!(w.mint(&ada, body).await.status, StatusCode::OK);
    w.cleanup().await;
}

/// A static file request from `peer` to `app`, with `X-Real-IP: real_ip`.
async fn file_from(app: &Router, installation: &str, peer: &str, real_ip: &str) -> Answer {
    let mut req = Request::builder()
        .method("GET")
        .uri(format!("/v1/plugin-frames/{installation}/step.html"))
        .header("x-real-ip", real_ip)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(
        format!("{peer}:40000")
            .parse::<std::net::SocketAddr>()
            .unwrap(),
    ));
    let resp = app.clone().oneshot(req).await.unwrap();
    Answer {
        status: resp.status(),
        headers: resp.headers().clone(),
        body: Vec::new(),
    }
}

/// With `SCARAB_CLIENT_IP_HEADER` unset, every request from one peer (a
/// proxy) shares one address count per installation, whatever header it
/// carries; another installation has its own. With it set to
/// `X-Real-IP` and the proxy trusted, the header's last entry is the
/// address: the entries before it do not split the count, and another
/// address has its own. A peer outside the trusted ranges (a step Pod)
/// counts as itself, whatever it writes.
#[tokio::test]
async fn the_address_limit_counts_the_client_ip_header_only_from_a_trusted_proxy() {
    let Some(w) = world().await else { return };
    let proxy = "10.0.0.7";
    let per_minute =
        scarab_server::plugin::frame::FRAME_STATIC_ADDRESS_INSTALLATION_REQUESTS_PER_MINUTE;

    for i in 0..per_minute {
        let a = file_from(&w.app, &w.prod, proxy, &format!("203.0.113.{}", i % 200)).await;
        assert_eq!(a.status, StatusCode::OK, "{i}");
    }
    let a = file_from(&w.app, &w.prod, proxy, "198.51.100.1").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.header("retry-after"), Some("10"));
    // The flood starves only the installation it names.
    let a = file_from(&w.app, &w.stage, proxy, "198.51.100.1").await;
    assert_eq!(a.status, StatusCode::OK);

    let app = router(
        state(&w.pg, &w.clock, &w.upstream, true).with_client_addresses(
            ClientAddresses::from_header(HeaderName::from_static("x-real-ip"), ["10.0.0.0/8"])
                .unwrap(),
        ),
    );
    for i in 0..per_minute {
        let spoofed = format!("192.0.2.{}, 203.0.113.1", i % 200);
        let a = file_from(&app, &w.prod, proxy, &spoofed).await;
        assert_eq!(a.status, StatusCode::OK, "{i}");
    }
    let a = file_from(&app, &w.prod, proxy, "192.0.2.250, 203.0.113.1").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    let a = file_from(&app, &w.prod, proxy, "203.0.113.2").await;
    assert_eq!(a.status, StatusCode::OK);

    // A peer outside 10.0.0.0/8 that writes the header counts as itself:
    // it cannot spend 203.0.113.2's count, nor escape its own by writing
    // another address. (`argocd-stage`: `argocd-prod` is near its own
    // installation limit.)
    let pod = "192.168.7.7";
    for i in 0..per_minute {
        let a = file_from(&app, &w.stage, pod, "203.0.113.2").await;
        assert_eq!(a.status, StatusCode::OK, "{i}");
    }
    let a = file_from(&app, &w.stage, pod, "198.51.100.250").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    let a = file_from(&app, &w.stage, proxy, "203.0.113.2").await;
    assert_eq!(a.status, StatusCode::OK);
    w.plugin_saw();
    w.cleanup().await;
}

/// A data call from `app` with `authorization` (none if `None`); every call
/// comes from the same address.
async fn data_with(app: &Router, installation: &str, authorization: Option<&str>) -> Answer {
    let headers: Vec<(&str, &str)> = authorization
        .map(|a| vec![("authorization", a)])
        .unwrap_or_default();
    call(
        app,
        "GET",
        &format!("/v1/plugin-frames/{installation}/api/data"),
        &headers,
        None,
    )
    .await
}

/// A data call with a live session counts against its session and
/// installation only: a flood of calls with no token, or with a token core
/// never minted, from the same address does not refuse it.
#[tokio::test]
async fn a_live_session_is_not_counted_against_its_address() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    let bearer = format!("Bearer {token}");
    let per_minute = scarab_server::plugin::frame::FRAME_DATA_ADDRESS_REQUESTS_PER_MINUTE;
    for i in 0..per_minute {
        let auth = if i % 2 == 0 {
            None
        } else {
            Some("Bearer not-a-frame-token")
        };
        let a = data_with(&w.app, &w.prod, auth).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{i}");
    }
    let a = data_with(&w.app, &w.prod, None).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.json()["code"], "plugin_frame_rate_limited");
    let a = data_with(&w.app, &w.prod, Some(bearer.as_str())).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());

    // Refused tokens spent: a session checked in the last few seconds is
    // still served, since no session is read for it.
    let refused = scarab_server::plugin::frame::FRAME_REFUSED_TOKENS_PER_ADDRESS_PER_MINUTE;
    for i in 0..refused {
        let junk = format!("Bearer {}", "A".repeat(42) + &format!("{}", i % 10));
        let a = data_with(&w.app, &w.prod, Some(junk.as_str())).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{i}");
    }
    let a = data_with(&w.app, &w.prod, Some(bearer.as_str())).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    w.plugin_saw();
    w.cleanup().await;
}

/// A session whose checks fail (its installation killed) still spends its
/// own limit: each refused call counts, and past the minute's calls it is
/// refused before its checks run.
#[tokio::test]
async fn a_session_whose_checks_fail_spends_its_own_limit() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    let bearer = w.ada.bearer();
    let a = call(
        &w.app,
        "POST",
        "/v1/orgs/acme/plugins/argocd-prod/kill",
        &[("authorization", bearer.as_str())],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let per_minute = scarab_server::plugin::frame::FRAME_SESSION_REQUESTS_PER_MINUTE;
    for i in 0..per_minute {
        assert_eq!(
            w.data(&token, "data").await.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{i}"
        );
    }
    let a = w.data(&token, "data").await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.json()["code"], "plugin_frame_rate_limited");
    assert!(w.plugin_saw().is_empty());
    w.cleanup().await;
}

/// A session that passed its checks in the last 10 minutes reserves no
/// refused token: after junk tokens from its address spend them, it is
/// still read and served once its kept checks are past their 5 seconds. A
/// token never checked is refused.
#[tokio::test]
async fn a_recently_valid_session_is_served_after_junk_spends_its_address() {
    let Some(w) = world().await else { return };
    let token = w.ada_live_token().await;
    let never_used = w
        .token_of(
            &w.ada,
            json!({ "installation_id": w.prod, "point": "run_panel" }),
        )
        .await;
    let bearer = format!("Bearer {token}");
    assert_eq!(
        data_with(&w.app, &w.prod, Some(bearer.as_str()))
            .await
            .status,
        StatusCode::OK
    );
    w.clock.advance(60_000);
    let refused = scarab_server::plugin::frame::FRAME_REFUSED_TOKENS_PER_ADDRESS_PER_MINUTE;
    for i in 0..refused {
        let junk = format!("Bearer {}", "B".repeat(42) + &format!("{}", i % 10));
        let a = data_with(&w.app, &w.prod, Some(junk.as_str())).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{i}");
    }
    let a = data_with(&w.app, &w.prod, Some(bearer.as_str())).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let never = format!("Bearer {never_used}");
    let a = data_with(&w.app, &w.prod, Some(never.as_str())).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    w.plugin_saw();
    w.cleanup().await;
}

/// Junk tokens sent at once read no more sessions than the address's
/// refused tokens: each reserves one before its read.
#[tokio::test]
async fn concurrent_junk_tokens_cannot_read_past_the_refused_budget() {
    let Some(w) = world().await else { return };
    let refused = scarab_server::plugin::frame::FRAME_REFUSED_TOKENS_PER_ADDRESS_PER_MINUTE;
    let junk: Vec<String> = (0..refused + 80)
        .map(|i| format!("Bearer {}", "C".repeat(40) + &format!("{:03}", i % 1000)))
        .collect();
    let answers =
        futures::future::join_all(junk.iter().map(|j| data_with(&w.app, &w.prod, Some(j)))).await;
    let count = |status| answers.iter().filter(|a| a.status == status).count();
    assert_eq!(count(StatusCode::UNAUTHORIZED), refused as usize);
    assert_eq!(count(StatusCode::TOO_MANY_REQUESTS), 80);
    w.cleanup().await;
}

/// Tokens of the form core mints that find no session count against their
/// address; once that count is spent, a token not checked in the last few
/// seconds is refused before its session is read.
#[tokio::test]
async fn refused_tokens_from_an_address_refuse_its_next_lookup() {
    let Some(w) = world().await else { return };
    let unused = w.ada_live_token().await;
    let refused = scarab_server::plugin::frame::FRAME_REFUSED_TOKENS_PER_ADDRESS_PER_MINUTE;
    for i in 0..refused {
        let junk = format!("Bearer {}", "A".repeat(42) + &format!("{}", i % 10));
        let a = data_with(&w.app, &w.prod, Some(junk.as_str())).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{i}");
        assert_eq!(a.json()["code"], "plugin_frame_session");
    }
    // A read would slide the session's `last_used_at` past its mint.
    w.clock.advance(1);
    let bearer = format!("Bearer {unused}");
    let a = data_with(&w.app, &w.prod, Some(bearer.as_str())).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.json()["code"], "plugin_frame_rate_limited");
    assert!(w.plugin_saw().is_empty());
    // The session was not read: it never slid, and still answers.
    let used: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plugin_frame_sessions WHERE last_used_at > created_at",
    )
    .fetch_one(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(used, 0);
    w.cleanup().await;
}
