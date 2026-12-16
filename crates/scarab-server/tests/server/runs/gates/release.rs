//! External-gate token release acceptance (ADR-0034): an outside system releases
//! an `external` gate by presenting `HMAC-SHA256(secret, "run:step")`. A valid
//! token resumes the run; a bad/missing token is 401; with no secret configured
//! the endpoint is 404. Hermetic (InMemoryDb, no network).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, StepId, StepStatus, Timestamp};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

const SECRET: &[u8] = b"gate-secret";

/// Seed a run suspended on an external gate `step`.
async fn suspended_on_external_gate(db: &InMemoryDb, run: &RunId, step: &StepId) {
    db.seed_run(run, RunStatus::Suspended);
    db.create_step_run(run, step, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(run, step, "external", None).await.unwrap();
}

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

fn release_req(run: &str, step: &str, token: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(format!("/v1/runs/{run}/gates/{step}/release"));
    if let Some(t) = token {
        b = b.header("x-scarab-gate-token", t);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn valid_token_releases_external_gate_and_resumes_run() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("r1".into());
    let step = StepId("ship".into());
    suspended_on_external_gate(&db, &run, &step).await;
    let app = router(state(db.clone(), Some(SECRET)));

    let token = scarab_forge_github::sign_hex(SECRET, b"r1:ship");
    let resp = app
        .oneshot(release_req("r1", "ship", Some(&token)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);

    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Running),
        "run resumed"
    );
    let gate = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == step)
        .unwrap();
    assert_eq!(gate.status, StepStatus::Succeeded, "gate released");
}

#[tokio::test]
async fn bad_or_missing_token_is_unauthorized() {
    let db = Arc::new(InMemoryDb::new());
    suspended_on_external_gate(&db, &RunId("r1".into()), &StepId("ship".into())).await;
    let app = router(state(db.clone(), Some(SECRET)));

    // Wrong secret → wrong token.
    let wrong = scarab_forge_github::sign_hex(b"not-it", b"r1:ship");
    let resp = app
        .clone()
        .oneshot(release_req("r1", "ship", Some(&wrong)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Missing token.
    let resp = app.oneshot(release_req("r1", "ship", None)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // The run stays suspended — no release happened.
    assert_eq!(
        db.run_status(&RunId("r1".into())).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

#[tokio::test]
async fn token_release_disabled_without_a_secret_is_404() {
    let db = Arc::new(InMemoryDb::new());
    suspended_on_external_gate(&db, &RunId("r1".into()), &StepId("ship".into())).await;
    let app = router(state(db, None)); // no gate_token_secret configured

    let token = scarab_forge_github::sign_hex(SECRET, b"r1:ship");
    let resp = app
        .oneshot(release_req("r1", "ship", Some(&token)))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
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
    let resp = app
        .oneshot(release_req("r1", "approve", Some(&token)))
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "manual gates release via approve, not token"
    );
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

/// Whether `headers` carry the deprecation of a verdict without `attempt`
/// (RFC 9745 `Deprecation` and its `Link`), asserting both or neither.
pub(super) fn deprecated(headers: &HeaderMap) -> bool {
    let deprecation = headers.get("deprecation").map(|v| v.to_str().unwrap());
    let link = headers.get("link").map(|v| v.to_str().unwrap());
    match (deprecation, link) {
        (Some(d), Some(l)) => {
            assert_eq!(d, "@1797379200", "2026-12-16T00:00:00Z");
            assert_eq!(
                l,
                "<https://thulasi-ram.github.io/scarab-ci/usage/pipeline-syntax/#releasing-an-external-gate>; rel=\"deprecation\""
            );
            true
        }
        (None, None) => false,
        other => panic!("one deprecation header without the other: {other:?}"),
    }
}

fn verdict_req(run: &str, step: &str, token: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/v1/runs/{run}/gates/{step}/release"))
        .header("x-scarab-gate-token", token)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// A token verdict that names no `attempt` is accepted as before, and
/// every answer once its body is read, a 409 included, carries the
/// deprecation headers. One that names its wait carries neither, nor does
/// a refusal before the body is read.
#[tokio::test]
async fn a_verdict_without_attempt_is_answered_with_deprecation_headers() {
    let db = Arc::new(InMemoryDb::new());
    for run in ["r1", "r2", "r3"] {
        suspended_on_external_gate(&db, &RunId(run.into()), &StepId("ship".into())).await;
    }
    let app = router(state(db.clone(), Some(SECRET)));
    let token = |run: &str| scarab_forge_github::sign_hex(SECRET, format!("{run}:ship").as_bytes());

    // No body: a release.
    let resp = app
        .clone()
        .oneshot(release_req("r1", "ship", Some(&token("r1"))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert!(deprecated(resp.headers()));

    let resp = app
        .clone()
        .oneshot(verdict_req(
            "r2",
            "ship",
            &token("r2"),
            serde_json::json!({ "passed": true }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    assert!(deprecated(resp.headers()));
    assert_eq!(
        db.run_status(&RunId("r2".into())).await.unwrap(),
        Some(RunStatus::Running)
    );

    // A fail of the released gate is a 409, still with the headers.
    let late = serde_json::json!({ "passed": false, "reason": "late" });
    let resp = app
        .clone()
        .oneshot(verdict_req("r1", "ship", &token("r1"), late))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(deprecated(resp.headers()));

    // Naming a wait: no headers, whatever the answer (no wait is open yet,
    // so `a1` is not the open one).
    let named = serde_json::json!({ "passed": true, "attempt": "a1" });
    let resp = app
        .clone()
        .oneshot(verdict_req("r3", "ship", &token("r3"), named))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    assert!(!deprecated(resp.headers()));

    // A refusal before the body is read carries none either.
    let resp = app
        .oneshot(release_req("r3", "ship", Some(&token("r1"))))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(!deprecated(resp.headers()));
}
