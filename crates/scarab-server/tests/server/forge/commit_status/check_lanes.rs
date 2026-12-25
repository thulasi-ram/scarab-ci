//! Check lanes end to end: a push starts a Run with a Step in the lane
//! `advisory`, the Step crashes, and the Run's commit status is green while
//! the lane's is red. Real engine and router over InMemoryDb, FakeExecutor
//! and FakeForge.

use std::sync::Arc;

use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    cancel_run_request, ExecError, RunId, RunStatus, CHECK_LANE_CHANGED, MAX_DELIVERY_ATTEMPTS,
};
use scarab_forge::StatusState;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::InMemoryObjectStore;

use super::{crash, push, World};

const CI: &str = r#"
name: ci
on:
  push: {}
steps:
  - { id: scan, image: busybox, command: ["true"], check_lane: advisory }
  - { id: test, image: busybox, command: ["true"], needs: [scan] }
"#;

/// The Runs a push starts of `files`.
async fn pushed(files: &[(&str, &str)]) -> (World, Vec<RunId>) {
    let w = World::new(files);
    let runs = w.trigger(&push()).await;
    (w, runs)
}

impl World {
    /// `scan` crashes and `test` passes: the Run is green, the lane red.
    async fn finish(&self, run: &RunId) {
        self.exec.script_outcome(crash());
        self.exec.script_outcome(ExecState::Succeeded);
        self.ticks(run, 10).await;
        assert_eq!(self.status(run).await, RunStatus::Succeeded);
    }

    async fn cancel(&self, run: &RunId) {
        let (db, clock) = (self.db.as_ref(), self.clock.as_ref());
        assert!(cancel_run_request(db, clock, run, None, None)
            .await
            .unwrap());
    }

    /// The statuses posted so far under `context`, in order.
    fn posted(&self, context: &str) -> Vec<(StatusState, Option<String>)> {
        self.statuses(context)
            .into_iter()
            .map(|s| (s.state, s.description))
            .collect()
    }
}

/// The lane's own commit status goes pending and then red, naming the Step;
/// the Run's is green. A Rerun after the Run ended posts the lane pending
/// again and then its new verdict.
#[tokio::test]
async fn a_lane_posts_its_own_status_and_a_rerun_reopens_it() {
    let (w, runs) = pushed(&[(".scarab/ci.yaml", CI)]).await;
    let run = &runs[0];
    w.ticks(run, 3).await;
    w.drain().await;
    assert_eq!(
        w.posted("scarab/ci/advisory"),
        [(StatusState::Pending, None)]
    );

    w.finish(run).await;
    w.drain().await;
    assert_eq!(
        w.posted("scarab/ci/advisory")[1..],
        [(StatusState::Failure, Some("Failed: scan".to_string()))]
    );
    assert_eq!(w.last("scarab/ci"), Some(StatusState::Success));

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

    w.rerun(run, "scan").await;
    w.drain().await;
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.ticks(run, 10).await;
    w.drain().await;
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

/// Two replicas post for one Run whose status changes while a post of the
/// first is on its way: the second posts the new status, and the first's old
/// one lands after it. Whatever the change, and whether the first hears the
/// forge's answer or not, both contexts end on the current status, and no
/// message is left.
/// Kills: a message retired without a read after its post (a finished Run's
/// required check stays `pending`); a redelivered message dropped because its
/// round is over or its verdict has changed (the rows that lose the answer).
#[tokio::test]
async fn a_status_that_changes_while_its_post_is_on_the_way_is_posted_again() {
    use StatusState::{Error, Failure, Pending, Success};
    const RUN: &str = "scarab/ci";
    const LANE: &str = "scarab/ci/advisory";
    #[derive(Debug, Clone, Copy)]
    enum Meanwhile {
        /// The Run finishes, its first posts on the way.
        Finishes,
        /// The Run is cancelled, its first posts on the way.
        IsCancelled,
        /// The Run had finished, and `scan` is rerun.
        IsRerun,
        /// The Run had finished, and `scan`, which failed, is retried.
        IsRetried,
    }
    use Meanwhile::*;
    for (held, meanwhile, answered, run_says, lane_says) in [
        (RUN, Finishes, true, Success, Failure),
        (LANE, Finishes, true, Success, Failure),
        (RUN, IsCancelled, true, Error, Error),
        (LANE, IsCancelled, true, Error, Error),
        (RUN, IsRerun, true, Pending, Pending),
        (LANE, IsRerun, true, Pending, Pending),
        (LANE, IsRetried, true, Pending, Pending),
        (RUN, Finishes, false, Success, Failure),
        (LANE, IsCancelled, false, Error, Error),
        (LANE, IsRerun, false, Pending, Pending),
    ] {
        let case = format!("{held} {meanwhile:?} answered: {answered}");
        let (w, runs) = pushed(&[(".scarab/ci.yaml", CI)]).await;
        let run = &runs[0];
        w.ticks(run, 3).await;
        if matches!(meanwhile, IsRerun | IsRetried) {
            w.finish(run).await;
        }

        let mut post = w.forge.hold_next_status(held);
        tokio::join!(w.drain_as("replica-a"), async {
            post.sent().await;
            match meanwhile {
                Finishes => w.finish(run).await,
                IsCancelled => w.cancel(run).await,
                IsRerun => w.rerun(run, "scan").await,
                IsRetried => w.retry(run, "scan").await,
            }
            w.drain_as("replica-b").await;
            assert_eq!(w.last(RUN), Some(run_says), "{case}: B posts the Run's");
            assert_eq!(w.last(LANE), Some(lane_says), "{case}: B posts the lane's");
            post.land(answered);
        });
        w.drain_as("replica-b").await;

        assert_eq!(w.last(RUN), Some(run_says), "{case}: {:?}", w.posted(RUN));
        assert_eq!(
            w.last(LANE),
            Some(lane_says),
            "{case}: {:?}",
            w.posted(LANE)
        );
        assert!(w.claimable().await.is_empty(), "{case}: a message is left");
    }
}

/// A replica's claims were taken for its whole batch, and its first post is
/// slow. The message being posted stays its own for as long as the post is on
/// the way; the ones behind it another replica may take, and then the first
/// leaves them alone.
/// Kills: no renewal before a post (the other replica retires the message,
/// and nothing is left to correct the late post if the first replica dies);
/// a post made for a message whose claim is lost.
#[tokio::test]
async fn a_replica_keeps_its_claim_while_it_posts_and_leaves_what_it_lost() {
    let (w, runs) = pushed(&[(".scarab/ci.yaml", CI)]).await;
    w.ticks(&runs[0], 3).await;
    let mut post = w.forge.hold_next_status("scarab/ci");
    tokio::join!(w.drain_as("replica-a"), async {
        post.sent().await;
        let free = w.claimable().await;
        assert!(
            !free.is_empty() && free.iter().all(|m| m.kind == CHECK_LANE_CHANGED),
            "only the messages behind the post: {free:?}"
        );
        w.drain_as("replica-b").await;
        assert_eq!(
            w.posted("scarab/ci/advisory"),
            [(StatusState::Pending, None)]
        );
        post.land(true);
    });
    assert_eq!(w.posted("scarab/ci"), [(StatusState::Pending, None)]);
    assert_eq!(
        w.posted("scarab/ci/advisory"),
        [(StatusState::Pending, None)],
        "replica A posts nothing for the message it lost"
    );
    assert!(w.claimable().await.is_empty());
}

/// Scarab gives up on launching `test`, and `scan` behind it never runs. The
/// Run ends dead-lettered, outside any scheduler pass that tells lanes, and
/// the lane's `pending` is followed by an end.
/// Kills: a lane left `pending` for good by a Run that ends outside `advance`.
#[tokio::test]
async fn a_run_given_up_on_ends_its_lanes() {
    let behind = r#"
name: ci
on:
  push: {}
steps:
  - { id: test, image: busybox, command: ["true"] }
  - { id: scan, image: busybox, command: ["true"], needs: [test], check_lane: advisory }
"#;
    let (w, runs) = pushed(&[(".scarab/ci.yaml", behind)]).await;
    let run = &runs[0];
    w.exec
        .fail_launches((0..MAX_DELIVERY_ATTEMPTS).map(|_| ExecError::Other("no API".into())));
    w.ticks(run, 2).await;
    w.drain().await;
    assert_eq!(w.last("scarab/ci/advisory"), Some(StatusState::Pending));
    w.ticks(run, MAX_DELIVERY_ATTEMPTS + 4).await;
    assert_eq!(w.status(run).await, RunStatus::DeadLettered);
    w.drain().await;
    assert_eq!(w.last("scarab/ci"), Some(StatusState::Failure));
    assert_eq!(w.last("scarab/ci/advisory"), Some(StatusState::Error));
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
    let (w, runs) = pushed(&[(".scarab/ci.yaml", CI), (".scarab/twin.yaml", TWIN)]).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(
        w.db.run_pipeline(&runs[0]).await.unwrap().as_deref(),
        Some("ci/advisory")
    );
    w.drain().await;
    assert_eq!(w.last("scarab/ci"), Some(StatusState::Failure));
}
