//! An allowed failure end to end (ADR-0088): a push starts
//! `clone → lint → test`, `lint` exits 1 with `exit_codes: [1]`, and the Run
//! reads back through the real router as succeeded, with `lint` failed and
//! marked, its attempt's exit code, `test` run, and the commit status saying
//! how many failures were allowed. Real engine and router over InMemoryDb,
//! FakeExecutor and FakeForge.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::Scheduler;
use scarab_forge::{Event, RepoRef, StatusState};
use scarab_server::{drain_forge_statuses, router, trigger_run_from_event, AppState, LogService};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryObjectStore};

const CI: &str = r#"
on:
  push: {}
steps:
  - { id: clone, image: busybox, command: ["true"] }
  - id: lint
    image: busybox
    command: ["true"]
    needs: [clone]
    allow_failure: { exit_codes: [1] }
  - { id: test, image: busybox, command: ["true"], needs: [lint] }
"#;

fn push() -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "app".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: "0123456789abcdef0123456789abcdef01234567".into(),
        message: "lint is noisy".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

async fn get_json(app: &axum::Router, path: &str) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn an_allowed_failure_reads_back_failed_and_marked_in_a_succeeded_run() {
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let run = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .expect("the push starts a run");

    // One step runs at a time: clone succeeds, lint exits 1, test succeeds.
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    exec.script_outcome(ExecState::Succeeded);
    let sched = Scheduler::new(db.as_ref(), clock.as_ref(), &exec, "sched");
    for _ in 0..30 {
        sched.tick(&run).await.expect("tick");
        if db.run_status(&run).await.unwrap().unwrap().is_terminal() {
            break;
        }
    }

    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(AppState::new(db.clone(), clock.clone(), logs));
    let body = get_json(&app, &format!("/v1/runs/{}", run.0)).await;
    assert_eq!(body["status"], "succeeded", "{body:#}");
    let step = |id: &str| {
        body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap_or_else(|| panic!("no step {id}: {body:#}"))
            .clone()
    };
    let lint = step("lint");
    assert_eq!(lint["status"], "failed");
    assert_eq!(lint["allowed_failure"], true);
    let attempts = lint["attempt_list"].as_array().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["exit_code"], 1);
    assert_eq!(attempts[0]["failure"], "step");
    let test = step("test");
    assert_eq!(test["status"], "succeeded", "the step after it ran");
    // Omitted when false.
    assert!(test.get("allowed_failure").is_none());
    assert!(step("clone").get("allowed_failure").is_none());
    // A succeeded attempt has no exit code.
    assert!(test["attempt_list"][0].get("exit_code").is_none());

    // The runs list counts it.
    let list = get_json(&app, "/v1/runs").await;
    let row = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == run.0.as_str())
        .unwrap_or_else(|| panic!("run not listed: {list:#}"))
        .clone();
    assert_eq!(row["status"], "succeeded");
    assert_eq!(row["allowed_failures"], 1);

    // The commit status is success, with the count.
    drain_forge_statuses(
        &forge,
        &scarab_testkit::InMemoryIdentities::new(),
        db.as_ref(),
        "drainer",
        32,
        30_000,
        "http://scarab.test",
    )
    .await
    .unwrap();
    let last = forge.statuses().pop().expect("a status was posted");
    assert_eq!(last.state, StatusState::Success);
    assert_eq!(
        last.description.as_deref(),
        Some("Succeeded, 1 allowed failure")
    );
}
