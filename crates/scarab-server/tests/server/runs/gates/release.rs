//! External-gate token release acceptance (ADR-0034): an outside system releases
//! an `external` gate by presenting `HMAC-SHA256(secret, "run:step")` and
//! naming the wait it answers (`attempt`). A valid token and the open wait
//! resume the run; a verdict without `attempt` is 400; a bad/missing token
//! is 401 whatever the body; with no secret configured the endpoint is 404.
//! Hermetic (InMemoryDb, no network).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::common::waiting_on_external_gate;
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, StepId, StepStatus, Timestamp};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

const SECRET: &[u8] = b"gate-secret";

fn state(db: Arc<InMemoryDb>, secret: Option<&[u8]>) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let mut st = AppState::new(db, Arc::new(FakeClock::new(1_000)), logs);
    if let Some(s) = secret {
        st = st.with_gate_token_secret(s.to_vec());
    }
    st
}

/// A token verdict on gate `step` of `run`: `body` as JSON, or no body and
/// no content type.
fn verdict_req(
    run: &str,
    step: &str,
    token: Option<&str>,
    body: Option<serde_json::Value>,
) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(format!("/v1/runs/{run}/gates/{step}/release"));
    if let Some(t) = token {
        b = b.header("x-scarab-gate-token", t);
    }
    match body {
        Some(body) => b
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())),
        None => b.body(Body::empty()),
    }
    .unwrap()
}

async fn send(app: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn gate_status(db: &InMemoryDb, run: &RunId, step: &StepId) -> StepStatus {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| &s.step == step)
        .unwrap()
        .status
}

#[tokio::test]
async fn valid_token_naming_the_open_wait_releases_the_gate_and_resumes_the_run() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("r1".into());
    let step = StepId("ship".into());
    let wait = waiting_on_external_gate(db.as_ref(), &run, &step).await;
    let app = router(state(db.clone(), Some(SECRET)));

    let token = scarab_forge_github::sign_hex(SECRET, b"r1:ship");
    let body = serde_json::json!({ "passed": true, "attempt": wait });
    let (status, msg) = send(&app, verdict_req("r1", "ship", Some(&token), Some(body))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{msg}");

    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Running),
        "run resumed"
    );
    assert_eq!(
        gate_status(&db, &run, &step).await,
        StepStatus::Succeeded,
        "gate released"
    );
}

/// `attempt` is required (git-bug edf2fbc): a release or a fail without
/// it, with it `null`, or a release with no body is 400, says where the
/// wait id comes from, and changes nothing. A wait id that is not the open
/// wait is 409.
/// Kills: a verdict that decides whichever wait is open.
#[tokio::test]
async fn a_verdict_without_attempt_is_400_and_the_gate_waits() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("r1".into());
    let step = StepId("ship".into());
    waiting_on_external_gate(db.as_ref(), &run, &step).await;
    let app = router(state(db.clone(), Some(SECRET)));
    let token = scarab_forge_github::sign_hex(SECRET, b"r1:ship");

    for body in [
        Some(serde_json::json!({ "passed": true })),
        Some(serde_json::json!({ "passed": false, "reason": "CAB said no" })),
        Some(serde_json::json!({ "passed": true, "attempt": null })),
        Some(serde_json::json!({ "passed": false, "reason": "no", "attempt": null })),
        None,
    ] {
        let (status, msg) = send(&app, verdict_req("r1", "ship", Some(&token), body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body:?}: {msg}");
        assert!(msg.contains("`attempt`"), "{body:?}: {msg}");
        assert!(msg.contains("`GET /v1/runs/r1`"), "{body:?}: {msg}");
        assert!(
            msg.contains(
                "https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#releasing-an-external-gate"
            ),
            "{body:?}: {msg}"
        );
        assert_eq!(gate_status(&db, &run, &step).await, StepStatus::Pending);
        assert_eq!(
            db.run_status(&run).await.unwrap(),
            Some(RunStatus::Suspended)
        );
    }

    let bogus = serde_json::json!({ "passed": true, "attempt": "a9" });
    let (status, msg) = send(&app, verdict_req("r1", "ship", Some(&token), Some(bogus))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{msg}");
    assert_eq!(gate_status(&db, &run, &step).await, StepStatus::Pending);
}

/// The token is checked before the body: a bad or missing token is 401
/// with the same answer whether or not the body names `attempt`, and for a
/// gate that is not external too, so a caller without the token learns
/// nothing from the new 400.
#[tokio::test]
async fn bad_or_missing_token_is_unauthorized_whatever_the_body() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("r1".into());
    let step = StepId("ship".into());
    let wait = waiting_on_external_gate(db.as_ref(), &run, &step).await;
    let app = router(state(db.clone(), Some(SECRET)));

    let wrong = scarab_forge_github::sign_hex(b"not-it", b"r1:ship");
    let named = serde_json::json!({ "passed": true, "attempt": wait });
    let unnamed = serde_json::json!({ "passed": true });
    let unauthorized = send(
        &app,
        verdict_req("r1", "ship", Some(&wrong), Some(named.clone())),
    )
    .await;
    assert_eq!(unauthorized.0, StatusCode::UNAUTHORIZED);
    for req in [
        verdict_req("r1", "ship", Some(&wrong), Some(unnamed.clone())),
        verdict_req("r1", "ship", Some(&wrong), None),
        verdict_req("r1", "ship", None, Some(named)),
        verdict_req("r1", "ship", None, Some(unnamed.clone())),
        verdict_req("r1", "ship", None, None),
        // Not a gate at all.
        verdict_req("r1", "ghost", Some(&wrong), Some(unnamed)),
    ] {
        assert_eq!(send(&app, req).await, unauthorized);
    }

    // The run stays suspended — no release happened.
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

#[tokio::test]
async fn token_release_disabled_without_a_secret_is_404() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("r1".into());
    let wait = waiting_on_external_gate(db.as_ref(), &run, &StepId("ship".into())).await;
    let app = router(state(db, None)); // no gate_token_secret configured

    let token = scarab_forge_github::sign_hex(SECRET, b"r1:ship");
    let body = serde_json::json!({ "passed": true, "attempt": wait });
    let (status, _) = send(&app, verdict_req("r1", "ship", Some(&token), Some(body))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_manual_gate_is_not_token_releasable() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("r1".into());
    let step = StepId("approve".into());
    db.seed_run(&run, RunStatus::Suspended);
    db.create_step_run(&run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(&run, &step, "manual", None).await.unwrap(); // manual, not external
    let app = router(state(db.clone(), Some(SECRET)));

    let token = scarab_forge_github::sign_hex(SECRET, b"r1:approve");
    let body = serde_json::json!({ "passed": true, "attempt": "a1" });
    let (status, _) = send(&app, verdict_req("r1", "approve", Some(&token), Some(body))).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "manual gates release via approve, not token"
    );
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}
