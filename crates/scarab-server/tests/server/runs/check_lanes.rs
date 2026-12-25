//! Check lanes end to end: a push starts a Run with a Step in the lane
//! `advisory`, the Step crashes, and the Run's commit status is green while
//! the lane's is red. Real engine and router over InMemoryDb, FakeExecutor
//! and FakeForge.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, Scheduler, StepId};
use scarab_forge::{Event, RepoRef, StatusState};
use scarab_server::{
    drain_forge_statuses, router, trigger_runs_from_event, AdmissionPorts, AppState, LogService,
};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryObjectStore};

const CI: &str = r#"
name: ci
on:
  push: {}
steps:
  - { id: scan, image: busybox, command: ["true"], check_lane: advisory }
  - { id: test, image: busybox, command: ["true"], needs: [scan] }
"#;

const LEASE_MS: i64 = 300;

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
        message: "scan the image".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

fn crash() -> ExecState {
    ExecState::Failed {
        exit_code: Some(137),
        class: FailureClass::Step,
        cause: None,
    }
}

struct World {
    forge: FakeForge,
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    exec: FakeExecutor,
}

impl World {
    async fn start(files: &[(&str, &str)]) -> (Self, Vec<RunId>) {
        let mut forge = FakeForge::new();
        for (path, yaml) in files {
            forge = forge.with_file(*path, *yaml);
        }
        let w = Self {
            forge,
            db: Arc::new(InMemoryDb::new()),
            clock: Arc::new(FakeClock::new(1_000)),
            exec: FakeExecutor::new(),
        };
        let runs = trigger_runs_from_event(
            &w.forge,
            w.db.as_ref(),
            w.clock.as_ref(),
            AdmissionPorts::governance(None),
            &push(),
        )
        .await
        .unwrap()
        .runs;
        (w, runs)
    }

    async fn ticks(&self, run: &RunId, n: u32) {
        let sched = Scheduler::new(self.db.as_ref(), self.clock.as_ref(), &self.exec, "sched")
            .with_outbox_visibility_ms(0);
        for _ in 0..n {
            sched.tick(run).await.expect("tick");
        }
    }

    async fn drain_to(&self, forge: &FakeForge) {
        drain_forge_statuses(
            forge,
            &scarab_testkit::InMemoryIdentities::new(),
            self.db.as_ref(),
            "drainer",
            32,
            LEASE_MS,
            "http://scarab.test",
        )
        .await
        .unwrap();
    }

    /// The statuses posted so far under `context`, in order.
    fn posted(&self, context: &str) -> Vec<(StatusState, Option<String>)> {
        self.forge
            .statuses()
            .into_iter()
            .filter(|s| s.context == context)
            .map(|s| (s.state, s.description))
            .collect()
    }
}

/// The lane's own commit status goes pending and then red, naming the Step;
/// the Run's is green. A Rerun after the Run ended posts the lane pending
/// again and then its new verdict.
#[tokio::test]
async fn a_lane_posts_its_own_status_and_a_rerun_reopens_it() {
    let (w, runs) = World::start(&[(".scarab/ci.yaml", CI)]).await;
    let run = &runs[0];
    w.ticks(run, 3).await;
    w.drain_to(&w.forge).await;
    assert_eq!(
        w.posted("scarab/ci/advisory"),
        [(StatusState::Pending, None)]
    );

    w.exec.script_outcome(crash());
    w.exec.script_outcome(ExecState::Succeeded);
    w.ticks(run, 10).await;
    assert_eq!(
        w.db.run_status(run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    w.drain_to(&w.forge).await;
    assert_eq!(
        w.posted("scarab/ci/advisory")[1..],
        [(StatusState::Failure, Some("Failed: scan".to_string()))]
    );
    assert_eq!(
        w.posted("scarab/ci").last().unwrap().0,
        StatusState::Success
    );

    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        w.db.clone(),
    ));
    let app = router(AppState::new(w.db.clone(), w.clock.clone(), logs));
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/v1/runs/{}", run.0))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "succeeded", "{body:#}");
    assert_eq!(
        body["check_lanes"],
        serde_json::json!([{ "name": "advisory", "verdict": "failed", "failed": ["scan"] }])
    );
    let scan = body["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "scan")
        .unwrap();
    assert_eq!(scan["check_lane"], "advisory");
    assert_eq!(scan["allowed_failure"], true);

    scarab_engine::rerun_step(
        w.db.as_ref(),
        w.clock.as_ref(),
        run,
        &StepId("scan".into()),
        None,
    )
    .await
    .expect("rerun");
    w.drain_to(&w.forge).await;
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.ticks(run, 10).await;
    w.drain_to(&w.forge).await;
    let states: Vec<StatusState> = w
        .posted("scarab/ci/advisory")
        .into_iter()
        .map(|(state, _)| state)
        .collect();
    assert_eq!(
        states[2..],
        [StatusState::Pending, StatusState::Success],
        "{states:?}"
    );
}

/// The forge refuses the lane's `failure`; a Rerun turns the lane green
/// before that post is delivered again. The old verdict is dropped.
#[tokio::test]
async fn a_stale_lane_post_does_not_overwrite_a_newer_verdict() {
    let (w, runs) = World::start(&[(".scarab/ci.yaml", CI)]).await;
    let run = &runs[0];
    w.exec.script_outcome(crash());
    w.exec.script_outcome(ExecState::Succeeded);
    w.ticks(run, 10).await;
    w.drain_to(&FakeForge::new().failing_status()).await;

    scarab_engine::rerun_step(
        w.db.as_ref(),
        w.clock.as_ref(),
        run,
        &StepId("scan".into()),
        None,
    )
    .await
    .expect("rerun");
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.ticks(run, 10).await;
    w.drain_to(&w.forge).await;
    // The refused post's lease ends and it is delivered again.
    tokio::time::sleep(std::time::Duration::from_millis(LEASE_MS as u64 + 200)).await;
    w.drain_to(&w.forge).await;

    let states: Vec<StatusState> = w
        .posted("scarab/ci/advisory")
        .into_iter()
        .map(|(state, _)| state)
        .collect();
    assert_eq!(states, [StatusState::Success]);
}

/// Two pipelines of one commit must not post the same context: the one whose
/// lane would is refused, and the other runs.
#[tokio::test]
async fn a_lane_that_posts_another_pipelines_context_is_refused() {
    const TWIN: &str = r#"
name: ci/advisory
on:
  push: {}
steps:
  - { id: lint, image: busybox, command: ["true"] }
"#;
    let (w, runs) = World::start(&[(".scarab/ci.yaml", CI), (".scarab/twin.yaml", TWIN)]).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        w.db.run_pipeline(&runs[0]).await.unwrap().as_deref(),
        Some("ci/advisory")
    );
    w.drain_to(&w.forge).await;
    assert_eq!(
        w.posted("scarab/ci").last().map(|(state, _)| *state),
        Some(StatusState::Failure)
    );
}
