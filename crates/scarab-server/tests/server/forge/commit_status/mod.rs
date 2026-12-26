//! The commit statuses Runs post: a Run's own ([`posts`]), those of its Check
//! lanes ([`check_lanes`]), and whose status a name shows when several Runs
//! are on one commit ([`owner`]).
//!
//! [`World`] is what the last two share: the real engine and drain over
//! InMemoryDb, FakeExecutor and FakeForge.

use std::sync::Arc;

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    DbError, OutboxMessage, RunId, RunStatus, Scheduler, StepId, CHECK_LANE_CHANGED,
    REFUSAL_STATUS, RUN_STATUS_CHANGED,
};
use scarab_forge::{Event, RepoRef, Status, StatusState};
use scarab_server::{drain_forge_statuses, trigger_runs_from_event, AdmissionPorts};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryIdentities};

mod check_lanes;
mod owner;
mod posts;

/// The one commit every Run here is on: the head of branch `widget`.
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn push() -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        r#ref: "refs/heads/widget".into(),
        after: SHA.into(),
        message: "add the widget".into(),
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
    /// A repository with these Pipeline files.
    fn new(files: &[(&str, &str)]) -> Self {
        let mut forge = FakeForge::new().with_branch("widget", SHA);
        for (path, yaml) in files {
            forge = forge.with_file(*path, *yaml);
        }
        Self {
            forge,
            db: Arc::new(InMemoryDb::new()),
            clock: Arc::new(FakeClock::new(1_000)),
            exec: FakeExecutor::new(),
        }
    }

    /// The Runs `event` starts, one second after whatever came before it.
    async fn trigger(&self, event: &Event) -> Vec<RunId> {
        self.clock.advance(1_000);
        self.trigger_now(event).await
    }

    /// The Runs `event` starts, at the time of what came before it.
    async fn trigger_now(&self, event: &Event) -> Vec<RunId> {
        trigger_runs_from_event(
            &self.forge,
            self.db.as_ref(),
            self.clock.as_ref(),
            AdmissionPorts::governance(None),
            event,
        )
        .await
        .unwrap()
        .runs
    }

    async fn ticks(&self, run: &RunId, n: u32) {
        let sched = Scheduler::new(self.db.as_ref(), self.clock.as_ref(), &self.exec, "sched")
            .with_outbox_visibility_ms(0);
        for _ in 0..n {
            sched.tick(run).await.expect("tick");
        }
    }

    async fn status(&self, run: &RunId) -> RunStatus {
        self.db.run_status(run).await.unwrap().expect("the Run")
    }

    async fn rerun(&self, run: &RunId, step: &str) {
        self.clock.advance(1_000);
        let (db, clock) = (self.db.as_ref(), self.clock.as_ref());
        scarab_engine::rerun_step(db, clock, run, &StepId(step.into()), None)
            .await
            .expect("rerun");
    }

    async fn retry(&self, run: &RunId, step: &str) {
        self.clock.advance(1_000);
        let (db, clock) = (self.db.as_ref(), self.clock.as_ref());
        scarab_engine::retry_step(db, clock, run, &StepId(step.into()), None)
            .await
            .expect("retry");
    }

    /// One pass of the replica `owner`. Its claims lapse at once: any other
    /// replica may take a message it has not come to.
    async fn try_drain(&self, owner: &str) -> Result<usize, DbError> {
        drain_forge_statuses(
            &self.forge,
            &InMemoryIdentities::new(),
            self.db.as_ref(),
            owner,
            32,
            0,
            "http://scarab.test",
        )
        .await
    }

    async fn drain_as(&self, owner: &str) {
        self.try_drain(owner).await.unwrap();
    }

    /// Drain, and nothing is left to post.
    async fn drain(&self) {
        self.drain_as("drainer").await;
        let left = self.claimable().await;
        assert!(left.is_empty(), "a message is left: {left:?}");
    }

    /// The status messages a replica could take now.
    async fn claimable(&self) -> Vec<OutboxMessage> {
        let mut msgs = Vec::new();
        for kind in [RUN_STATUS_CHANGED, CHECK_LANE_CHANGED, REFUSAL_STATUS] {
            msgs.extend(
                self.db
                    .claim_outbox("probe", Some(kind), 100, 0)
                    .await
                    .unwrap(),
            );
        }
        msgs
    }

    /// The statuses posted so far under `context`, in order.
    fn statuses(&self, context: &str) -> Vec<Status> {
        let mut posted = self.forge.statuses_on(SHA);
        posted.retain(|s| s.context == context);
        posted
    }

    /// The state of the last status posted under `context`.
    fn last(&self, context: &str) -> Option<StatusState> {
        self.statuses(context).last().map(|s| s.state)
    }
}
