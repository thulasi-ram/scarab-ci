//! POST rerun/retry return the EXECUTED plan as their 202 body (git-bug
//! 4afaa3e, closing design gap G5): the body has the same shape as — and, with
//! nothing expiring in between, the same content as — the GET rerun-plan
//! preview. That is the seam the UI's divergence toast reads: preview, confirm,
//! then compare what actually ran. Hermetic (InMemoryDb + FakeExecutor).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, EventPayload, RunId, RunStatus, Scheduler};
use scarab_identity::{LoginKind, Principal, Session, SessionStore};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeExecutor, InMemoryDb, InMemoryObjectStore, InMemorySessions,
};

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// A two-step pipeline (`work → deploy`), so the plan has a real cascade.
async fn create_run(app: &axum::Router) -> String {
    let body = serde_json::json!({
        "pipeline": {
            "ir_version": 1,
            "steps": [
                { "id": "work", "image": "busybox", "command": ["true"] },
                { "id": "deploy", "image": "busybox", "command": ["true"], "needs": ["work"] }
            ]
        }
    })
    .to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    body_json(resp).await["id"].as_str().unwrap().to_string()
}

/// Tick the scheduler until the run settles (bounded — a fixture that cannot
/// settle should fail loudly, not hang).
async fn drive_to_terminal(
    db: &Arc<InMemoryDb>,
    clock: &Arc<FakeClock>,
    exec: &Arc<FakeExecutor>,
    id: &str,
) -> RunStatus {
    let run = scarab_engine::RunId(id.to_string());
    for _ in 0..10 {
        Scheduler::new(&**db as &dyn Db, &**clock as &dyn Clock, &**exec, "sched")
            .tick_all()
            .await
            .unwrap();
        if let Some(st) = db.run_status(&run).await.unwrap() {
            if st.is_terminal() {
                return st;
            }
        }
    }
    panic!("run {id} never settled");
}

async fn send(app: &axum::Router, method: &str, uri: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

/// Remove `rerun_etag` from a plan's body.
fn take_tag(body: &mut serde_json::Value) -> Option<serde_json::Value> {
    body.as_object_mut().unwrap().remove("rerun_etag")
}

#[tokio::test]
async fn post_rerun_returns_the_executed_plan_equal_to_the_get_preview() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(AppState::new(db.clone(), clock.clone(), logs));

    let id = create_run(&app).await;
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    assert_eq!(
        drive_to_terminal(&db, &clock, &exec, &id).await,
        RunStatus::Succeeded,
        "precondition: the run settled green"
    );

    // The preview…
    let preview = send(&app, "GET", &format!("/v1/runs/{id}/steps/work/rerun-plan")).await;
    assert_eq!(preview.status(), StatusCode::OK);
    let preview = body_json(preview).await;

    // …and what the POST actually executed. Same shape, and — nothing having
    // expired in between — the same content, byte for byte.
    let executed = send(&app, "POST", &format!("/v1/runs/{id}/steps/work/rerun")).await;
    assert_eq!(executed.status(), StatusCode::ACCEPTED);
    let mut executed = body_json(executed).await;
    // The tag for the next request is the POST's alone.
    assert!(take_tag(&mut executed).is_some());
    assert_eq!(
        executed, preview,
        "the 202 body is the executed plan, identical to the preview"
    );

    // The body really is the disclosure surface: per-step reasons, in order.
    assert_eq!(
        executed["steps"],
        serde_json::json!([
            { "step": "work", "reason": "target", "is_gate": false },
            { "step": "deploy", "reason": "cascade", "because_of": "work", "is_gate": false }
        ])
    );
}

#[tokio::test]
async fn post_retry_returns_the_executed_plan_equal_to_the_get_preview() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(AppState::new(db.clone(), clock.clone(), logs));

    let id = create_run(&app).await;
    // `work` fails → `deploy` never runs; retry targets the failed step.
    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    assert_eq!(
        drive_to_terminal(&db, &clock, &exec, &id).await,
        RunStatus::Failed,
        "precondition: the run failed at work"
    );

    let preview = send(&app, "GET", &format!("/v1/runs/{id}/steps/work/rerun-plan")).await;
    assert_eq!(preview.status(), StatusCode::OK);
    let preview = body_json(preview).await;

    let executed = send(&app, "POST", &format!("/v1/runs/{id}/steps/work/retry")).await;
    assert_eq!(executed.status(), StatusCode::ACCEPTED);
    let mut executed = body_json(executed).await;
    // The tag for the next request is the POST's alone.
    assert!(take_tag(&mut executed).is_some());
    assert_eq!(
        executed, preview,
        "retry's 202 body is the same executed-plan shape the preview promised"
    );
}

struct World {
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    exec: Arc<FakeExecutor>,
    app: axum::Router,
}

impl World {
    fn new() -> Self {
        let db = Arc::new(InMemoryDb::new());
        let clock = Arc::new(FakeClock::new(1_000));
        let app = router(Self::state(&db, &clock));
        Self {
            db,
            clock,
            exec: Arc::new(FakeExecutor::new()),
            app,
        }
    }

    fn state(db: &Arc<InMemoryDb>, clock: &Arc<FakeClock>) -> AppState {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        AppState::new(db.clone(), clock.clone(), logs)
    }

    /// A Run `work → deploy` that ended with `work` Failed.
    async fn failed_run(&self) -> String {
        let id = create_run(&self.app).await;
        self.exec.script_outcome(ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        });
        assert_eq!(self.settle(&id).await, RunStatus::Failed);
        id
    }

    /// A Run `work → deploy` that Succeeded.
    async fn succeeded_run(&self) -> String {
        let id = create_run(&self.app).await;
        self.exec.script_outcome(ExecState::Succeeded);
        self.exec.script_outcome(ExecState::Succeeded);
        assert_eq!(self.settle(&id).await, RunStatus::Succeeded);
        id
    }

    async fn settle(&self, id: &str) -> RunStatus {
        drive_to_terminal(&self.db, &self.clock, &self.exec, id).await
    }

    /// The Run's `rerun_etag`, as the Run detail answers it.
    async fn tag(&self, id: &str) -> String {
        let detail = send(&self.app, "GET", &format!("/v1/runs/{id}")).await;
        assert_eq!(detail.status(), StatusCode::OK);
        body_json(detail).await["rerun_etag"]
            .as_str()
            .expect("the Run detail has a tag")
            .to_string()
    }

    /// `POST /v1/runs/{id}/{path}` with `headers`.
    async fn post(
        &self,
        id: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/v1/runs/{id}/{path}"));
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        self.app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// The Reruns and Retries the Run's journal holds.
    async fn requests(&self, id: &str) -> usize {
        self.db
            .events(&RunId(id.into()))
            .await
            .unwrap()
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    EventPayload::RunRerunRequested { .. }
                        | EventPayload::StepRetryRequested { .. }
                )
            })
            .count()
    }
}

/// A client that lost the answer sends the same request again with the same
/// tag (git-bug 1fc77ae): 412, and the Run has the one Rerun or Retry. The
/// accepted answer carries the tag the Run has after it. Ask anyway is in
/// `environments::rules_in_engine`.
/// Kills: the tag not compared on one of the routes, and a tag in the
/// answer that is not the Run's.
#[tokio::test]
async fn a_request_sent_again_with_its_tag_is_accepted_once() {
    for action in ["rerun", "retry"] {
        let w = World::new();
        let id = w.failed_run().await;
        let path = format!("steps/work/{action}");
        let read = w.tag(&id).await;

        let first = w.post(&id, &path, &[("if-match", &read)]).await;
        assert_eq!(first.status(), StatusCode::ACCEPTED, "{action}");
        let next = take_tag(&mut body_json(first).await).unwrap();
        assert_ne!(next, read.as_str(), "{action}");
        assert_eq!(next, w.tag(&id).await.as_str(), "{action}");

        let again = w.post(&id, &path, &[("if-match", &read)]).await;
        assert_eq!(again.status(), StatusCode::PRECONDITION_FAILED, "{action}");
        assert_eq!(w.requests(&id).await, 1, "{action}");
        assert_eq!(next, w.tag(&id).await.as_str(), "{action}: nothing written");
    }
}

/// The tag stands while the Run's steps progress and the Run ends, so a
/// wanted Rerun is not refused for it, and changes with a cancel.
/// Kills: a tag made of anything the scheduler moves, and a cancel that
/// leaves the tag as it was.
#[tokio::test]
async fn progress_keeps_the_tag_and_a_cancel_changes_it() {
    let w = World::new();
    let id = create_run(&w.app).await;
    let read = w.tag(&id).await;
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    assert_eq!(w.settle(&id).await, RunStatus::Succeeded);

    let rerun = w
        .post(&id, "steps/work/rerun", &[("if-match", &read)])
        .await;
    assert_eq!(rerun.status(), StatusCode::ACCEPTED);
    let read = w.tag(&id).await;
    let cancel = w.post(&id, "cancel", &[]).await;
    assert_eq!(cancel.status(), StatusCode::ACCEPTED);
    let rerun = w
        .post(&id, "steps/work/rerun", &[("if-match", &read)])
        .await;
    assert_eq!(rerun.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(w.requests(&id).await, 1);
}

/// A Rerun that lands while the Run's detail is read, right after its steps:
/// the detail has the tag of the steps it shows, so a Rerun confirmed on it is
/// refused.
/// Kills: a tag read after the steps, which lets that Rerun through.
#[tokio::test]
async fn the_tag_is_the_one_of_the_steps_shown() {
    let w = World::new();
    let id = w.failed_run().await;
    let old = w.tag(&id).await;
    let (app, uri) = (w.app.clone(), format!("/v1/runs/{id}/steps/work/rerun"));
    w.db.interleave_before_next(
        "run_status",
        Box::new(move || {
            Box::pin(async move {
                assert_eq!(
                    send(&app, "POST", &uri).await.status(),
                    StatusCode::ACCEPTED
                );
            })
        }),
    );
    let read = w.tag(&id).await;
    assert!(!w.db.interleave_armed(), "the Rerun landed during the read");
    assert_eq!(read, old);
    let rerun = w
        .post(&id, "steps/work/rerun", &[("if-match", &read)])
        .await;
    assert_eq!(rerun.status(), StatusCode::PRECONDITION_FAILED);
    assert_eq!(w.requests(&id).await, 1);
}

/// What each header answers on a Run whose tag is `"N"`.
/// Kills: a header the server does not understand read as no header, which
/// sends the Rerun unguarded.
#[tokio::test]
async fn each_if_match_a_rerun_takes() {
    let w = World::new();
    let id = w.succeeded_run().await;
    let cases = [
        (None, StatusCode::ACCEPTED),
        (Some(("if-match", "*")), StatusCode::ACCEPTED),
        (Some(("if-match", "\"N\"")), StatusCode::ACCEPTED),
        (Some(("if-match", "\"N\", \"x\"")), StatusCode::ACCEPTED),
        (
            Some(("if-match", "W/\"N\"")),
            StatusCode::PRECONDITION_FAILED,
        ),
        (
            Some(("if-match", "\"4096\"")),
            StatusCode::PRECONDITION_FAILED,
        ),
        (Some(("if-match", "N")), StatusCode::BAD_REQUEST),
        (Some(("if-match", "\"abc\"")), StatusCode::BAD_REQUEST),
        (Some(("if-match", "")), StatusCode::BAD_REQUEST),
        (Some(("if-none-match", "*")), StatusCode::BAD_REQUEST),
        (Some(("if-none-match", "\"N\"")), StatusCode::BAD_REQUEST),
    ];
    for (header, want) in cases {
        let read = w.tag(&id).await;
        let value = header.map(|(_, v)| v.replace('N', read.trim_matches('"')));
        let headers: Vec<(&str, &str)> = header
            .iter()
            .zip(value.iter())
            .map(|((name, _), v)| (*name, v.as_str()))
            .collect();
        let resp = w.post(&id, "steps/work/rerun", &headers).await;
        assert_eq!(resp.status(), want, "{header:?}");
        assert_eq!(
            w.tag(&id).await != read,
            want == StatusCode::ACCEPTED,
            "{header:?}"
        );
    }
}

/// An old tag is answered before what the plan would refuse, and after who
/// the caller is and whether the step exists.
/// Kills: a request sent again that reads "not failed" or "no role" where
/// the Run changed, or the other way round.
#[tokio::test]
async fn the_order_of_the_refusals() {
    let w = World::new();
    let id = w.succeeded_run().await;
    let old = [("if-match", "\"4096\"")];
    type Headers<'a> = &'a [(&'a str, &'a str)];
    let cases: [(&str, Headers, StatusCode); 3] = [
        ("steps/work/retry", &old, StatusCode::PRECONDITION_FAILED),
        ("steps/work/retry", &[], StatusCode::CONFLICT),
        ("steps/none/rerun", &old, StatusCode::NOT_FOUND),
    ];
    for (path, headers, want) in cases {
        let resp = w.post(&id, path, headers).await;
        assert_eq!(resp.status(), want, "{path} {headers:?}");
    }

    // The same Run behind a login: nobody, then someone with no role.
    let sessions = Arc::new(InMemorySessions::new());
    sessions
        .put(
            &Session {
                id: "sess-rita".into(),
                principal: Principal {
                    subject: "rita".into(),
                    handle: String::new(),
                    display_name: None,
                    roles: vec![],
                },
                expires_at: 1_000_000,
                csrf_hash: scarab_identity::csrf_hash("csrf-rita"),
                created_at: 0,
                login_kind: LoginKind::Api,
            },
            scarab_identity::SignInVia::default(),
        )
        .await
        .unwrap();
    let app = router(
        World::state(&w.db, &w.clock).with_auth(Arc::new(FakeAuthenticator::new()), sessions),
    );
    let w = World { app, ..w };
    let rita = ("authorization", "Bearer sess-rita");
    for (headers, want) in [
        (vec![old[0]], StatusCode::UNAUTHORIZED),
        (vec![old[0], rita], StatusCode::FORBIDDEN),
    ] {
        let resp = w.post(&id, "steps/work/rerun", &headers).await;
        assert_eq!(resp.status(), want, "{headers:?}");
    }
}
