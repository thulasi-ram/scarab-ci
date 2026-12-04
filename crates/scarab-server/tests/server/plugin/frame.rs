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
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::{fresh_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::{Clock, RunId, Scheduler};
use scarab_forge::{Event, RepoRef};
use scarab_identity::{Binding, BindingOrigin, Principal, RbacStore, Role, Scope};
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

/// The Argo CD fixture manifest with `contribute_ui` and a page at each
/// place.
fn ui_manifest() -> String {
    let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    m["capabilities"]
        .as_array_mut()
        .unwrap()
        .push(json!("contribute_ui"));
    m["ui"] = json!([
        { "point": "step_panel", "entry": "step.html", "height": 300 },
        { "point": "run_panel", "entry": "run.html", "height": 120 }
    ]);
    m.to_string()
}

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

fn state(pg: &Arc<PostgresDb>, clock: &Arc<FakeClock>, upstream: &str) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let fetcher = StaticFetcher::new();
    fetcher.serve(ARGOCD_MANIFEST_SOURCE, &ui_manifest());
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("ada-code", principal("ada", vec![Role::Owner]))
            .with_credential("eve-code", principal("eve", vec![])),
    );
    AppState::new(pg.clone(), clock.clone(), logs)
        .with_auth(auth, Arc::new(InMemorySessions::new()))
        .with_org_environments(pg.clone())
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
    run: RunId,
    ada: Login,
    /// `argocd-prod` in `acme`, which releases `live`.
    prod: String,
    /// `argocd-prod` in org `other`.
    other_org_prod: String,
}

impl World {
    /// Drive the Run until its gates wait, with `bump`'s result `image`.
    async fn reach_the_gates(&self) {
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
            .bind(json!({ "image": IMAGE }))
            .execute(&self.tdb.pool)
            .await
            .unwrap();
        for _ in 0..3 {
            sched.tick(&self.run).await.unwrap();
        }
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
        let cookie = self.ada.cookie();
        let headers: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let a = self
            .mint(
                &headers,
                json!({ "installation_id": self.prod, "point": "step_panel", "step": "live" }),
            )
            .await;
        assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
        a.json()["token"].as_str().unwrap().to_string()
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

    let app = router(state(&pg, &clock, &upstream));
    let ada = login(&app, "ada-code").await;
    let prod = install(&app, &ada, "acme", "argocd-prod").await;
    install(&app, &ada, "acme", "argocd-stage").await;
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
        run: out.runs[0].clone(),
        ada,
        prod,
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
    assert_eq!(v["link_origins"], json!([]));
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
    assert!(ctx["attempt"].is_string());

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

    let a = call(&w.app, "GET", &page, &[("sec-fetch-dest", "iframe")], None).await;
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
    assert!(w.plugin_saw().iter().all(|(p, _)| !p.contains("..")));

    // A refusal the frame can read: no such installation, or no id at all.
    for uri in [
        "/v1/plugin-frames/ffffffffff/step.html",
        "/v1/plugin-frames/not-an-id/step.html",
    ] {
        let a = call(&w.app, "GET", uri, &[], None).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(a.header("access-control-allow-origin"), Some("*"), "{uri}");
    }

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

/// A kill answers 503 to every frame request; a logout, an idle session
/// and an uninstall end the data calls.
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
    assert_eq!(
        w.data(&token, "data").await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let a = call(
        &w.app,
        "GET",
        &format!("/v1/plugin-frames/{}/step.html", w.prod),
        &[],
        None,
    )
    .await;
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE);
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
