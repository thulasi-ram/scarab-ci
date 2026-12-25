//! Which Run's status a commit shows when several Runs of one pipeline are on
//! it (git-bug 899d10e): the one started, rerun or retried last, and never a
//! Run of a fork's code over one of the repository's own. Real engine and
//! drain over InMemoryDb, FakeExecutor and FakeForge.

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{EventPayload, RunId, RunStatus, Scheduler, StepId, StepStatus};
use scarab_forge::{Event, RepoRef, StatusState};
use scarab_server::{
    drain_forge_statuses, trigger_run_from_event, trigger_runs_from_event, AdmissionPorts,
};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryIdentities};

use StatusState::{Failure, Pending, Success};

const CI: &str = r#"
name: ci
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

const NAME: &str = "scarab/ci";
const LANE: &str = "scarab/ci/advisory";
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

/// Pull request `number`, whose head is the commit [`push`] pushes.
fn pull_request(number: u64, fork: bool) -> Event {
    Event::PullRequest {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        number,
        head: SHA.into(),
        title: "feat: the widget".into(),
        base: "main".into(),
        head_branch: "widget".into(),
        fork,
    }
}

fn crash() -> ExecState {
    ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    }
}

struct World {
    forge: FakeForge,
    db: InMemoryDb,
    clock: FakeClock,
    exec: FakeExecutor,
}

impl World {
    fn new(pipeline: &str) -> Self {
        Self {
            forge: FakeForge::new().with_file(".scarab/ci.yaml", pipeline),
            db: InMemoryDb::new(),
            clock: FakeClock::new(1_000),
            exec: FakeExecutor::new(),
        }
    }

    /// The Run `event` starts, one second after whatever came before it, with
    /// its Steps launched.
    async fn start(&self, event: &Event) -> RunId {
        self.clock.advance(1_000);
        let runs = trigger_runs_from_event(
            &self.forge,
            &self.db,
            &self.clock,
            AdmissionPorts::governance(None),
            event,
        )
        .await
        .unwrap()
        .runs;
        let [run] = &runs[..] else {
            panic!("one Run, not {runs:?}");
        };
        self.ticks(run, 3).await;
        assert_eq!(self.status(run).await, RunStatus::Running);
        run.clone()
    }

    async fn ticks(&self, run: &RunId, n: u32) {
        let sched =
            Scheduler::new(&self.db, &self.clock, &self.exec, "sched").with_outbox_visibility_ms(0);
        for _ in 0..n {
            sched.tick(run).await.expect("tick");
        }
    }

    async fn status(&self, run: &RunId) -> RunStatus {
        self.db.run_status(run).await.unwrap().expect("the Run")
    }

    /// End attempt `attempt` of `step` in `outcome` when it is next polled.
    fn settle(&self, run: &RunId, step: &str, attempt: u32, outcome: ExecState) {
        self.exec
            .settle(&format!("fake://{}/{step}/a{attempt}", run.0), outcome);
    }

    /// End `build`, and with it `run`, in `outcome`.
    async fn end(&self, run: &RunId, attempt: u32, outcome: ExecState) {
        self.settle(run, "build", attempt, outcome);
        self.ticks(run, 10).await;
        assert!(self.status(run).await.is_terminal());
    }

    async fn rerun(&self, run: &RunId, step: &str) {
        self.clock.advance(1_000);
        scarab_engine::rerun_step(&self.db, &self.clock, run, &StepId(step.into()), None)
            .await
            .expect("rerun");
    }

    async fn retry(&self, run: &RunId, step: &str) {
        self.clock.advance(1_000);
        scarab_engine::retry_step(&self.db, &self.clock, run, &StepId(step.into()), None)
            .await
            .expect("retry");
    }

    /// One pass of the replica `owner`, whose claims lapse at once.
    async fn drain_as(&self, owner: &str) -> Result<usize, scarab_engine::DbError> {
        drain_forge_statuses(
            &self.forge,
            &InMemoryIdentities::new(),
            &self.db,
            owner,
            32,
            0,
            "http://scarab.test",
        )
        .await
    }

    /// Drain, and nothing is left to post.
    async fn drain(&self) {
        self.drain_as("drainer").await.unwrap();
        assert!(!self.left().await, "a message is left");
    }

    /// Whether a status message waits for a replica.
    async fn left(&self) -> bool {
        for kind in [
            scarab_engine::RUN_STATUS_CHANGED,
            scarab_engine::CHECK_LANE_CHANGED,
        ] {
            let claimed = self.db.claim_outbox("probe", Some(kind), 100, 0).await;
            if !claimed.unwrap().is_empty() {
                return true;
            }
        }
        false
    }

    /// What was posted under `context`, in order: the state, and the Run the
    /// status links.
    fn posted(&self, context: &str) -> Vec<(StatusState, RunId)> {
        self.forge
            .statuses_on(SHA)
            .into_iter()
            .filter(|s| s.context == context)
            .map(|s| {
                let run = s.target_url.rsplit('/').next().unwrap();
                (s.state, RunId(run.into()))
            })
            .collect()
    }

    fn assert_shows(&self, context: &str, state: StatusState, run: &RunId) {
        let posted = self.posted(context);
        assert_eq!(posted.last(), Some(&(state, run.clone())), "{posted:?}");
    }
}

/// The ticket's case, with a push and a pull request on one commit: the newer
/// Run passes, and then the older one fails.
/// Kills: the last Run to END owning the name.
#[tokio::test]
async fn an_older_run_that_ends_later_leaves_the_newer_ones_status() {
    let w = World::new(CI);
    let older = w.start(&push()).await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &older);
    let newer = w.start(&pull_request(7, false)).await;
    w.end(&newer, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.end(&older, 1, crash()).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &newer);
    assert!(
        w.posted(NAME).iter().all(|(state, _)| *state != Failure),
        "{:?}",
        w.posted(NAME)
    );
}

/// The older Run is rerun after both ended: the commit shows it again, first
/// `pending` and then its verdict.
/// Kills: the owner taken from the creation time alone.
#[tokio::test]
async fn a_rerun_takes_the_name_back() {
    let w = World::new(CI);
    let older = w.start(&push()).await;
    w.end(&older, 1, crash()).await;
    let newer = w.start(&pull_request(7, false)).await;
    w.end(&newer, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &newer);

    w.rerun(&older, "build").await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &older);
    w.end(&older, 2, crash()).await;
    w.drain().await;
    w.assert_shows(NAME, Failure, &older);
}

/// A Step of the older Run is rerun, or retried, while that Run still goes on:
/// its status does not change, and the commit shows its `pending` at once.
/// Kills: no message with the claim (the newer Run's `success` stands, and a
/// merge goes through, until the older Run ends).
#[tokio::test]
async fn a_claim_by_a_run_that_still_goes_on_is_posted_at_once() {
    const TWO: &str = r#"
name: ci
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: slow, image: busybox, command: ["true"] }
"#;
    for (ended, retried) in [(ExecState::Succeeded, false), (crash(), true)] {
        let w = World::new(TWO);
        let older = w.start(&push()).await;
        w.settle(&older, "build", 1, ended);
        w.ticks(&older, 5).await;
        let newer = w.start(&pull_request(7, false)).await;
        w.settle(&newer, "slow", 1, ExecState::Succeeded);
        w.end(&newer, 1, ExecState::Succeeded).await;
        w.drain().await;
        w.assert_shows(NAME, Success, &newer);

        assert_eq!(w.status(&older).await, RunStatus::Running);
        if retried {
            w.retry(&older, "build").await;
        } else {
            w.rerun(&older, "build").await;
        }
        w.drain().await;
        w.assert_shows(NAME, Pending, &older);
    }
}

/// The older Run's `failure` is on its way to a slow forge while a newer Run
/// starts and another replica posts for it; the `failure` lands last. The
/// drain that sent it posts the newer Run's `pending` over it, also when it
/// never hears the answer and only the redelivery can.
/// Kills: a read after the post that compares the poster's own Run only.
#[tokio::test]
async fn a_late_post_of_a_run_that_lost_the_name_is_corrected() {
    for answered in [true, false] {
        let w = World::new(CI);
        let older = w.start(&push()).await;
        w.drain().await;
        w.end(&older, 1, crash()).await;
        let mut post = w.forge.hold_next_status(NAME);
        let (sent, newer) = tokio::join!(w.drain_as("replica-a"), async {
            post.sent().await;
            let newer = w.start(&pull_request(7, false)).await;
            w.drain_as("replica-b").await.unwrap();
            w.assert_shows(NAME, Pending, &newer);
            post.land(answered);
            newer
        });
        sent.unwrap();
        assert!(w.posted(NAME).contains(&(Failure, older.clone())));
        if !answered {
            w.assert_shows(NAME, Failure, &older);
            w.drain().await;
        }
        w.assert_shows(NAME, Pending, &newer);
        assert!(!w.left().await, "answered: {answered}");
    }
}

/// A push repeated for one commit supersedes the Run before it, whose end is
/// told after the new Run's start.
/// Kills: the superseded Run's `error` left on the commit its successor runs
/// on.
#[tokio::test]
async fn a_superseded_run_leaves_its_successors_status() {
    let w = World::new(CI);
    let older = w.start(&push()).await;
    w.drain().await;
    let newer = w.start(&push()).await;
    assert_eq!(w.status(&older).await, RunStatus::Cancelled);
    w.drain().await;
    let posted = w.posted(NAME);
    assert_eq!(posted[0], (Pending, older));
    assert!(
        posted[1..].iter().all(|p| *p == (Pending, newer.clone())) && posted.len() > 1,
        "{posted:?}"
    );
}

/// A Run whose creation failed was started like any other: its `failure`
/// covers the `success` of the Run before it.
/// Kills: a Run left out for good because it is still marked `creating`.
#[tokio::test]
async fn a_run_that_failed_in_creation_owns_the_name() {
    const GUARDED: &str = r#"
name: ci
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: ship, image: busybox, command: ["true"], when: "event.branch == 'main'" }
"#;
    let w = World::new(GUARDED);
    let older = w.start(&push()).await;
    w.end(&older, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &older);

    w.clock.advance(1_000);
    w.db.fail_next_event_append(|p| {
        matches!(
            p,
            EventPayload::StepTransitioned {
                to: StepStatus::Skipped,
                ..
            }
        )
    });
    let created = trigger_run_from_event(
        &w.forge,
        &w.db,
        &w.clock,
        AdmissionPorts::governance(None),
        &push(),
    )
    .await;
    assert!(created.is_err(), "the crash was injected");
    let runs = w.db.list_runs(10).await.unwrap();
    let broken = runs.into_iter().find(|r| r.run != older).unwrap().run;
    assert_eq!(w.status(&broken).await, RunStatus::Failed);
    w.drain().await;
    w.assert_shows(NAME, Failure, &broken);
}

/// The store cannot say whose code the newer Run builds: nothing is posted,
/// and the message waits.
/// Kills: a read error taken for "no other Run" (the older Run's `failure`
/// covers the newer one's `success`, and no message is left to correct it).
#[tokio::test]
async fn a_status_waits_while_its_owner_cannot_be_read() {
    let w = World::new(CI);
    let older = w.start(&push()).await;
    let newer = w.start(&pull_request(7, false)).await;
    w.end(&newer, 1, ExecState::Succeeded).await;
    w.drain().await;
    let before = w.posted(NAME);

    w.end(&older, 1, crash()).await;
    w.db.fail_trigger_reads(&newer);
    w.drain_as("drainer").await.expect_err("the read failed");
    assert_eq!(w.posted(NAME), before);
    w.db.heal_run(&newer);
    assert!(w.left().await, "the message waits");
    w.drain().await;
    w.assert_shows(NAME, Success, &newer);
}

/// Anyone may open a pull request from a fork whose head is a commit of the
/// repository. Its Run passes, and is rerun, and the `failure` of the
/// repository's own Run stands: the fork's Run posts nothing.
/// Kills: the claim time compared across the two kinds of Run.
#[tokio::test]
async fn a_fork_run_never_takes_the_name_from_an_own_code_run() {
    let w = World::new(CI);
    let own = w.start(&push()).await;
    w.end(&own, 1, crash()).await;
    let fork = w.start(&pull_request(8, true)).await;
    w.drain().await;
    w.end(&fork, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.rerun(&fork, "build").await;
    w.drain().await;
    w.end(&fork, 2, ExecState::Succeeded).await;
    w.drain().await;
    let posted = w.posted(NAME);
    assert!(
        !posted.is_empty() && posted.iter().all(|p| *p == (Failure, own.clone())),
        "{posted:?}"
    );
}

/// A fork's Run has the name while it is alone, and gives it up to the first
/// Run of the repository's own code.
/// Kills: a fork's Run that never posts; one that keeps the name it had.
#[tokio::test]
async fn an_own_code_run_takes_the_name_from_a_fork_run() {
    let w = World::new(CI);
    let fork = w.start(&pull_request(8, true)).await;
    w.end(&fork, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &fork);
    let own = w.start(&push()).await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &own);
    w.end(&own, 1, crash()).await;
    w.drain().await;
    w.assert_shows(NAME, Failure, &own);
}

/// Between Runs of fork code the last one started or rerun has the name.
/// Kills: the first fork Run found keeping it; a Rerun that claims nothing
/// because the Run is a fork's.
#[tokio::test]
async fn the_last_claim_wins_between_fork_runs() {
    let w = World::new(CI);
    let first = w.start(&pull_request(8, true)).await;
    let second = w.start(&pull_request(9, true)).await;
    w.end(&second, 1, ExecState::Succeeded).await;
    w.end(&first, 1, crash()).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &second);
    w.rerun(&first, "build").await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &first);
}

/// The older Run's Check lane settles after the newer Run's. A newer Run with
/// that lane shows its own verdict there; without it, the older one's stands,
/// as nobody else will ever post there.
/// Kills: a lane posted for the Run its message names; a lane that no Run
/// posts because the owner of the Run's own name has none.
#[tokio::test]
async fn a_check_lane_shows_the_newest_run_that_has_it() {
    const WITH_LANE: &str = r#"
name: ci
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: scan, image: busybox, command: ["true"], check_lane: advisory }
"#;
    for newer_has_it in [true, false] {
        let w = World::new(WITH_LANE);
        let older = w.start(&push()).await;
        if !newer_has_it {
            w.forge.put_file(".scarab/ci.yaml", CI);
        }
        let newer = w.start(&pull_request(7, false)).await;
        w.settle(&newer, "scan", 1, ExecState::Succeeded);
        w.end(&newer, 1, ExecState::Succeeded).await;
        w.drain().await;
        w.settle(&older, "scan", 1, crash());
        w.end(&older, 1, ExecState::Succeeded).await;
        w.drain().await;
        w.assert_shows(NAME, Success, &newer);
        if newer_has_it {
            w.assert_shows(LANE, Success, &newer);
        } else {
            w.assert_shows(LANE, Failure, &older);
        }
    }
}
