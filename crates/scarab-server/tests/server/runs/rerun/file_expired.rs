//! A Rerun, a Retry and the plan preview of a Run whose file input's file
//! is gone (ADR 0096 §7): each answers 409 `file_expired` and re-arms
//! nothing. Hermetic: InMemoryDb, FakeExecutor, and a workspace CAS that
//! holds a fixed set of roots.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use scarab_engine::ports::{ExecState, FailureClass, RunFileRoot};
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, RunId, Scheduler, StepId, StepStatus, Timestamp};
use scarab_server::{router, AppState, LogService};
use scarab_storage::{BlobHash, Cas, Snapshot, StorageError, TreeEntry, TreeHash};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb, InMemoryObjectStore};

/// A workspace CAS that holds the root trees in its set, and nothing else.
#[derive(Default)]
struct Roots(Mutex<HashSet<String>>);

#[async_trait]
impl Cas for Roots {
    async fn put_blob(&self, _data: &[u8]) -> Result<BlobHash, StorageError> {
        unreachable!("a plan only reads")
    }
    async fn get_blob(&self, _hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        Err(StorageError::NotFound)
    }
    async fn put_tree(&self, _entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        unreachable!("a plan only reads")
    }
    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        if self.0.lock().unwrap().contains(&hash.0) {
            Ok(Vec::new())
        } else {
            Err(StorageError::NotFound)
        }
    }
    async fn materialize(&self, _tree: &TreeHash, _path: &str) -> Result<(), StorageError> {
        unreachable!("a plan only reads")
    }
    async fn ingest(&self, _path: &str) -> Result<Snapshot, StorageError> {
        unreachable!("a plan only reads")
    }
}

async fn send(app: &axum::Router, method: &str, uri: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// `work`'s status and how many Attempts it has.
async fn work_of(db: &InMemoryDb, run: &RunId) -> (StepStatus, usize) {
    let steps = db.steps_of_run(run).await.unwrap();
    let work = steps
        .iter()
        .find(|s| s.step == StepId("work".into()))
        .expect("the step `work`");
    (work.status, work.attempts.len())
}

/// A Run `work → deploy` whose `work` failed, with a file stored at
/// `root-f`: the Rerun, the Retry and the preview are each 409
/// `file_expired` while the CAS lacks `root-f`, and `work` is left as it
/// was. With `root-f` back, the Retry is accepted.
/// Kills: one of the three call sites not checking; the check run after the
/// re-arm; a check over every snapshot of the Run instead of its file roots
/// (a Run whose step outputs are gone would be refused too; the control
/// lacks them and is accepted).
#[tokio::test]
async fn rerun_retry_and_the_plan_refuse_a_run_whose_file_has_expired() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = FakeExecutor::new();
    let roots = Arc::new(Roots::default());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), clock.clone(), logs).with_workspace_cas(roots.clone()),
    );

    let body = serde_json::json!({
        "pipeline": {
            "ir_version": 1,
            "steps": [
                { "id": "work", "image": "busybox", "command": ["true"] },
                { "id": "deploy", "image": "busybox", "command": ["true"], "needs": ["work"] }
            ]
        }
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/runs")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let id = serde_json::from_slice::<Value>(&bytes).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let run = RunId(id.clone());

    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    for _ in 0..10 {
        Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &exec, "sched")
            .tick_all()
            .await
            .unwrap();
        if db.run_status(&run).await.unwrap().unwrap().is_terminal() {
            break;
        }
    }
    // The Run's file row, as a dispatch leaves it; the CAS lacks its root.
    db.insert_run_file_roots(
        &run,
        &[RunFileRoot {
            param: "notes".into(),
            path: "notes/release.md".into(),
            root: "root-f".into(),
            upload_id: Some("up-1".into()),
            from_run: None,
        }],
        Timestamp(1),
    )
    .await
    .unwrap();
    let before = work_of(&db, &run).await;
    assert_eq!(before.0, StepStatus::Failed);

    for (method, action) in [
        ("POST", "rerun"),
        ("POST", "retry"),
        ("GET", "rerun-plan"),
    ] {
        let (status, text) = send(
            &app,
            method,
            &format!("/v1/runs/{id}/steps/work/{action}"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{action}: {text}");
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        assert_eq!(body["code"], "file_expired", "{action}: {text}");
        assert_eq!(
            body["message"], "the file has expired; start a new Run",
            "{action}"
        );
        assert_eq!(work_of(&db, &run).await, before, "{action} re-armed nothing");
    }

    roots.0.lock().unwrap().insert("root-f".into());
    let (status, text) = send(&app, "POST", &format!("/v1/runs/{id}/steps/work/retry")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
}
