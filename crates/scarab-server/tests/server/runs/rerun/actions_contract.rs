//! The Run page's Retry, Rerun and Cancel requests against the server
//! (git-bug a58dadf; flow audit B8).
//!
//! The requests live in one fixture both sides read: the UI suite checks
//! the client sends exactly them (`run-actions.test.ts`), and this suite
//! sends them, with the content type the fixture names. A refusal answers
//! with text, which the Run page now shows as sent. Hermetic: InMemoryDb
//! and FakeExecutor.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, RunId, RunStatus, Scheduler};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb, InMemoryObjectStore};

/// The Run page's requests: method, path (`{run}` for the run id) and body.
const CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ui/scarab-web-ui/src/fixtures/run-action-requests.json"
));

struct Harness {
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    exec: Arc<FakeExecutor>,
    app: axum::Router,
}

impl Harness {
    fn new() -> Self {
        let db = Arc::new(InMemoryDb::new());
        let clock = Arc::new(FakeClock::new(1_000));
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let app = router(AppState::new(db.clone(), clock.clone(), logs));
        Self {
            db,
            clock,
            exec: Arc::new(FakeExecutor::new()),
            app,
        }
    }

    /// Send `body` with `content_type` (none: no header), as the fixture
    /// says the Run page does.
    async fn send(
        &self,
        method: &str,
        uri: &str,
        body: Option<&Value>,
        content_type: Option<&str>,
    ) -> (StatusCode, String) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(t) = content_type {
            req = req.header("content-type", t);
        }
        let req = req
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    /// A run `work → deploy`.
    async fn create_run(&self) -> String {
        let body = serde_json::json!({
            "pipeline": {
                "ir_version": 1,
                "steps": [
                    { "id": "work", "image": "busybox", "command": ["true"] },
                    { "id": "deploy", "image": "busybox", "command": ["true"], "needs": ["work"] }
                ]
            }
        });
        let (status, text) = self
            .send("POST", "/v1/runs", Some(&body), Some("application/json"))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        serde_json::from_str::<Value>(&text).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn tick(&self) {
        Scheduler::new(
            &*self.db as &dyn Db,
            &*self.clock as &dyn Clock,
            &*self.exec,
            "sched",
        )
        .tick_all()
        .await
        .unwrap();
    }

    async fn status(&self, id: &str) -> RunStatus {
        self.db
            .run_status(&RunId(id.into()))
            .await
            .unwrap()
            .unwrap()
    }

    async fn settle(&self, id: &str) -> RunStatus {
        for _ in 0..10 {
            self.tick().await;
            let st = self.status(id).await;
            if st.is_terminal() {
                return st;
            }
        }
        panic!("run {id} never settled");
    }
}

/// Each request in the fixture, in the order a user meets them: Retry on a
/// failed step, Rerun on a finished run, Cancel on a running one. A fixture
/// case with no expectation here fails the test.
#[tokio::test]
async fn the_run_pages_action_requests() {
    let h = Harness::new();
    let id = h.create_run().await;
    h.exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    assert_eq!(h.settle(&id).await, RunStatus::Failed);

    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    for case in contract["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let path = case["path"].as_str().unwrap().replace("{run}", &id);
        let method = case["method"].as_str().unwrap();
        let body = (!case["body"].is_null()).then(|| case["body"].clone());
        let content_type = case["content_type"].as_str();
        match name {
            "retry" => {
                let (status, text) = h.send(method, &path, body.as_ref(), content_type).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{name}: {text}");
                h.exec.script_outcome(ExecState::Succeeded);
                h.exec.script_outcome(ExecState::Succeeded);
                assert_eq!(h.settle(&id).await, RunStatus::Succeeded);
            }
            "rerun" => {
                let (status, text) = h.send(method, &path, body.as_ref(), content_type).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{name}: {text}");
                assert!(
                    !h.status(&id).await.is_terminal(),
                    "{name}: the run runs again"
                );
            }
            "cancel" => {
                let (status, text) = h.send(method, &path, body.as_ref(), content_type).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{name}: {text}");
                assert_eq!(h.status(&id).await, RunStatus::Cancelled);
                // Sent again, it is refused with text the Run page shows.
                let (status, text) = h.send(method, &path, body.as_ref(), content_type).await;
                assert_eq!(status, StatusCode::CONFLICT, "{name}: {text}");
                assert!(!text.trim().is_empty(), "{name}: a refusal says why");
            }
            other => panic!("no expectation for the fixture's `{other}` case"),
        }
    }

    // Retry of a step that did not fail is refused with text too.
    let retry = contract["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "retry")
        .unwrap()["path"]
        .as_str()
        .unwrap()
        .replace("{run}", &id);
    let run2 = h.create_run().await;
    h.exec.script_outcome(ExecState::Succeeded);
    h.exec.script_outcome(ExecState::Succeeded);
    assert_eq!(h.settle(&run2).await, RunStatus::Succeeded);
    let (status, text) = h
        .send("POST", &retry.replace(&id, &run2), None, None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{text}");
    assert!(!text.trim().is_empty(), "a refused retry says why");
}
