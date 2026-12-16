//! Gates fail **with a reason** on request (slice b, criterion 3; ADR-0070
//! §9): `POST /v1/runs/{id}/gates/{step}/reject` for a waiting manual, timer or
//! external gate, and an external gate's token `/release` with a fail body.
//! The gate's Attempt fails with the reason and who rejected it, its
//! dependents are skipped, the run ends Failed, and a retry of the gate opens
//! a new wait that asks again. Against *real* Postgres; skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset. Test-mode auth is off, so the
//! rejecting principal is `anonymous`.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};

use super::release::deprecated;
use tower::ServiceExt;

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    gate_approvers, record_gate_approval, AttemptId, AttemptOutcome, Db, EventPayload, FailureKind,
    RunId, RunStatus, Scheduler, StepId, StepRun, StepSpec, StepStatus, Timestamp,
};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryObjectStore};

const SECRET: &[u8] = b"gate-secret";

fn app(pg: Arc<PostgresDb>) -> axum::Router {
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(Arc::new(InMemoryObjectStore::new()), pg));
    router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_gate_token_secret(SECRET.to_vec()),
    )
}

fn spec() -> StepSpec {
    serde_json::from_value(serde_json::json!({
        "image": "busybox",
        "command": ["true"],
        "env": [],
    }))
    .unwrap()
}

/// `a` → `gate` (`kind`) → `b`. With `reach`, `a` runs to Succeeded and the
/// gate's wait opens (the run suspends); without it nothing has run.
async fn seed(pg: &PostgresDb, run: &RunId, kind: &str, reach: bool) {
    let (a, g, b) = (
        StepId("a".into()),
        StepId("gate".into()),
        StepId("b".into()),
    );
    pg.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    pg.create_step_run(run, &a, Some(&spec()), &[], Timestamp(0))
        .await
        .unwrap();
    pg.create_step_run(run, &g, None, std::slice::from_ref(&a), Timestamp(0))
        .await
        .unwrap();
    pg.set_step_gate(run, &g, kind, None).await.unwrap();
    pg.create_step_run(
        run,
        &b,
        Some(&spec()),
        std::slice::from_ref(&g),
        Timestamp(0),
    )
    .await
    .unwrap();
    if reach {
        let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
        exec.script_outcome(ExecState::Succeeded); // a
        let sched = Scheduler::new(pg, &clock, &exec, "sched");
        sched.tick(run).await.unwrap(); // a ✓
        sched.tick(run).await.unwrap(); // the gate's wait opens; suspend
        assert_eq!(
            pg.run_status(run).await.unwrap(),
            Some(RunStatus::Suspended)
        );
    }
}

/// Drive the scheduler a few passes (skips, settles, mints).
async fn drive(pg: &PostgresDb, run: &RunId) {
    let (clock, exec) = (FakeClock::new(2_000), FakeExecutor::new());
    let sched = Scheduler::new(pg, &clock, &exec, "sched");
    for _ in 0..3 {
        sched.tick(run).await.unwrap();
    }
}

async fn post(
    app: &axum::Router,
    uri: &str,
    body: Option<serde_json::Value>,
    token: Option<&str>,
) -> (StatusCode, String) {
    let (status, _, body) = post_with_headers(app, uri, body, token).await;
    (status, body)
}

/// [`post`], keeping the answer's headers.
async fn post_with_headers(
    app: &axum::Router,
    uri: &str,
    body: Option<serde_json::Value>,
    token: Option<&str>,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().method("POST").uri(uri);
    // A JSON content type only with a body: an empty body that says it is
    // JSON is refused (flow audit 0.14.0 L12).
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    if let Some(t) = token {
        req = req.header("x-scarab-gate-token", t);
    }
    let req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn reject_uri(run: &str, step: &str) -> String {
    format!("/v1/runs/{run}/gates/{step}/reject")
}

async fn step_of(pg: &PostgresDb, run: &RunId, name: &str) -> StepRun {
    pg.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == name)
        .unwrap()
}

/// The gate's `GateResolved` facts: `(attempt, passed, reason, by)`.
async fn verdicts(
    pg: &PostgresDb,
    run: &RunId,
) -> Vec<(AttemptId, bool, Option<String>, Option<String>)> {
    pg.events(run)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventPayload::GateResolved {
                step,
                attempt,
                passed,
                reason,
                by,
                ..
            } if step.0 == "gate" => Some((attempt, passed, reason, by)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn rejecting_a_waiting_manual_gate_fails_it_with_the_reason_and_fails_the_run() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    let run = RunId("r-reject".into());
    seed(&pg, &run, "manual", true).await;

    let (status, body) = post(
        &app,
        &reject_uri("r-reject", "gate"),
        Some(serde_json::json!({ "attempt": "a1", "reason": "  not on a Friday  " })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({ "rejected": true })
    );

    let gate = step_of(&pg, &run, "gate").await;
    assert_eq!(gate.status, StepStatus::Failed);
    assert_eq!(gate.attempts.len(), 1, "{:?}", gate.attempts);
    let a1 = &gate.attempts[0];
    assert_eq!(a1.outcome, AttemptOutcome::Failed);
    assert_eq!(a1.failure, Some(FailureKind::Gate));
    let detail = a1.failure_detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("not on a Friday") && detail.contains("anonymous"),
        "the detail names the reason and who rejected: {detail}"
    );
    assert_eq!(
        verdicts(&pg, &run).await,
        vec![(
            AttemptId("a1".into()),
            false,
            Some("not on a Friday".into()),
            Some("anonymous".into())
        )]
    );

    drive(&pg, &run).await;
    assert_eq!(step_of(&pg, &run, "b").await.status, StepStatus::Skipped);
    assert_eq!(
        pg.run_status(&run).await.unwrap(),
        Some(RunStatus::Failed),
        "a rejected gate fails the run — a verdict, not DeadLettered"
    );

    // A decided gate takes no second verdict, and no late approval.
    let (status, _) = post(
        &app,
        &reject_uri("r-reject", "gate"),
        Some(serde_json::json!({ "attempt": "a1", "reason": "again" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post(&app, "/v1/runs/r-reject/gates/gate/approve", None, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(verdicts(&pg, &run).await.len(), 1);

    tdb.cleanup().await;
}

#[tokio::test]
async fn a_reject_needs_a_reason_a_gate_and_a_reached_wait() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());

    let waiting = RunId("r-waiting".into());
    seed(&pg, &waiting, "manual", true).await;
    let uri = reject_uri("r-waiting", "gate");
    for bad in [
        Some(serde_json::json!({ "attempt": "a1", "reason": "   " })),
        Some(serde_json::json!({ "attempt": "a1", "reason": "x".repeat(1025) })),
        Some(serde_json::json!({ "attempt": "a1" })),
        // The wait is named (flow audit 0.14.0 L10), and no other key is
        // taken (L19).
        Some(serde_json::json!({ "reason": "no" })),
        Some(serde_json::json!({ "attempt": "a1", "reason": "no", "force": true })),
        Some(serde_json::json!({})),
        None,
    ] {
        let (status, body) = post(&app, &uri, bad.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}: {body}");
    }
    assert_eq!(
        step_of(&pg, &waiting, "gate").await.status,
        StepStatus::Pending,
        "a refused reject changes nothing"
    );
    assert!(verdicts(&pg, &waiting).await.is_empty());

    let reason = Some(serde_json::json!({ "attempt": "a1", "reason": "no" }));
    // A plain step is not a gate; an unknown step is a 404.
    let (status, _) = post(&app, &reject_uri("r-waiting", "a"), reason.clone(), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post(
        &app,
        &reject_uri("r-waiting", "ghost"),
        reason.clone(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Not reached: `a` has not run, so there is no wait to reject.
    let early = RunId("r-early".into());
    seed(&pg, &early, "manual", false).await;
    let (status, body) = post(&app, &reject_uri("r-early", "gate"), reason, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let gate = step_of(&pg, &early, "gate").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert!(gate.attempts.is_empty());

    tdb.cleanup().await;
}

#[tokio::test]
async fn retrying_a_rejected_gate_opens_a_fresh_wait_with_no_approvals() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    let run = RunId("r-retry".into());
    let g = StepId("gate".into());
    seed(&pg, &run, "manual", true).await;

    // An approval of the first wait (recorded, not enough to release) ...
    record_gate_approval(
        pg.as_ref(),
        &FakeClock::new(1_500),
        &run,
        &g,
        "alice",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        gate_approvers(&pg.events(&run).await.unwrap(), &g),
        vec!["alice".to_string()]
    );
    // ... then the wait is rejected and the run fails.
    let (status, _) = post(
        &app,
        &reject_uri("r-retry", "gate"),
        Some(serde_json::json!({ "attempt": "a1", "reason": "wrong build" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    drive(&pg, &run).await;
    assert_eq!(pg.run_status(&run).await.unwrap(), Some(RunStatus::Failed));

    // "A rejected approval asks again": a retry opens a2 with none of a1's.
    let (status, body) = post(&app, "/v1/runs/r-retry/steps/gate/retry", None, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    drive(&pg, &run).await;
    let gate = step_of(&pg, &run, "gate").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(gate.attempts.len(), 2, "{:?}", gate.attempts);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Failed);
    assert_eq!(gate.attempts[1].id, AttemptId("a2".into()));
    assert_eq!(gate.attempts[1].outcome, AttemptOutcome::Running);
    assert!(
        gate_approvers(&pg.events(&run).await.unwrap(), &g).is_empty(),
        "alice's approval of the rejected wait does not carry into a2"
    );

    tdb.cleanup().await;
}

/// A decision names the wait it is about (flow audit 0.14.0 L10, old C9):
/// once a retry opened a2, a reject or an approval of a1 is a 409 and moves
/// nothing; an approval of a2 releases the gate.
/// Kills: a stale page's click deciding the wait a retry opened since.
#[tokio::test]
async fn a_decision_about_a_closed_wait_does_not_move_the_open_one() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    let run = RunId("r-stale".into());
    seed(&pg, &run, "manual", true).await;
    let (status, _) = post(
        &app,
        &reject_uri("r-stale", "gate"),
        Some(serde_json::json!({ "attempt": "a1", "reason": "wrong build" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    drive(&pg, &run).await;
    let (status, body) = post(&app, "/v1/runs/r-stale/steps/gate/retry", None, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    drive(&pg, &run).await;
    assert_eq!(
        step_of(&pg, &run, "gate").await.attempts[1].id,
        AttemptId("a2".into())
    );

    let approve = "/v1/runs/r-stale/gates/gate/approve";
    let (status, body) = post(
        &app,
        &reject_uri("r-stale", "gate"),
        Some(serde_json::json!({ "attempt": "a1", "reason": "again" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("no longer waiting on `a1`"), "{body}");
    let (status, body) = post(
        &app,
        approve,
        Some(serde_json::json!({ "attempt": "a1" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let gate = step_of(&pg, &run, "gate").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(gate.attempts[1].outcome, AttemptOutcome::Running);
    assert!(gate_approvers(&pg.events(&run).await.unwrap(), &StepId("gate".into())).is_empty());

    let (status, body) = post(
        &app,
        approve,
        Some(serde_json::json!({ "attempt": "a2" })),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        step_of(&pg, &run, "gate").await.status,
        StepStatus::Succeeded
    );

    tdb.cleanup().await;
}

/// An external gate's verdict may name the wait it answers (flow audit
/// 0.21.0 L2): a fail naming the open wait a1 fails it; once a retry opened
/// a2, a release or a fail naming a1, as a tool's retried request would
/// send, is a 409 and moves nothing; a release naming a2 releases the gate.
/// Afterwards only a repeat of that release is accepted.
/// Kills: a token verdict that decides whichever wait is open, and a
/// verdict naming an old wait that a released gate accepts.
#[tokio::test]
async fn an_external_verdict_naming_a_closed_wait_does_not_move_the_open_one() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    let run = RunId("r-ext-wait".into());
    seed(&pg, &run, "external", true).await;
    let token = scarab_forge_github::sign_hex(SECRET, b"r-ext-wait:gate");
    let release = "/v1/runs/r-ext-wait/gates/gate/release";

    let (status, body) = post(
        &app,
        release,
        Some(serde_json::json!({ "passed": false, "reason": "CAB said no", "attempt": "a1" })),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    drive(&pg, &run).await;
    let (status, body) = post(&app, "/v1/runs/r-ext-wait/steps/gate/retry", None, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    drive(&pg, &run).await;
    assert_eq!(
        step_of(&pg, &run, "gate").await.attempts[1].id,
        AttemptId("a2".into())
    );

    for stale in [
        serde_json::json!({ "passed": true, "attempt": "a1" }),
        serde_json::json!({ "passed": false, "reason": "again", "attempt": "a1" }),
    ] {
        let (status, headers, body) =
            post_with_headers(&app, release, Some(stale.clone()), Some(&token)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{stale}: {body}");
        assert!(body.contains("no longer waiting on `a1`"), "{body}");
        assert!(!deprecated(&headers), "{stale}: names its wait");
        let gate = step_of(&pg, &run, "gate").await;
        assert_eq!(gate.status, StepStatus::Pending, "{stale}");
        assert_eq!(gate.attempts[1].outcome, AttemptOutcome::Running);
    }

    let (status, headers, body) = post_with_headers(
        &app,
        release,
        Some(serde_json::json!({ "passed": true, "attempt": "a2" })),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(!deprecated(&headers), "a release naming its wait");
    assert_eq!(
        step_of(&pg, &run, "gate").await.status,
        StepStatus::Succeeded
    );

    // Once the gate is released: a repeat of that release changes nothing
    // and is accepted; a release or a fail naming a1, or a fail naming a2,
    // is a 409.
    let (status, body) = post(
        &app,
        release,
        Some(serde_json::json!({ "passed": true, "attempt": "a2" })),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    for stale in [
        serde_json::json!({ "passed": true, "attempt": "a1" }),
        serde_json::json!({ "passed": false, "reason": "late", "attempt": "a1" }),
        serde_json::json!({ "passed": false, "reason": "late", "attempt": "a2" }),
    ] {
        let (status, body) = post(&app, release, Some(stale.clone()), Some(&token)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{stale}: {body}");
    }
    // A fail naming no wait is a 409 too, and is answered as deprecated.
    let (status, headers, body) = post_with_headers(
        &app,
        release,
        Some(serde_json::json!({ "passed": false, "reason": "late" })),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(deprecated(&headers), "a 409 to a verdict naming no wait");
    assert_eq!(
        step_of(&pg, &run, "gate").await.status,
        StepStatus::Succeeded
    );

    tdb.cleanup().await;
}

#[tokio::test]
async fn an_external_gates_token_with_a_fail_body_fails_it_with_that_reason() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    let run = RunId("r-ext".into());
    seed(&pg, &run, "external", true).await;
    let token = scarab_forge_github::sign_hex(SECRET, b"r-ext:gate");
    let release = "/v1/runs/r-ext/gates/gate/release";

    // A fail body with no reason is refused, and changes nothing. It names
    // no wait, so it is answered as deprecated, as is the fail below.
    let (status, headers, _) = post_with_headers(
        &app,
        release,
        Some(serde_json::json!({ "passed": false })),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(deprecated(&headers));
    assert_eq!(step_of(&pg, &run, "gate").await.status, StepStatus::Pending);

    let (status, headers, body) = post_with_headers(
        &app,
        release,
        Some(serde_json::json!({ "passed": false, "reason": "change CHG-42 rejected" })),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert!(deprecated(&headers), "a fail naming no wait");
    let gate = step_of(&pg, &run, "gate").await;
    assert_eq!(gate.status, StepStatus::Failed);
    assert_eq!(gate.attempts[0].failure, Some(FailureKind::Gate));
    assert_eq!(
        gate.attempts[0].failure_detail.as_deref(),
        Some("rejected by external:gate: change CHG-42 rejected")
    );
    assert_eq!(
        verdicts(&pg, &run).await,
        vec![(
            AttemptId("a1".into()),
            false,
            Some("change CHG-42 rejected".into()),
            Some("external:gate".into())
        )]
    );
    drive(&pg, &run).await;
    assert_eq!(pg.run_status(&run).await.unwrap(), Some(RunStatus::Failed));

    // An external gate's no reads Rejected (ticket dfafd96), though the
    // failed gates list leaves it out as no person's: on the Run page, and
    // in the runs list through the Postgres list query.
    let page = get_json(&app, "/v1/runs/r-ext").await;
    assert_eq!(page["rejection"]["outcome"], "rejected", "{page}");
    assert_eq!(page["rejection"]["by"], "external:gate", "{page}");
    assert_eq!(
        page["rejection"]["reason"], "change CHG-42 rejected",
        "{page}"
    );
    assert!(page["rejection"].get("via").is_none(), "{page}");
    let list = get_json(&app, "/v1/runs").await;
    let row = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "r-ext")
        .cloned()
        .unwrap_or_else(|| panic!("r-ext not listed: {list}"));
    assert_eq!(row["failed_gate"]["outcome"], "rejected", "{row}");
    assert_eq!(row["failed_gate"]["by"], "external:gate", "{row}");
    assert!(
        row["failed_gate"].get("other_failed_step").is_none(),
        "{row}"
    );

    tdb.cleanup().await;
}

async fn get_json(app: &axum::Router, uri: &str) -> serde_json::Value {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// An external gate's verdict body names `passed`, and nothing else but
/// `reason` (flow audit B1). A misspelt key, as a change-management tool
/// that sends `pass` or `approved` would, released the gate: the key was
/// dropped and `passed` defaulted to true. Each body below is 400 naming
/// the key, and the gate keeps waiting with no verdict. No body at all
/// still releases it.
#[tokio::test]
async fn an_external_verdict_with_an_unknown_or_missing_key_is_400_and_the_gate_waits() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let app = app(pg.clone());
    let run = RunId("r-ext-keys".into());
    seed(&pg, &run, "external", true).await;
    let token = scarab_forge_github::sign_hex(SECRET, b"r-ext-keys:gate");
    let release = "/v1/runs/r-ext-keys/gates/gate/release";

    for (body, names) in [
        (
            serde_json::json!({ "pass": false, "reason": "CAB rejected" }),
            "`pass`",
        ),
        (serde_json::json!({ "approved": false }), "`approved`"),
        (
            serde_json::json!({ "passed": false, "reason": "no", "by": "cab" }),
            "`by`",
        ),
        (serde_json::json!({ "reason": "CAB rejected" }), "`passed`"),
        (serde_json::json!({}), "`passed`"),
    ] {
        let (status, msg) = post(&app, release, Some(body.clone()), Some(&token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {msg}");
        assert!(msg.contains(names), "{body}: {msg}");
        assert_eq!(step_of(&pg, &run, "gate").await.status, StepStatus::Pending);
        assert!(verdicts(&pg, &run).await.is_empty(), "{body}");
    }

    // An empty body that says it carries JSON is refused: a fail verdict a
    // proxy dropped must not release the gate (flow audit 0.14.0 L12).
    let empty_json = Request::post(release)
        .header("content-type", "application/json")
        .header("x-scarab-gate-token", &token)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(empty_json).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert!(verdicts(&pg, &run).await.is_empty());

    let (status, msg) = post(&app, release, None, Some(&token)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{msg}");
    let released = verdicts(&pg, &run).await;
    assert_eq!(released.len(), 1, "{released:?}");
    assert!(released[0].1, "{released:?}");

    tdb.cleanup().await;
}
