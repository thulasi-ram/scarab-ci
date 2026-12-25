//! A request that starts a Run, sent again with its `Idempotency-Key`
//! (git-bug 5a02e90): `POST /v1/repos/{org}/{repo}/dispatch` and `POST
//! /v1/runs` through the real router and guard, over the in-memory stores and
//! a fake forge. Two requests at once are one request run inside the other,
//! at a named point of its Run's creation. The tests at the end are about the
//! index and the decision's transaction, so they need Postgres.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_engine::{
    Clock, Db, EventPayload, RunId, RunStatus, Scheduler, UNFINISHED_CREATION_BOUND_MS,
};
use scarab_identity::{ApiTokenStore, PrincipalToken, PrincipalTokenKind, Role, Scope};
use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_server::{drain_request_tasks, router, AppState, LogService};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, InMemoryObjectStore, InMemoryPolicies, SeedRoles,
};

use crate::step_up_harness::*;

const KEY: &str = "release-1.4";
const URI: &str = "/v1/repos/acme/web/dispatch";
const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const CI: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: replicas, type: number, required: false, default: 2 }\nsteps: [{ id: build, image: busybox }]\n";

fn forge() -> FakeForge {
    FakeForge::new()
        .with_file(".scarab/ci.yaml", CI)
        .with_commit("refs/heads/main", SHA)
}

struct World {
    h: Harness,
    forge: Arc<FakeForge>,
    /// Shares the running tasks of the state `h` serves.
    state: AppState,
}

/// wes and val are Members of `acme`.
async fn world() -> World {
    world_with(|st| st).await
}

/// [`world`], its state adjusted by `extra`.
async fn world_with(extra: impl FnOnce(AppState) -> AppState) -> World {
    let forge = Arc::new(forge());
    let served = forge.clone();
    let mut kept = None;
    let h = harness_with(|st| {
        let st = extra(st.with_forge(served));
        kept = Some(st.clone());
        st
    });
    for who in ["wes", "val"] {
        h.grant(who, Scope::Org("acme".into()), Role::Member).await;
    }
    World {
        h,
        forge,
        state: kept.expect("the harness made its state"),
    }
}

/// An org Policy that denies nothing: a decision is recorded with each Run.
fn policy() -> NewPolicy {
    let body = json!({
        "name": "no-steps",
        "checkpoint": "run.create",
        "mode": "enforce",
        "rules": [{ "when": "size(steps) == 0", "effect": "deny", "message": "no steps" }]
    });
    NewPolicy {
        id: "pol-1".into(),
        scope: PolicyScope::Org { org: "acme".into() },
        body: Policy::from_json(body).expect("a valid Policy"),
        author: "amy".into(),
        reason: "test".into(),
        at: 1,
        source: None,
        step_up_ref: None,
    }
}

fn body() -> Value {
    json!({ "ref": "refs/heads/main", "pipeline": "ci" })
}

/// `body` with `field` set to `value`.
fn with(mut body: Value, field: &str, value: Value) -> Value {
    body[field] = value;
    body
}

/// `POST uri` of `s` with `KEY`.
fn keyed(uri: &str, body: &Value, s: &Sess) -> Request<Body> {
    with_key(cookie_req("POST", uri, Some(body.clone()), s))
}

fn with_key(mut req: Request<Body>) -> Request<Body> {
    req.headers_mut()
        .insert("idempotency-key", HeaderValue::from_static(KEY));
    req
}

async fn answer(app: &axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, body)
}

fn id(body: &Value) -> RunId {
    RunId(
        body["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no id: {body}"))
            .into(),
    )
}

impl World {
    async fn start(&self, body: &Value, s: &Sess) -> (StatusCode, Value) {
        self.h.send(keyed(URI, body, s)).await
    }

    async fn runs(&self) -> usize {
        self.h.db.list_runs(100).await.unwrap().len()
    }
}

/// The repeat is answered with the Run and its status now, a failed one
/// included, while the forge is down. Kills: a second Run for the same
/// request; a repeat that asks the forge first; a request read as another one
/// because it spells out a default or the Project's name in another case; a
/// new field in the 201.
#[tokio::test]
async fn the_same_request_with_its_key_starts_one_run() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;

    let (st, first) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{first}");
    let run = id(&first);
    assert_eq!(first, json!({ "id": run.0, "status": "pending" }));

    w.forge.set_read_error(Some("the forge is down"));
    let (st, b) = w.h.cookie("POST", URI, Some(body()), &s).await;
    assert_ne!(st, StatusCode::CREATED, "the forge is down: {b}");

    let repeat = |status: &str| {
        json!({
            "id": run.0,
            "status": status,
            "created_at": T0,
            "already_started": true,
        })
    };
    let spelled_out = with(with(body(), "kind", json!("manual")), "params", json!({}));
    for (uri, body) in [
        (URI, body()),
        (URI, spelled_out),
        ("/v1/repos/acme/Web/dispatch", body()),
    ] {
        assert_eq!(
            w.h.send(keyed(uri, &body, &s)).await,
            (StatusCode::OK, repeat("pending"))
        );
    }

    for (from, to) in [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Failed),
    ] {
        w.h.db.record_transition(&run, from, to).await.unwrap();
    }
    assert_eq!(
        w.start(&body(), &s).await,
        (StatusCode::OK, repeat("failed"))
    );
    assert_eq!(w.runs().await, 1);
}

/// Kills: a field left out of the request's digest, so another request is
/// answered with a Run it did not ask for; an answer that repeats the key.
#[tokio::test]
async fn another_request_with_a_used_key_is_refused_and_names_the_run() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let (_, first) = w.start(&body(), &s).await;
    let run = id(&first);

    for (field, value) in [
        ("ref", json!("refs/heads/next")),
        ("pipeline", json!("ci.yaml")),
        ("sha", json!(SHA)),
        ("params", json!({ "replicas": 3 })),
        ("kind", json!("api")),
        ("reason", json!("again")),
    ] {
        let (st, b) = w.start(&with(body(), field, value), &s).await;
        assert_eq!(st, StatusCode::CONFLICT, "{field}: {b}");
        assert_eq!(b["code"], "idempotency_key_reused", "{field}: {b}");
        assert_eq!(b["run"], run.0, "{field}: {b}");
        assert!(!b.to_string().contains(KEY), "{b}");
    }
    assert_eq!(w.runs().await, 1);
}

/// Kills: a key shared by two people, two Projects or two routes, which
/// answers one with the other's Run; a token of the same person taken for
/// another caller; a Run's status told to a token that may not read Runs.
#[tokio::test]
async fn a_key_is_its_callers_its_projects_and_its_routes() {
    let w = world().await;
    let wes = w.h.browser_session(scoped("wes")).await;
    let val = w.h.browser_session(scoped("val")).await;
    let amy = w.h.browser_session(owner("amy")).await;
    let inline = json!({
        "pipeline": { "ir_version": 2, "steps": [{ "id": "a", "image": "busybox" }] }
    });

    let mut started = Vec::new();
    for (uri, body, who) in [
        (URI, body(), &wes),
        (URI, body(), &val),
        ("/v1/repos/acme/api/dispatch", body(), &wes),
        (URI, body(), &amy),
        ("/v1/runs", inline, &amy),
    ] {
        let (st, b) = w.h.send(keyed(uri, &body, who)).await;
        assert_eq!(st, StatusCode::CREATED, "{uri}: {b}");
        started.push(id(&b));
    }
    assert_eq!(w.runs().await, 5);

    let plaintext = "scarab_pat_t1_0123456789abcdef0123456789abcdef";
    let now = w.h.now().await;
    let token = PrincipalToken {
        id: "t1".into(),
        name: "ci".into(),
        owner_subject: "wes".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Member,
        expires_at: now + 60_000,
        created_by: "wes".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: Some(vec!["repo.dispatch".into()]),
        audience: None,
        oauth_client: None,
    };
    w.h.tokens
        .put(&token, &token.stored_hash(plaintext))
        .await
        .unwrap();
    let req = Request::builder()
        .method("POST")
        .uri(URI)
        .header("authorization", format!("Bearer {plaintext}"))
        .header("content-type", "application/json")
        .body(Body::from(body().to_string()))
        .unwrap();
    assert_eq!(
        w.h.send(with_key(req)).await,
        (
            StatusCode::OK,
            json!({ "id": started[0].0, "already_started": true })
        )
    );
}

/// Kills: a request with no key treated as one with an empty key, so the
/// second of two starts answers with the first.
#[tokio::test]
async fn requests_with_no_key_start_a_run_each() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    for _ in 0..2 {
        let (st, b) = w.h.cookie("POST", URI, Some(body()), &s).await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
    }
    assert_eq!(w.runs().await, 2);
}

/// Kills: a malformed key ignored, so the client believes a resend is safe.
#[tokio::test]
async fn a_malformed_key_is_a_400_and_starts_nothing() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let too_long = "k".repeat(129);
    for keys in [
        vec![""],
        vec!["release 1.4"],
        vec!["tab\t"],
        vec!["caf\u{e9}"],
        vec![too_long.as_str()],
        vec!["a", "a"],
    ] {
        let mut req = cookie_req("POST", URI, Some(body()), &s);
        for key in &keys {
            let value = HeaderValue::from_bytes(key.as_bytes()).unwrap();
            req.headers_mut().append("idempotency-key", value);
        }
        let (st, b) = w.h.send(req).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{keys:?}: {b}");
    }
    assert_eq!(w.runs().await, 0);

    let mut req = cookie_req("POST", URI, Some(body()), &s);
    let longest = HeaderValue::from_str(&"k".repeat(128)).unwrap();
    req.headers_mut().insert("idempotency-key", longest);
    let (st, b) = w.h.send(req).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
}

/// Kills: a key used up by a request that started nothing.
#[tokio::test]
async fn a_refused_request_leaves_its_key_free() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let late = with(body(), "pipeline", json!("late"));
    let (st, b) = w.start(&late, &s).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{b}");
    w.forge.put_file(".scarab/late.yaml", CI);
    let (st, b) = w.start(&late, &s).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
}

/// Kills: a key looked up before the caller is authorized.
#[tokio::test]
async fn a_caller_who_may_no_longer_dispatch_is_not_told_of_the_run() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let (_, first) = w.start(&body(), &s).await;
    w.h.rbac_store
        .revoke("wes", &Scope::Org("acme".into()))
        .await
        .unwrap();
    let (st, b) = w.start(&body(), &s).await;
    assert!(
        matches!(st, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "{st}: {b}"
    );
    assert!(!b.to_string().contains(&id(&first).0), "{b}");
}

/// The answer of a request [`World::arm`] ran inside another one.
type Inner = Arc<Mutex<Option<(StatusCode, HeaderMap, Value)>>>;

impl World {
    /// Run the same keyed dispatch of `s` at the start of the next call of
    /// `method`, after `before`.
    fn arm(
        &self,
        method: &'static str,
        s: &Sess,
        before: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Inner {
        let (app, req) = (self.h.app.clone(), keyed(URI, &body(), s));
        let inner = Inner::default();
        let slot = inner.clone();
        self.h.db.interleave_before_next(
            method,
            Box::new(move || {
                Box::pin(async move {
                    before.await;
                    let answered = answer(&app, req).await;
                    *slot.lock().unwrap() = Some(answered);
                })
            }),
        );
        inner
    }
}

fn taken(inner: &Inner) -> (StatusCode, HeaderMap, Value) {
    inner
        .lock()
        .unwrap()
        .take()
        .expect("the inner request was answered")
}

/// The same request twice at once: both pass the first lookup, and one writes
/// its Run first. Kills: a lookup with no claim at the write, which starts
/// two Runs; a loser answered with a 409 or a 500 though the Run it asked for
/// is started.
#[tokio::test]
async fn the_loser_of_two_requests_at_once_is_answered_with_the_winners_run() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let inner = w.arm("begin_run_creation", &s, async {});
    let (outer_st, outer) = w.start(&body(), &s).await;
    let (st, _, first) = taken(&inner);
    assert_eq!(st, StatusCode::CREATED, "{first}");
    assert_eq!(outer_st, StatusCode::OK, "{outer}");
    assert_eq!(id(&outer), id(&first));
    assert_eq!(outer["already_started"], true);
    assert_eq!(w.runs().await, 1);
}

/// Kills: a Run named, or a start confirmed, while its creation may still
/// fail; an answer that does not say when to ask again.
#[tokio::test]
async fn a_repeat_while_the_run_is_created_is_told_to_wait() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let inner = w.arm("finish_run_creation", &s, async {});
    let (st, b) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (st, headers, waiting) = taken(&inner);
    assert_eq!(st, StatusCode::CONFLICT, "{waiting}");
    assert_eq!(waiting["code"], "idempotency_key_in_progress");
    assert_eq!(headers[header::RETRY_AFTER], "2");
    assert!(!waiting.to_string().contains(&id(&b).0), "{waiting}");
}

/// A write of the creation fails. Kills: a key held by a Run that never ran,
/// so the resend is answered with a failure for good.
#[tokio::test]
async fn a_creation_that_fails_gives_its_key_back() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    w.h.db
        .fail_next_event_append(|p| matches!(p, EventPayload::RunCreated));
    let (st, b) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{b}");
    assert_eq!(w.runs().await, 1, "the Run's first row was written");
    let (st, b) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(w.runs().await, 2);
}

/// The client goes away while its Run is being created. Kills: a creation
/// dropped with the connection, whose Run holds the key until the sweep; a
/// creation the server's shutdown does not wait for.
#[tokio::test]
async fn a_start_whose_client_went_away_is_finished_and_found_again() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let (entered, reached) = tokio::sync::oneshot::channel();
    let (release, held) = tokio::sync::oneshot::channel::<()>();
    w.h.db.interleave_before_next(
        "finish_run_creation",
        Box::new(move || {
            Box::pin(async move {
                let _ = entered.send(());
                let _ = held.await;
            })
        }),
    );
    let mut dropped = Box::pin(w.h.app.clone().oneshot(keyed(URI, &body(), &s)));
    tokio::select! {
        _ = &mut dropped => panic!("answered before the Run was created"),
        _ = reached => {}
    }
    drop(dropped);

    assert_eq!(drain_request_tasks(&w.state, Duration::ZERO).await, 1);
    release.send(()).expect("the creation was dropped");
    assert_eq!(
        drain_request_tasks(&w.state, Duration::from_secs(10)).await,
        0
    );
    let (st, b) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["already_started"], true);
    assert_eq!(w.runs().await, 1);
}

/// Where the database fails around the write of a Run's first row, which is
/// committed.
#[derive(Clone, Copy, Debug)]
enum FirstRow {
    /// The Run store's answer to its write is lost.
    AnswerLost,
    /// The answer to the decision's transaction, which writes it, is lost.
    DecisionAnswerLost,
    /// The decision's transaction is answered, and the read after it fails.
    ReadFails,
}

/// Kills: a key held until the sweep by a Run nobody goes on creating.
#[tokio::test]
async fn a_first_row_the_server_cannot_confirm_gives_its_key_back() {
    for fault in [
        FirstRow::AnswerLost,
        FirstRow::DecisionAnswerLost,
        FirstRow::ReadFails,
    ] {
        let policies = Arc::new(InMemoryPolicies::new());
        let wired = policies.clone();
        let w = world_with(|st| st.with_policies(wired)).await;
        let s = w.h.browser_session(scoped("wes")).await;
        let runs = w.h.db.clone();
        match fault {
            FirstRow::AnswerLost => runs.lose_next_keyed_creation_answer(),
            FirstRow::DecisionAnswerLost => {
                policies.create(&policy()).await.unwrap();
                policies.write_next_run(runs, false);
            }
            FirstRow::ReadFails => {
                policies.create(&policy()).await.unwrap();
                runs.fail_next_run_status_read();
                policies.write_next_run(runs, true);
            }
        }
        let (st, b) = w.start(&body(), &s).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{fault:?}: {b}");
        let runs = w.h.db.list_runs(10).await.unwrap();
        let statuses: Vec<_> = runs.iter().map(|r| r.status).collect();
        assert_eq!(statuses, [RunStatus::Failed], "{fault:?}");

        let (st, b) = w.start(&body(), &s).await;
        assert_eq!(st, StatusCode::CREATED, "{fault:?}: {b}");
        assert_eq!(w.runs().await, 2);
    }
}

/// A request loses to the same one sent at once, and the key cannot be read
/// again. Kills: its refusal answered as if no Run held the key, after which
/// a client starts a second one under another key.
#[tokio::test]
async fn a_refusal_is_not_the_answer_when_the_key_cannot_be_read() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let (app, req, db) = (w.h.app.clone(), keyed(URI, &body(), &s), w.h.db.clone());
    w.h.db.interleave_before_next(
        "begin_run_creation",
        Box::new(move || {
            Box::pin(async move {
                answer(&app, req).await;
                db.fail_next_start_key_read();
            })
        }),
    );
    let (st, b) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR, "{b}");
    let (st, b) = w.start(&body(), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(w.runs().await, 1);
}

/// The leader's sweep ends a Run whose creation takes too long, and the
/// resend starts another; the first request, still at work, is answered with
/// that one. Kills: a key the sweep does not give back; the first request
/// answered with a conflict though a Run of its request is started.
#[tokio::test]
async fn a_swept_creation_gives_its_key_back() {
    let w = world().await;
    let s = w.h.browser_session(scoped("wes")).await;
    let (db, clock) = (w.h.db.clone(), w.h.clock.clone());
    let sweep = async move {
        clock.advance(UNFINISHED_CREATION_BOUND_MS + 1);
        let exec = FakeExecutor::new();
        Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &exec, "sched")
            .sweep_unfinished_creations()
            .await
            .unwrap();
    };
    let inner = w.arm("finish_run_creation", &s, sweep);
    let (outer_st, outer) = w.start(&body(), &s).await;
    let (st, _, second) = taken(&inner);
    assert_eq!(st, StatusCode::CREATED, "{second}");
    assert_eq!(outer_st, StatusCode::OK, "{outer}");
    assert_eq!(id(&outer), id(&second));
    let mut statuses: Vec<_> =
        w.h.db
            .list_runs(10)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.run == id(&second), r.status))
            .collect();
    statuses.sort_by_key(|(started, _)| *started);
    assert_eq!(
        statuses,
        [(false, RunStatus::Failed), (true, RunStatus::Pending)]
    );
}

/// Kills: an inline Run that ignores the key; a Step's field left out of the
/// request's digest.
#[tokio::test]
async fn an_inline_run_takes_a_key_too() {
    let w = world().await;
    let s = w.h.browser_session(owner("amy")).await;
    let inline = |image: &str| {
        json!({
            "pipeline": { "ir_version": 2, "steps": [{ "id": "a", "image": image }] }
        })
    };
    let (st, first) = w.h.send(keyed("/v1/runs", &inline("busybox"), &s)).await;
    assert_eq!(st, StatusCode::CREATED, "{first}");
    let (st, again) = w.h.send(keyed("/v1/runs", &inline("busybox"), &s)).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(id(&again), id(&first));
    let (st, other) = w.h.send(keyed("/v1/runs", &inline("alpine"), &s)).await;
    assert_eq!(st, StatusCode::CONFLICT, "{other}");
    assert_eq!(other["code"], "idempotency_key_reused");
    assert_eq!(w.runs().await, 1);
}

// --- on Postgres ----------------------------------------------------------------

struct PgWorld {
    tdb: crate::common::TestDb,
    app: axum::Router,
}

/// The server over a fresh Postgres, with no login: every caller is the same
/// Owner. With `policies`, [`policy`] is stored.
async fn pg_world(policies: bool) -> Option<PgWorld> {
    let (tdb, pg) = crate::common::fresh_pg().await?;
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let mut st =
        AppState::new(pg.clone(), Arc::new(FakeClock::new(T0)), logs).with_forge(Arc::new(forge()));
    if policies {
        pg.create(&policy()).await.expect("saved");
        st = st.with_policies(pg);
    }
    Some(PgWorld {
        tdb,
        app: router(st),
    })
}

fn unkeyed_req() -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(URI)
        .header("content-type", "application/json")
        .body(Body::from(body().to_string()))
        .unwrap()
}

impl PgWorld {
    /// How many Runs, and how many `run.create` decisions, are stored.
    async fn stored(&self) -> (i64, i64) {
        sqlx::query_as(
            "SELECT (SELECT count(*) FROM runs), (SELECT count(*) FROM policy_decisions)",
        )
        .fetch_one(&self.tdb.pool)
        .await
        .unwrap()
    }
}

/// Four of the same request at once, with a Policy stored: one Run, one
/// decision, and every other one is told of that Run or to wait for it.
/// Kills: a key claimed outside the decision's transaction, which leaves a
/// decision for a Run nobody started; a clash answered with a 500.
#[tokio::test]
async fn postgres_requests_at_once_store_one_run_and_one_decision() {
    let Some(w) = pg_world(true).await else {
        return;
    };
    let send = || answer(&w.app, with_key(unkeyed_req()));
    let (a, b, c, d) = tokio::join!(send(), send(), send(), send());
    let (_, _, settled) = send().await;
    let run = id(&settled);
    let mut created = 0;
    for (st, _, body) in [a, b, c, d] {
        match st {
            StatusCode::CREATED => {
                created += 1;
                assert_eq!(id(&body), run);
            }
            StatusCode::OK => assert_eq!(id(&body), run),
            _ => assert_eq!(body["code"], "idempotency_key_in_progress", "{st}: {body}"),
        }
    }
    assert_eq!(created, 1);
    assert_eq!(w.stored().await, (1, 1));
    w.tdb.cleanup().await;
}

/// The index that keeps a key to one Run is gone. A keyed start is refused
/// with a code, so a client can tell it from a gateway's 503, and with no
/// `Retry-After`, since waiting does not bring the index back; a start with
/// no key is as before. Kills: a keyed Run started with nothing to keep it
/// the only one; a server that starts no Run at all; a decision left behind.
#[tokio::test]
async fn postgres_without_the_index_a_keyed_start_is_refused_and_an_unkeyed_one_is_not() {
    for policies in [false, true] {
        let Some(w) = pg_world(policies).await else {
            return;
        };
        sqlx::raw_sql("DROP INDEX runs_start_key_idx")
            .execute(&w.tdb.pool)
            .await
            .unwrap();
        let (st, headers, b) = answer(&w.app, with_key(unkeyed_req())).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
        assert_eq!(b["code"], "idempotency_unavailable", "{b}");
        assert!(
            b["message"]
                .as_str()
                .unwrap()
                .contains("no run was started"),
            "{b}"
        );
        assert!(!headers.contains_key(header::RETRY_AFTER));
        assert_eq!(w.stored().await, (0, 0));

        let (st, _, b) = answer(&w.app, unkeyed_req()).await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        assert_eq!(w.stored().await, (1, i64::from(policies)));
        w.tdb.cleanup().await;
    }
}
