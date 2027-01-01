//! Which Run's status a commit shows when several Runs of one pipeline are on
//! it (git-bug 899d10e): the one started, rerun or retried last. A Run of a
//! fork's code beside one of the repository's own code posts under a name of
//! its own. A refused Run takes its place in that order (git-bug d993241).

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{EventPayload, RunId, RunStatus, StepStatus};
use scarab_forge::{Event, StatusState};
use scarab_server::{trigger_is_fork_code, trigger_run_from_event, AdmissionPorts};

use super::{crash, push, repo, World, SHA};

use StatusState::{Failure, Pending, Success};

const CI: &str = r#"
name: ci
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

const WITH_LANE: &str = r#"
name: ci
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: scan, image: busybox, command: ["true"], check_lane: advisory }
"#;

/// [`CI`] with a step that says nothing of what it runs: it does not compile,
/// so every event it names is refused.
const BROKEN: &str = r#"
name: ci
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, needs: [nowhere] }
"#;

const FILE: &str = ".scarab/ci.yaml";
const NAME: &str = "scarab/ci";
const FORK_NAME: &str = "scarab/ci (fork)";
const LANE: &str = "scarab/ci/advisory";
const FORK_LANE: &str = "scarab/ci/advisory (fork)";

/// Pull request `number`, whose head is the commit [`push`] pushes: from the
/// branch `widget`, or from a fork.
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

impl World {
    /// The Run `event` starts, with its Steps launched.
    async fn start(&self, event: &Event) -> RunId {
        let runs = self.trigger(event).await;
        let [run] = &runs[..] else {
            panic!("one Run, not {runs:?}");
        };
        if let Event::PullRequest { fork, .. } = event {
            // A pull request whose branch the forge does not have at its head
            // runs as fork code whatever the event says.
            let record = self.db.run_trigger_record(run).await.unwrap().unwrap();
            let is_fork = trigger_is_fork_code(self.db.as_ref(), &record["trigger"]["event"]);
            assert_eq!(is_fork.await.unwrap(), *fork);
        }
        self.ticks(run, 3).await;
        assert_eq!(self.status(run).await, RunStatus::Running);
        run.clone()
    }

    /// `event` is refused, and the Pipeline file `then` is back after it.
    async fn refuse(&self, event: &Event, then: &str) {
        self.clock.advance(1_000);
        self.refuse_now(event, then).await;
    }

    async fn refuse_now(&self, event: &Event, then: &str) {
        self.forge.put_file(FILE, BROKEN);
        assert!(self.trigger_now(event).await.is_empty());
        self.forge.put_file(FILE, then);
    }

    /// The last post under `context` is a refusal's `failure`, which links the
    /// repository's page.
    fn assert_shows_a_refusal(&self, context: &str) {
        let posted = self.statuses(context);
        let last = posted.last().expect("a post");
        assert_eq!(last.state, Failure, "{context}: {posted:?}");
        assert_eq!(last.target_url, "http://scarab.test/acme/app", "{context}");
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

    /// What was posted under `context`, in order: the state, and the Run the
    /// status links.
    fn linked(&self, context: &str) -> Vec<(StatusState, RunId)> {
        self.statuses(context)
            .into_iter()
            .map(|s| {
                let run = s.target_url.rsplit('/').next().unwrap();
                (s.state, RunId(run.into()))
            })
            .collect()
    }

    fn assert_shows(&self, context: &str, state: StatusState, run: &RunId) {
        let posted = self.linked(context);
        let shown = posted.last();
        assert_eq!(shown, Some(&(state, run.clone())), "{context}: {posted:?}");
    }

    /// Nothing else was ever posted under `context`.
    fn assert_only(&self, context: &str, state: StatusState, run: &RunId) {
        let posted = self.linked(context);
        assert!(
            !posted.is_empty() && posted.iter().all(|p| *p == (state, run.clone())),
            "{context}: {posted:?}"
        );
    }
}

/// The ticket's case, with a push and a pull request on one commit: the newer
/// Run passes, and then the older one fails.
/// Kills: the last Run to END owning the name.
#[tokio::test]
async fn an_older_run_that_ends_later_leaves_the_newer_ones_status() {
    let w = World::new(&[(FILE, CI)]);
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
        w.linked(NAME).iter().all(|(state, _)| *state != Failure),
        "{:?}",
        w.linked(NAME)
    );
}

/// The older Run is rerun after both ended: the commit shows it again, first
/// `pending` and then its verdict.
/// Kills: the owner taken from the creation time alone.
#[tokio::test]
async fn a_rerun_takes_the_name_back() {
    let w = World::new(&[(FILE, CI)]);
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
        let w = World::new(&[(FILE, TWO)]);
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
/// never hears the answer and only the redelivery can. So does the drain of a
/// fork's Run, alone on the commit when it posted.
/// Kills: a read after the post that compares the poster's own Run only; a
/// fork Run's message that leaves the plain name alone beside an own-code Run.
#[tokio::test]
async fn a_late_post_of_a_run_that_lost_the_name_is_corrected() {
    for (first, second, answered) in [
        (push(), pull_request(7, false), true),
        (push(), pull_request(7, false), false),
        (pull_request(8, true), push(), true),
        (pull_request(8, true), push(), false),
    ] {
        let w = World::new(&[(FILE, CI)]);
        let older = w.start(&first).await;
        w.drain().await;
        w.end(&older, 1, crash()).await;
        let mut post = w.forge.hold_next_status(NAME);
        let ((), newer) = tokio::join!(w.drain_as("replica-a"), async {
            post.sent().await;
            let newer = w.start(&second).await;
            w.drain_as("replica-b").await;
            w.assert_shows(NAME, Pending, &newer);
            post.land(answered);
            newer
        });
        assert!(w.linked(NAME).contains(&(Failure, older.clone())));
        if !answered {
            w.assert_shows(NAME, Failure, &older);
            w.drain().await;
        }
        w.assert_shows(NAME, Pending, &newer);
        assert!(w.claimable().await.is_empty(), "answered: {answered}");
    }
}

/// A push repeated for one commit supersedes the Run before it, whose end is
/// told after the new Run's start.
/// Kills: the superseded Run's `error` left on the commit its successor runs
/// on.
#[tokio::test]
async fn a_superseded_run_leaves_its_successors_status() {
    let w = World::new(&[(FILE, CI)]);
    let older = w.start(&push()).await;
    w.drain().await;
    let newer = w.start(&push()).await;
    assert_eq!(w.status(&older).await, RunStatus::Cancelled);
    w.drain().await;
    let posted = w.linked(NAME);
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
    let w = World::new(&[(FILE, GUARDED)]);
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
        w.db.as_ref(),
        w.clock.as_ref(),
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
    let w = World::new(&[(FILE, CI)]);
    let older = w.start(&push()).await;
    let newer = w.start(&pull_request(7, false)).await;
    w.end(&newer, 1, ExecState::Succeeded).await;
    w.drain().await;
    let before = w.linked(NAME);

    w.end(&older, 1, crash()).await;
    w.db.fail_trigger_reads(&newer);
    w.try_drain("drainer").await.expect_err("the read failed");
    assert_eq!(w.linked(NAME), before);
    w.db.heal_run(&newer);
    assert!(!w.claimable().await.is_empty(), "the message waits");
    w.drain().await;
    w.assert_shows(NAME, Success, &newer);
}

/// Anyone may open a pull request from a fork whose head is a commit of the
/// repository. Its Run passes, and is rerun, and the `failure` of the
/// repository's own Run stands: the fork's Run posts under its own name.
/// Kills: the claim time compared across the two kinds of Run; a fork's Run
/// that posts nowhere.
#[tokio::test]
async fn a_fork_run_beside_an_own_code_run_posts_under_its_own_name() {
    let w = World::new(&[(FILE, CI)]);
    let own = w.start(&push()).await;
    w.end(&own, 1, crash()).await;
    let fork = w.start(&pull_request(8, true)).await;
    w.drain().await;
    w.assert_shows(FORK_NAME, Pending, &fork);
    w.end(&fork, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(FORK_NAME, Success, &fork);
    w.rerun(&fork, "build").await;
    w.drain().await;
    w.assert_shows(FORK_NAME, Pending, &fork);
    w.end(&fork, 2, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(FORK_NAME, Success, &fork);
    w.assert_only(NAME, Failure, &own);
}

/// A fork's Run has the plain name while it is alone, and gives it up to the
/// first Run of the repository's own code. It had ended by then, and is not
/// posted again.
/// Kills: a fork's Run alone on the commit that does not answer the check its
/// pull request needs; one that keeps the name it had.
#[tokio::test]
async fn an_own_code_run_takes_the_name_from_a_fork_run() {
    let w = World::new(&[(FILE, CI)]);
    let fork = w.start(&pull_request(8, true)).await;
    w.end(&fork, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_only(NAME, Success, &fork);
    let own = w.start(&push()).await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &own);
    w.end(&own, 1, crash()).await;
    w.drain().await;
    w.assert_shows(NAME, Failure, &own);
    assert!(w.linked(FORK_NAME).is_empty());
}

/// Between Runs of fork code the last one started or rerun has the name, the
/// plain one and then the fork one.
/// Kills: the first fork Run found keeping it; a Rerun that claims nothing
/// because the Run is a fork's.
#[tokio::test]
async fn the_last_claim_wins_between_fork_runs() {
    let w = World::new(&[(FILE, CI)]);
    let first = w.start(&pull_request(8, true)).await;
    let second = w.start(&pull_request(9, true)).await;
    w.end(&second, 1, ExecState::Succeeded).await;
    w.end(&first, 1, crash()).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &second);
    w.rerun(&first, "build").await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &first);

    w.start(&push()).await;
    w.rerun(&second, "build").await;
    w.end(&first, 2, crash()).await;
    w.drain().await;
    w.assert_only(FORK_NAME, Pending, &second);
}

/// The own-code Run is behind more fork Runs than the drain reads at a time.
/// Kills: the newest fork Run taken for the owner after the first page.
#[tokio::test]
async fn an_own_code_run_keeps_the_name_behind_many_fork_runs() {
    let w = World::new(&[(FILE, CI)]);
    let own = w.start(&push()).await;
    w.end(&own, 1, crash()).await;
    w.drain().await;
    // A page is 32 Runs.
    for number in 100..133 {
        assert_eq!(w.trigger(&pull_request(number, true)).await.len(), 1);
    }
    let last = w.start(&pull_request(200, true)).await;
    w.end(&last, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_only(NAME, Failure, &own);
    w.assert_shows(FORK_NAME, Success, &last);
}

/// A follow-up builds the commit of the Run it follows. One that follows a
/// fork's Run is fork code, though its own trigger says nothing of a fork.
/// Kills: the fork flag read from the Run's own trigger.
#[tokio::test]
async fn a_follow_up_of_a_fork_run_is_a_fork_run() {
    const LINT: &str = r#"
name: lint
on:
  pull_request: {}
steps:
  - { id: lint, image: busybox, command: ["true"] }
"#;
    const AFTER_LINT: &str = r#"
name: ci
on:
  push: {}
  upstream: { pipeline: lint }
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[(FILE, AFTER_LINT), (".scarab/lint.yaml", LINT)]);
    let own = w.start(&push()).await;
    w.end(&own, 1, crash()).await;
    let lint = w.start(&pull_request(8, true)).await;
    // The server starts no follow-up of a fork's Run today; one recorded
    // earlier can still post.
    let follow_up = w
        .start(&Event::Upstream {
            repo: repo(),
            run: lint.0,
            generation: 0,
            pipeline: "lint".into(),
            status: "succeeded".into(),
            r#ref: "refs/pull/8/head".into(),
            sha: SHA.into(),
            actor: String::new(),
            chain: vec!["lint".into()],
            allowed_failures: Vec::new(),
            skipped_by_condition: Vec::new(),
            skipped_by_condition_truncated: false,
            check_lanes: Default::default(),
            rerun_by: Vec::new(),
        })
        .await;
    w.end(&follow_up, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_only(NAME, Failure, &own);
    w.assert_shows(FORK_NAME, Success, &follow_up);
}

/// The fork's Run has a Check lane that the repository's own Run has not: its
/// verdict goes under the fork name, whichever of the two started first.
/// Kills: the lane of a fork's Run posted under the plain name because no
/// own-code Run has it (a required check that only fork code passed).
#[tokio::test]
async fn a_lane_only_a_fork_run_has_is_posted_under_the_fork_name() {
    for own_first in [true, false] {
        let w = World::new(&[(FILE, CI)]);
        if own_first {
            w.start(&push()).await;
        }
        w.forge.put_file(FILE, WITH_LANE);
        let fork = w.start(&pull_request(8, true)).await;
        w.drain().await;
        if !own_first {
            w.assert_only(LANE, Pending, &fork);
            w.forge.put_file(FILE, CI);
            w.start(&push()).await;
        }
        let before = w.linked(LANE);
        w.settle(&fork, "scan", 1, ExecState::Succeeded);
        w.end(&fork, 1, ExecState::Succeeded).await;
        w.drain().await;
        w.assert_shows(FORK_LANE, Success, &fork);
        assert_eq!(w.linked(LANE), before, "own_first: {own_first}");
        assert_eq!(before.is_empty(), own_first);
    }
}

/// The older Run's Check lane settles after the newer Run's. A newer Run with
/// that lane shows its own verdict there; without it, the older one's stands,
/// as nobody else will ever post there.
/// Kills: a lane posted for the Run its message names; a lane that no Run
/// posts because the owner of the Run's own name has none.
#[tokio::test]
async fn a_check_lane_shows_the_newest_run_that_has_it() {
    for newer_has_it in [true, false] {
        let w = World::new(&[(FILE, WITH_LANE)]);
        let older = w.start(&push()).await;
        if !newer_has_it {
            w.forge.put_file(FILE, CI);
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

/// The ticket's case (git-bug d993241): the push has a Run on the commit, the
/// pull request is refused, and the Run then passes. What starts after the
/// refusal takes the name: a new Run, and a Rerun of the Run from before it.
/// Kills: a Run's `success` over a refusal that came later; a refusal nothing
/// can clear.
#[tokio::test]
async fn a_refusal_stands_until_a_later_start() {
    let w = World::new(&[(FILE, CI)]);
    let before = w.start(&push()).await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &before);
    w.refuse(&pull_request(8, false), CI).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
    w.end(&before, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);

    let after = w.start(&pull_request(8, false)).await;
    w.end(&after, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &after);

    w.refuse(&pull_request(9, false), CI).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
    w.rerun(&before, "build").await;
    w.end(&before, 2, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &before);
    assert!(w.statuses(FORK_NAME).is_empty());
}

/// The refusal's message is still on the outbox when a Run starts after it.
/// Kills: a refusal that posts itself whatever stands.
#[tokio::test]
async fn a_late_refusal_message_posts_the_run_that_came_after_it() {
    let w = World::new(&[(FILE, CI)]);
    w.refuse(&push(), CI).await;
    let run = w.start(&pull_request(8, false)).await;
    w.end(&run, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_only(NAME, Success, &run);
}

/// Kills: a `success` that wins a tie.
#[tokio::test]
async fn of_a_run_and_a_refusal_at_one_time_the_refusal_stands() {
    let w = World::new(&[(FILE, CI)]);
    let run = w.start(&push()).await;
    w.refuse_now(&pull_request(8, false), CI).await;
    w.end(&run, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
}

/// Anyone can open a pull request from a fork that is refused: beside a Run of
/// the repository's own code it says so under the fork's name. Alone on the
/// commit it has the plain name, until an own-code Run starts.
/// Kills: a fork's refusal over the status of an own-code Run; one that is
/// posted nowhere.
#[tokio::test]
async fn a_fork_refusal_leaves_an_own_code_runs_status() {
    let w = World::new(&[(FILE, CI)]);
    w.refuse(&pull_request(8, true), CI).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
    assert!(w.statuses(FORK_NAME).is_empty());

    let own = w.start(&push()).await;
    w.end(&own, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &own);
    w.refuse(&pull_request(9, true), CI).await;
    w.drain().await;
    w.assert_shows(NAME, Success, &own);
    w.assert_shows_a_refusal(FORK_NAME);
}

/// The repository's own push was refused, and a fork's Run passes on the same
/// commit, with a Check lane.
/// Kills: a fork's pass over the refusal of the repository's own code, on the
/// Run's name or a lane's; a refusal shown under a lane's name.
#[tokio::test]
async fn a_fork_run_leaves_the_refusal_of_own_code() {
    let w = World::new(&[(FILE, WITH_LANE)]);
    w.refuse(&push(), WITH_LANE).await;
    let fork = w.start(&pull_request(8, true)).await;
    w.settle(&fork, "scan", 1, ExecState::Succeeded);
    w.end(&fork, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
    w.assert_shows(FORK_NAME, Success, &fork);
    w.assert_shows(FORK_LANE, Success, &fork);
    assert!(w.statuses(LANE).is_empty());

    // Not even a Rerun clears it; a Run of the repository's own code does.
    w.rerun(&fork, "build").await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
    w.assert_shows(FORK_NAME, Pending, &fork);
    let own = w.start(&push()).await;
    w.drain().await;
    w.assert_shows(NAME, Pending, &own);
}

/// The own-code Run and the refusal after it are behind more fork Runs than the
/// drain reads at a time.
/// Kills: a refusal compared with the Runs of the first page only.
#[tokio::test]
async fn a_refusal_stands_behind_many_fork_runs() {
    let w = World::new(&[(FILE, CI)]);
    let own = w.start(&push()).await;
    w.refuse(&pull_request(8, false), CI).await;
    // A page is 32 Runs.
    for number in 100..133 {
        assert_eq!(w.trigger(&pull_request(number, true)).await.len(), 1);
    }
    w.end(&own, 1, ExecState::Succeeded).await;
    w.drain().await;
    w.assert_shows_a_refusal(NAME);
}
