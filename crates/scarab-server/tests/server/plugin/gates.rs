//! Plugin gates over HTTP (ADR-0076 §7): a plugin, under its PluginPrincipal
//! and a `scarab-api` token, lists the open waits of the gates that name it
//! and releases or fails them — only its own, only in its org, never a manual
//! gate, never after the wait expired, never one inlined from a yanked
//! library version.
//!
//! Real admission (compile with the org's plugin gates), real scheduler and
//! real Postgres for every store; the token verifier stands in for
//! TokenReview (a true external) and the clock is a `FakeClock`. Each test
//! gets its own database and skips cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::migrated_db;
use crate::step_up_harness::{harness_off, owner, real_sealer};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, EventPayload, RunId, Scheduler, StepId, StepStatus};
use scarab_forge::{Event, RepoRef};
use scarab_identity::Principal;
use scarab_plugin::{PluginTokenVerifier, TokenRejected, VerifiedServiceAccount};
use scarab_policy::library::{
    content_hash, LibraryStore, LibraryVersion, LibraryYank, NewInstallation, Replaces,
};
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::test_support::{argocd_fetcher, argocd_install_body};
use scarab_server::{
    broker, router, trigger_runs_from_event, AdmissionPorts, AppState, LogService,
};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeExecutor, FakeForge, InMemoryLibraries, InMemoryObjectStore,
    InMemorySessions,
};

pub(super) const CLOCK_START_MS: i64 = 1_000_000;
const REPO: &str = "ghcr.io/thulasi-ram/scarab-plugin-argocd";
const NAMESPACE: &str = "scarab-plugins";
pub(super) const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const IMAGE: &str = "ghcr.io/acme/web@sha256:abc";

const PIPELINE: &str = r#"
on: { push: {} }
steps:
  - { id: bump, image: alpine }
  - id: live
    needs: [bump]
    invoke: plugin:argocd-prod/wait-live
    with: { app: web, image: "${{ outputs.bump.image }}" }
    gate: { expires_after: 600 }
  - id: stage
    needs: [bump]
    invoke: plugin:argocd-stage/wait-live
    with: { app: web, image: x }
    gate: { expires_after: 600 }
  - { id: approve, gate: manual, needs: [bump] }
  - { id: after, image: alpine, needs: [live], env: [[REV, "${{ outputs.live.revision }}"]] }
"#;

/// Stands in for TokenReview: `tok-<id>` is installation `<id>`'s token.
struct FakeTokenReview;

#[async_trait::async_trait]
impl PluginTokenVerifier for FakeTokenReview {
    async fn verify(&self, token: &str) -> Result<VerifiedServiceAccount, TokenRejected> {
        let id = token
            .strip_prefix("tok-")
            .ok_or_else(|| TokenRejected("unknown token".into()))?;
        Ok(VerifiedServiceAccount {
            namespace: NAMESPACE.into(),
            service_account: format!("plugin-{id}"),
        })
    }
}

pub(super) fn image() -> String {
    format!("{REPO}@sha256:{}", "a".repeat(64))
}

pub(super) fn state(pg: Arc<PostgresDb>, clock: Arc<FakeClock>) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    AppState::new(pg.clone(), clock, logs)
        .with_org_environments(pg.clone())
        .with_plugins(
            pg,
            PluginPolicy {
                enabled: true,
                namespace: NAMESPACE.into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_plugin_tokens(Arc::new(FakeTokenReview))
        .with_plugin_api_tokens(Arc::new(FakeTokenReview))
        .with_library_fetcher(Arc::new(argocd_fetcher()))
}

pub(super) async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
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
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

/// Install the Argo CD plugin as `name` in `org`, from its manifest's
/// source like any plugin; its token.
async fn install(app: &axum::Router, org: &str, name: &str) -> String {
    let (status, body) = call(
        app,
        "POST",
        &format!("/v1/orgs/{org}/plugins"),
        None,
        Some(argocd_install_body(name, &image())),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    format!("tok-{}", body["id"].as_str().unwrap())
}

pub(super) fn push() -> Event {
    Event::Push {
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
    }
}

struct World {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    clock: Arc<FakeClock>,
    public: axum::Router,
    broker: axum::Router,
    run: RunId,
    prod: String,
    stage: String,
    other_org_prod: String,
}

/// Three installations (`acme/argocd-prod`, `acme/argocd-stage`, and an
/// `argocd-prod` in org `other`), and a Run of `pipeline` in `acme/web`
/// driven until its gates wait. `bump`'s result `image` is [`IMAGE`] when
/// `with_result`.
async fn world(
    pipeline: &str,
    libs: Option<Arc<InMemoryLibraries>>,
    with_result: bool,
) -> Option<World> {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let clock = Arc::new(FakeClock::new(CLOCK_START_MS));
    let mut st = state(pg.clone(), clock.clone());
    if let Some(l) = &libs {
        st = st.with_libraries(l.clone());
    }
    let public = router(st.clone());
    let broker = broker::router(st);
    let prod = install(&public, "acme", "argocd-prod").await;
    let stage = install(&public, "acme", "argocd-stage").await;
    let other_org_prod = install(&public, "other", "argocd-prod").await;

    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", pipeline)
        .with_commit("refs/heads/main", SHA);
    let mut ports = AdmissionPorts {
        secrets: None,
        plugins: Some(pg.as_ref()),
        ..Default::default()
    };
    if let Some(l) = &libs {
        ports = ports.with_libraries(l.as_ref());
    }
    let out = trigger_runs_from_event(&forge, pg.as_ref(), clock.as_ref(), ports, &push())
        .await
        .unwrap();
    assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
    let run = out.runs[0].clone();

    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    let sched = Scheduler::new(pg.as_ref(), clock.as_ref() as &dyn Clock, &exec, "sched");
    sched.tick(&run).await.unwrap();
    if with_result {
        // What bump's results sidecar would have posted.
        sqlx::query("UPDATE step_runs SET results = $2 WHERE run_id = $1 AND step_id = 'bump'")
            .bind(&run.0)
            .bind(json!({ "image": IMAGE }))
            .execute(&tdb.pool)
            .await
            .unwrap();
    }
    for _ in 0..3 {
        sched.tick(&run).await.unwrap();
    }
    Some(World {
        tdb,
        pg,
        clock,
        public,
        broker,
        run,
        prod,
        stage,
        other_org_prod,
    })
}

pub(super) async fn pending(
    app: &axum::Router,
    org: &str,
    token: &str,
    query: &str,
) -> (StatusCode, Value) {
    call(
        app,
        "GET",
        &format!("/v1/orgs/{org}/gates?pending=true&releaser=me{query}"),
        Some(token),
        None,
    )
    .await
}

pub(super) async fn release(
    app: &axum::Router,
    run: &RunId,
    step: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        &format!(
            "/v1/runs/{}/gates/{}/release",
            run.0,
            step.replace('/', "%2F")
        ),
        Some(token),
        Some(body),
    )
    .await
}

async fn status_of(db: &dyn Db, run: &RunId, step: &str) -> StepStatus {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == step)
        .unwrap()
        .status
}

/// The open wait's attempt id of `step`, from the plugin's own list.
pub(super) fn attempt_of(page: &Value, step: &str) -> String {
    page["gates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["step"] == step)
        .unwrap_or_else(|| panic!("no wait for {step}: {page}"))["attempt"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_plugin_lists_only_the_waits_that_name_it_in_its_own_org() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (status, page) = pending(&w.broker, "acme", &w.prod, "").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let gates = page["gates"].as_array().unwrap();
    assert_eq!(gates.len(), 1, "{page}");
    assert_eq!(gates[0]["step"], "live");
    assert_eq!(gates[0]["gate"], "wait-live");
    // Rendered once, at the wait, from bump's results.
    assert_eq!(gates[0]["inputs"], json!({ "app": "web", "image": IMAGE }));
    let since = gates[0]["waiting_since"].as_i64().unwrap();
    assert_eq!(gates[0]["expires_at"].as_i64().unwrap(), since + 600_000);
    assert!(page.get("next").is_none(), "{page}");

    let (_, page) = pending(&w.public, "acme", &w.stage, "").await;
    let steps: Vec<_> = page["gates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["step"].clone())
        .collect();
    assert_eq!(steps, [json!("stage")]);

    // A plugin of the same name in another org sees none of acme's, and
    // asking about acme is a 404.
    let (status, _) = pending(&w.public, "acme", &w.other_org_prod, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, page) = pending(&w.public, "other", &w.other_org_prod, "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["gates"], json!([]));

    // Only the caller's open waits are listed.
    for q in [
        "/v1/orgs/acme/gates?releaser=me",
        "/v1/orgs/acme/gates?pending=true",
    ] {
        let (status, _) = call(&w.public, "GET", q, Some(&w.prod), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
    }
    // No token, or a token that proves nothing.
    let (status, _) = call(
        &w.public,
        "GET",
        "/v1/orgs/acme/gates?pending=true&releaser=me",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = pending(&w.public, "acme", "not-a-token", "").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn a_plugin_releases_its_own_gate_with_typed_outputs() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    let attempt = attempt_of(&page, "live");

    // An answer to another wait is dropped.
    let (status, _) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": "a9", "passed": true, "outputs": { "revision": "abc" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Outputs are what the gate declares, of their types.
    for outputs in [
        json!({}),
        json!({ "revision": 7 }),
        json!({ "revision": "a", "x": 1 }),
    ] {
        let (status, body) = release(
            &w.broker,
            &w.run,
            "live",
            &w.prod,
            json!({ "attempt": attempt, "passed": true, "outputs": outputs }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{outputs}: {body}");
    }
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Pending
    );

    let (status, body) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "abc123" } }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Succeeded
    );
    // The outputs are the gate's results, read downstream.
    let results =
        w.pg.step_results(&w.run, &StepId("live".into()))
            .await
            .unwrap();
    assert_eq!(results.get("revision"), Some(&json!("abc123")));
    // Journalled by the plugin.
    let by =
        w.pg.events(&w.run)
            .await
            .unwrap()
            .into_iter()
            .find_map(|e| match e.kind {
                EventPayload::GateResolved { step, by, .. } if step.0 == "live" => by,
                _ => None,
            });
    assert_eq!(by.as_deref(), Some("plugin:argocd-prod"));
    // Exactly once.
    let (status, _) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "x" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    assert_eq!(page["gates"], json!([]));
    // The Run page's view of the gate: who released it, its expiry, the
    // inputs rendered when it was reached, and its typed output's value.
    let (status, run) = call(
        &w.public,
        "GET",
        &format!("/v1/runs/{}", w.run.0),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    let live = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "live")
        .cloned()
        .unwrap();
    let g = &live["plugin_gate"];
    assert_eq!(g["releaser"], "plugin:argocd-prod");
    assert_eq!(g["gate"], "wait-live");
    assert_eq!(g["plugin_state"], "enabled");
    assert_eq!(g["expires_after"], 600);
    assert_eq!(
        g["expires_at"].as_i64().unwrap() - g["waiting_since"].as_i64().unwrap(),
        600_000
    );
    assert_eq!(g["inputs"]["app"], "web");
    assert_eq!(
        g["outputs"],
        json!([{ "name": "revision", "type": "string", "value": "abc123" }])
    );
    assert_eq!(live["origin"][0]["kind"], "plugin");

    // The Step that needs the gate runs, with the released revision in its
    // env. The scheduler keeps world()'s name, which holds the Run's lease.
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    let sched = Scheduler::new(
        w.pg.as_ref(),
        w.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..4 {
        sched.tick(&w.run).await.unwrap();
    }
    let after =
        w.pg.steps_of_run(&w.run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step.0 == "after")
            .unwrap();
    assert_eq!(after.status, StepStatus::Succeeded);
    let spec = exec
        .launched_spec(&FakeExecutor::handle_for(&after))
        .expect("after was launched");
    assert!(
        spec.env
            .contains(&("REV".to_string(), "abc123".to_string())),
        "{:?}",
        spec.env
    );
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn a_plugin_fails_its_gate_only_with_a_reason() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    let attempt = attempt_of(&page, "live");
    let (status, _) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": attempt, "passed": false }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": attempt, "passed": false, "reason": "sync failed: hook migrate failed" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Failed
    );
    let attempts =
        w.pg.attempts_of_step(&w.run, &StepId("live".into()))
            .await
            .unwrap();
    assert_eq!(
        attempts.last().unwrap().failure_detail.as_deref(),
        Some("rejected by plugin:argocd-prod: sync failed: hook migrate failed")
    );
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn a_plugin_cannot_release_a_manual_gate_another_installation_s_or_another_org_s() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (_, page) = pending(&w.broker, "acme", &w.stage, "").await;
    let stage_attempt = attempt_of(&page, "stage");
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    let live_attempt = attempt_of(&page, "live");
    let pass = |attempt: &str| json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "r" } });

    // Another installation's gate, in the same org.
    let (status, _) = release(&w.broker, &w.run, "stage", &w.prod, pass(&stage_attempt)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A manual gate: the same answer as no gate.
    let (status, _) = release(&w.broker, &w.run, "approve", &w.prod, pass("a1")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The same installation name in another org.
    let (status, _) = release(
        &w.public,
        &w.run,
        "live",
        &w.other_org_prod,
        pass(&live_attempt),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for step in ["stage", "approve", "live"] {
        assert_eq!(
            status_of(w.pg.as_ref(), &w.run, step).await,
            StepStatus::Pending,
            "{step}"
        );
    }

    // Nor is a plugin's token anyone's session: with login on, approving
    // the manual gate with it is a 401.
    let auth = Arc::new(FakeAuthenticator::new().with_credential(
        "ada-code",
        Principal {
            subject: "ada".into(),
            handle: String::new(),
            display_name: None,
            roles: vec![],
        },
    ));
    let st =
        state(w.pg.clone(), w.clock.clone()).with_auth(auth, Arc::new(InMemorySessions::new()));
    let (status, _) = call(
        &router(st),
        "POST",
        &format!("/v1/runs/{}/gates/approve/approve", w.run.0),
        Some(&w.prod),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "approve").await,
        StepStatus::Pending
    );
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn an_expired_wait_cannot_be_released() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    let attempt = attempt_of(&page, "live");
    w.clock.advance(600_000);
    let (status, body) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "r" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("expired"), "{body}");
    assert_ne!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Succeeded
    );
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn a_killed_installation_lists_and_resolves_nothing() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (status, _) = call(
        &w.public,
        "POST",
        "/v1/orgs/acme/plugins/argocd-prod/kill",
        None,
        Some(json!({})),
    )
    .await;
    assert!(status.is_success(), "{status}");
    let (status, _) = pending(&w.broker, "acme", &w.prod, "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // The Run page says the gate's plugin is killed.
    let (_, run) = call(
        &w.public,
        "GET",
        &format!("/v1/runs/{}", w.run.0),
        None,
        None,
    )
    .await;
    let live = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "live")
        .cloned()
        .unwrap();
    assert_eq!(live["plugin_gate"]["plugin_state"], "killed", "{live}");
    assert!(live["plugin_gate"]["killed_by"].is_string(), "{live}");
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn inputs_that_do_not_render_fail_the_gate_with_the_reason() {
    // bump wrote no `image` result.
    let Some(w) = world(PIPELINE, None, false).await else {
        return;
    };
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Failed
    );
    let attempts =
        w.pg.attempts_of_step(&w.run, &StepId("live".into()))
            .await
            .unwrap();
    let detail = attempts
        .last()
        .unwrap()
        .failure_detail
        .clone()
        .unwrap_or_default();
    assert!(detail.contains("its inputs do not render"), "{detail}");
    // A gate with no rendered inputs is never listed.
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    assert_eq!(page["gates"], json!([]));
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn the_pending_gates_query_pages_by_a_cursor() {
    let pipeline = r#"
on: { push: {} }
steps:
  - id: live
    invoke: plugin:argocd-prod/wait-live
    matrix: { dimensions: { app: [a, b, c, d, e] } }
    with: { app: "${{ matrix.app }}", image: x }
    gate: { expires_after: 600 }
"#;
    let Some(w) = world(pipeline, None, false).await else {
        return;
    };
    let mut seen = Vec::new();
    let mut after = String::new();
    let mut pages = 0;
    loop {
        let (status, page) = pending(&w.broker, "acme", &w.prod, &format!("&limit=2{after}")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        pages += 1;
        for g in page["gates"].as_array().unwrap() {
            seen.push(g["inputs"]["app"].as_str().unwrap().to_string());
        }
        match page.get("next").and_then(|n| n.as_str()) {
            Some(next) => after = format!("&after={next}"),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, ["a", "b", "c", "d", "e"]);
    let (status, _) = pending(&w.broker, "acme", &w.prod, "&after=not-a-cursor").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    w.tdb.cleanup().await;
}

const GATED_LIB: &str = "kind: library\nsteps:\n  - id: live\n    invoke: plugin:argocd-prod/wait-live\n    with: { app: web, image: x }\n    gate: { expires_after: 600 }\n";

#[tokio::test]
async fn a_gate_from_a_yanked_library_version_does_not_release() {
    let libs = Arc::new(InMemoryLibraries::new());
    libs.put_version(&LibraryVersion {
        repository_id: None,
        org: "acme".into(),
        content_hash: content_hash(GATED_LIB),
        content: GATED_LIB.into(),
        source: format!("github.com/acme/libs//deploy.yaml@{}", "1".repeat(40)),
        name: "acme/deploy".into(),
        fetched_by: "amy".into(),
        fetched_at: 1,
        requested_ref: None,
        resolved_commit: String::new(),
    })
    .await
    .unwrap();
    libs.install(
        &NewInstallation {
            org: "acme".into(),
            name: "acme/deploy".into(),
            content_hash: content_hash(GATED_LIB),
            installed_by: "amy".into(),
            installed_at: 1,
            step_up_ref: None,
            requested_ref: None,
            resolved_commit: String::new(),
        },
        &Replaces::Nothing,
    )
    .await
    .unwrap();
    let pipeline = "on: { push: {} }\nsteps: [{ id: ship, invoke: lib:acme/deploy }]\n";
    let Some(w) = world(pipeline, Some(libs.clone()), false).await else {
        return;
    };
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    let attempt = attempt_of(&page, "ship/live");
    libs.yank(
        &LibraryYank {
            org: "acme".into(),
            content_hash: content_hash(GATED_LIB),
            reason: "pins a broken wait".into(),
            yanked_by: "amy".into(),
            yanked_at: 2,
        },
        None,
    )
    .await
    .unwrap();
    let (status, body) = release(
        &w.broker,
        &w.run,
        "ship/live",
        &w.prod,
        json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "r" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("pins a broken wait"), "{body}");
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "ship/live").await,
        StepStatus::Pending
    );
    w.tdb.cleanup().await;
}

#[tokio::test]
async fn a_person_can_reject_a_plugin_gate_but_not_pass_it() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    // No approval passes it: the approve route takes manual gates only.
    let (status, _) = call(
        &w.public,
        "POST",
        &format!("/v1/runs/{}/gates/live/approve", w.run.0),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Pending
    );
    // A writer may fail it sooner, with a reason.
    let (status, body) = call(
        &w.public,
        "POST",
        &format!("/v1/runs/{}/gates/live/reject", w.run.0),
        None,
        Some(
            crate::common::reject_body(w.pg.as_ref(), &w.run, "live", "rolled back by hand").await,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Failed
    );
    w.tdb.cleanup().await;
}

async fn note(
    app: &axum::Router,
    run: &RunId,
    step: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        &format!("/v1/runs/{}/gates/{}/note", run.0, step.replace('/', "%2F")),
        Some(token),
        Some(body),
    )
    .await
}

/// The step `step` of `GET /v1/runs/{id}`.
async fn run_step(w: &World, step: &str) -> Value {
    let (status, run) = call(
        &w.public,
        "GET",
        &format!("/v1/runs/{}", w.run.0),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == step)
        .unwrap_or_else(|| panic!("no step {step}: {run}"))
        .clone()
}

/// git-bug 9f76ee1: a plugin says why its gate still waits, and the Run
/// page shows the latest note. Only on its own open wait; a note never
/// moves the gate, and it goes once the wait is answered.
#[tokio::test]
async fn a_plugin_notes_why_its_own_gate_waits_and_the_run_shows_it() {
    let Some(w) = world(PIPELINE, None, true).await else {
        return;
    };
    let (_, page) = pending(&w.broker, "acme", &w.prod, "").await;
    let live = attempt_of(&page, "live");
    let (_, page) = pending(&w.broker, "acme", &w.stage, "").await;
    let stage = attempt_of(&page, "stage");

    let (status, body) = note(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": live, "note": "awaiting auto-sync" }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, _) = note(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": live, "note": "  synced and healthy, but renders web:1.0  " }),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let step = run_step(&w, "live").await;
    assert_eq!(
        step["gate_note"]["note"], "synced and healthy, but renders web:1.0",
        "the latest note, trimmed: {step}"
    );
    assert_eq!(step["gate_note"]["at"], CLOCK_START_MS);
    assert!(run_step(&w, "stage").await.get("gate_note").is_none());
    assert_eq!(
        status_of(w.pg.as_ref(), &w.run, "live").await,
        StepStatus::Pending,
        "a note never moves the gate"
    );

    // Not the caller's gate: another installation's, a manual gate, another
    // org's installation of the same name. The same 404 as no gate.
    for (step, token, attempt) in [
        ("stage", &w.prod, stage.as_str()),
        ("approve", &w.prod, "a1"),
        ("live", &w.other_org_prod, live.as_str()),
    ] {
        let (status, _) = note(
            &w.broker,
            &w.run,
            step,
            token,
            json!({ "attempt": attempt, "note": "x" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{step}");
    }
    // Another wait: 409. A note out of bounds or a field it does not know:
    // 400. No token: 401.
    let (status, _) = note(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": "a9", "note": "x" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    for body in [
        json!({ "attempt": live, "note": "  " }),
        json!({ "attempt": live, "note": "x".repeat(1025) }),
        json!({ "attempt": live, "note": "a\u{0}b" }),
        // Refused before the handler, to which it is only another wait (409).
        json!({ "attempt": "a\u{0}", "note": "x" }),
        json!({ "attempt": live, "note": "x", "passed": true }),
    ] {
        let (status, _) = note(&w.broker, &w.run, "live", &w.prod, body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let (status, _) = call(
        &w.broker,
        "POST",
        &format!("/v1/runs/{}/gates/live/note", w.run.0),
        None,
        Some(json!({ "attempt": live, "note": "x" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Only the broker listener serves it.
    let (status, _) = note(
        &w.public,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": live, "note": "x" }),
    )
    .await;
    assert!(status.is_client_error() && status != StatusCode::NO_CONTENT);
    assert_eq!(
        run_step(&w, "live").await["gate_note"]["note"],
        "synced and healthy, but renders web:1.0"
    );

    // Answered: the note is gone from the Run, and no new one is taken.
    let (status, body) = release(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": live, "passed": true, "outputs": { "revision": "abc" } }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(run_step(&w, "live").await.get("gate_note").is_none());
    let (status, _) = note(
        &w.broker,
        &w.run,
        "live",
        &w.prod,
        json!({ "attempt": live, "note": "late" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    w.tdb.cleanup().await;
}

/// A plugin gate's `with:` reads a file input as its declared path, as the
/// Step that renders it would: the gate's inputs are rendered from the
/// Run's text view, never from the stored `{filename, size, sha256}`.
///
/// The Run is started by a push with `notes` as a string input (a Pipeline
/// with a file input cannot start on a push), then its stored IR and params
/// are made what a dispatch of a file input leaves: `notes` a `type: file`
/// input, pinned, with its root recorded.
/// Kills: gate inputs rendered from the stored object.
#[tokio::test]
async fn a_gates_inputs_read_a_file_input_as_its_path() {
    const FILE_PIPELINE: &str = r#"
on: { push: {} }
interface:
  inputs:
    - { name: notes, type: string, required: false, default: x }
steps:
  - { id: bump, image: alpine }
  - id: live
    needs: [bump]
    invoke: plugin:argocd-prod/wait-live
    with: { app: "${{ inputs.notes }}", image: x }
    gate: { expires_after: 600 }
"#;
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let clock = Arc::new(FakeClock::new(CLOCK_START_MS));
    let st = state(pg.clone(), clock.clone());
    let public = router(st.clone());
    let broker = broker::router(st);
    let prod = install(&public, "acme", "argocd-prod").await;

    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", FILE_PIPELINE)
        .with_commit("refs/heads/main", SHA);
    let ports = AdmissionPorts {
        secrets: None,
        plugins: Some(pg.as_ref()),
        ..Default::default()
    };
    let out = trigger_runs_from_event(&forge, pg.as_ref(), clock.as_ref(), ports, &push())
        .await
        .unwrap();
    assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
    let run = out.runs[0].clone();

    // What a dispatch of a file input stores.
    let mut ir = pg.run_ir(&run).await.unwrap().expect("the Run's IR");
    ir["interface"]["inputs"] =
        json!([{ "name": "notes", "type": "file", "path": "notes/release.md" }]);
    pg.store_run_ir(&run, &ir).await.unwrap();
    pg.set_run_params(
        &run,
        &std::collections::BTreeMap::from([(
            "notes".to_string(),
            json!({ "filename": "x.md", "size": 5, "sha256": "ab".repeat(32) }),
        )]),
    )
    .await
    .unwrap();
    pg.insert_run_file_roots(
        &run,
        &[scarab_engine::ports::RunFileRoot {
            param: "notes".into(),
            path: "notes/release.md".into(),
            root: "cd".repeat(32),
            upload_id: None,
            from_run: None,
        }],
        scarab_engine::Timestamp(CLOCK_START_MS),
    )
    .await
    .unwrap();

    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    let sched = Scheduler::new(pg.as_ref(), clock.as_ref() as &dyn Clock, &exec, "sched");
    for _ in 0..4 {
        sched.tick(&run).await.unwrap();
    }
    let (status, page) = pending(&broker, "acme", &prod, "").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let gates = page["gates"].as_array().unwrap();
    assert_eq!(gates.len(), 1, "{page}");
    assert_eq!(gates[0]["inputs"]["app"], "notes/release.md", "{page}");
    tdb.cleanup().await;
}

/// A person's secret input, given to a plugin's gate. Kills: a value stored
/// with the wait, or in what people read of the Run; a plugin that gets the
/// name of the input in place of its value, or a number without its zeros;
/// a gate that waits with no word of why the plugin does not get it.
#[tokio::test]
async fn a_plugin_gets_a_secret_input_and_people_see_its_name() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();

    let mut manifest: Value =
        serde_json::from_str(scarab_server::test_support::ARGOCD_MANIFEST).unwrap();
    let inputs = manifest["gates"]["wait-live"]["interface"]["inputs"].as_array_mut();
    inputs.unwrap().extend([
        json!({ "name": "token", "type": "string", "secret": true }),
        json!({ "name": "pin", "type": "number", "secret": true }),
    ]);
    let manifest = manifest.to_string();
    let source = scarab_server::test_support::ARGOCD_MANIFEST_SOURCE;
    let fetcher = Arc::new(scarab_server::test_support::StaticFetcher::new());
    fetcher.serve(source, &manifest);

    let value = "tr0ub4dor-horse-battery-a1b2";
    let pipeline = r#"
on: { manual: {} }
interface:
  inputs:
    - { name: pw, secret: true }
    - { name: n, type: number, secret: true }
steps:
  - id: live
    invoke: plugin:argocd-prod/wait-live
    with: { app: web, image: x, token: "${{ inputs.pw }}", pin: "${{ inputs.n }}" }
    gate: { expires_after: 600 }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/hook.yaml", pipeline)
        .with_commit("refs/heads/main", SHA);
    let registry = crate::runs::uploads::registry().await;
    let (h, st) = harness_off(|st| {
        st.with_forge_connections(registry)
            .with_forge(Arc::new(forge))
            .with_sealer(real_sealer())
            .with_plugins(
                pg,
                PluginPolicy {
                    enabled: true,
                    namespace: NAMESPACE.into(),
                    dev_allow_tag: false,
                    trusted_publishers: Vec::new(),
                },
            )
            .with_plugin_tokens(Arc::new(FakeTokenReview))
            .with_plugin_api_tokens(Arc::new(FakeTokenReview))
            .with_library_fetcher(fetcher.clone())
    });
    let s = h.browser_session(owner("amy")).await;
    let old = source.replace("0a90", "0a91");
    fetcher.serve(
        &old,
        &manifest.replace(r#""secret":true,"type":"string""#, r#""type":"secret""#),
    );
    let fetch = Some(json!({ "source": old }));
    let (status, b) = h
        .cookie("POST", "/v1/orgs/acme/plugin-fetch", fetch, &s)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("which is now `type: string"), "{b}");

    let install = json!({
        "name": "argocd-prod",
        "image": image(),
        "source": source,
        "manifest_sha256": scarab_server::test_support::manifest_sha256(&manifest),
    });
    let (status, b) = h
        .cookie("POST", "/v1/orgs/acme/plugins", Some(install), &s)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
    let token = format!("tok-{}", b["id"].as_str().unwrap());

    let sent = json!({
        "ref": "refs/heads/main",
        "pipeline": "hook",
        "params": { "pw": { "secret": value }, "n": { "secret": "0042" } },
    });
    let (status, b) = h
        .cookie("POST", "/v1/repos/acme/web/dispatch", Some(sent), &s)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{b}");
    let run = RunId(b["id"].as_str().unwrap().to_string());
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&*h.db as &dyn Db, &*h.clock as &dyn Clock, &exec, "sched");
    for _ in 0..3 {
        sched.tick(&run).await.unwrap();
    }

    let (status, page) = pending(&h.app, "acme", &token, "").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(
        page["gates"][0]["inputs"],
        json!({ "app": "web", "image": "x", "token": value, "pin": "0042" }),
    );
    let (status, detail) = h
        .cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
        .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let kept = format!("{detail} {:?}", h.db.events(&run).await.unwrap());
    assert!(!kept.contains(value), "{kept}");
    let origin = format!("/v1/runs/{}/steps/live/origin", run.0);
    let (_, origin) = h.cookie("GET", &origin, None, &s).await;
    assert!(!origin.to_string().contains(value), "{origin}");
    let gate = detail["steps"].as_array().unwrap().iter();
    let gate = gate.map(|s| &s["plugin_gate"]).find(|g| g.is_object());
    assert_eq!(
        gate.expect("the gate is on the Run")["inputs"]["token"],
        json!({ "secret_input": "pw" }),
        "{detail}"
    );

    // A replica without the key lists no gate, and the Run says why.
    let other = scarab_secrets_postgres::MasterKeySet::new(vec![[8u8; 32]]).unwrap();
    let other = scarab_secrets_postgres::KeySealer::new(other);
    let (status, page) = pending(
        &router(st.clone().with_sealer(Arc::new(other))),
        "acme",
        &token,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["gates"], json!([]));
    let (_, detail) = h
        .cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
        .await;
    let note = "Scarab cannot give the plugin its inputs";
    assert!(detail.to_string().contains(note), "{detail}");

    // Once a replica with the key answers, the Run no longer says so.
    let (_, page) = pending(&router(st), "acme", &token, "").await;
    assert_eq!(page["gates"][0]["inputs"]["token"], value, "{page}");
    let (_, detail) = h
        .cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
        .await;
    assert!(!detail.to_string().contains(note), "{detail}");
}
