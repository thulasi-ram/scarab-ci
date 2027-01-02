//! A write Postgres committed and whose answer the server never got (ADR-0077
//! rank 3): the connection closes after the COMMIT and before its answer, and
//! the server cannot tell whether the COMMIT applied. The fault tier cannot
//! aim at one write, so this drives the real engine and the commit-status
//! drain over a [`PgCut`] proxy and loses the answer to each write once, one
//! Run per write.
//!
//! A write here is a COMMIT, or an INSERT, UPDATE or DELETE that ran outside a
//! transaction and changed a row. A `WITH` query that writes and ends in a
//! `SELECT`, run outside a transaction, is not counted and never loses its
//! answer: marking an Attempt's execution started is one.
//!
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{cancel_run_request, EventPayload, RunId, RunStatus, Scheduler, RUN_FINISHED};
use scarab_forge::{Event, RepoRef, StatusState};
use scarab_server::{drain_forge_statuses, trigger_runs_from_event, AdmissionPorts};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryIdentities, PgCut};

/// `scan` fails and turns its Check lane red, not the Run; `test` fails once
/// and its retry succeeds.
const CI: &str = r#"
name: ci
on:
  push: {}
concurrency: { group: ci, policy: queue }
steps:
  - { id: scan, image: busybox, command: ["true"], check_lane: advisory }
  - { id: test, image: busybox, command: ["true"], needs: [scan], retry: { max: 1 } }
"#;

/// Passes of the scheduler and the status drain a Run gets to settle in.
const ROUNDS: u32 = 40;

/// What a Run is taken through while the answer to one write is lost.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Work {
    /// From its first scheduler pass to `Succeeded`.
    Finish,
    /// From a cancel request, while `test` runs, to a stopped unit.
    Cancel,
}

/// What a Run left behind, for comparison with a Run nothing was lost in.
#[derive(Debug, PartialEq)]
struct Outcome {
    status: RunStatus,
    /// Every journalled event but `AttemptReadopted`, which says a unit was
    /// found again.
    journal: Vec<String>,
    /// How many messages tell a follow-up Pipeline that the Run finished.
    finished: i64,
    /// The last commit status of the Run and of its Check lane.
    ci: Option<StatusState>,
    advisory: Option<StatusState>,
    /// Every Attempt, as `step/attempt`.
    attempts: Vec<String>,
    /// The Attempts whose units were stopped.
    stopped: Vec<String>,
}

/// One migrated database, reached directly and through a [`PgCut`].
struct Shard {
    tdb: TestDb,
    direct: PostgresDb,
    cut: PgCut,
    through: PostgresDb,
}

impl Shard {
    async fn start() -> Option<Self> {
        let tdb = migrated_db().await?;
        let direct = PostgresDb::with_pool(tdb.pool.clone());
        direct.migrate().await.unwrap();
        // The throwaway database survives no crash, so a COMMIT need not
        // wait for the disk.
        sqlx::query(
            "DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET synchronous_commit = off', \
             current_database()); END $$",
        )
        .execute(&tdb.pool)
        .await
        .unwrap();
        let cut = PgCut::before(&tdb.url()).await;
        // One connection, so write n is the same write in every Run.
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect(cut.url())
            .await
            .expect("connect through the proxy");
        Some(Self {
            tdb,
            direct,
            cut,
            through: PostgresDb::with_pool(pool),
        })
    }

    fn pool(&self) -> &PgPool {
        &self.tdb.pool
    }

    /// Take a new Run through `work` and lose the answer to its `lose`-th
    /// write; 0 loses none.
    async fn drive(&self, work: Work, lose: u32) -> Outcome {
        let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI);
        let clock = FakeClock::new(1_000);
        let exec = FakeExecutor::new();
        let runs = trigger_runs_from_event(
            &forge,
            &self.direct,
            &clock,
            AdmissionPorts::governance(None),
            &push(work, lose),
        )
        .await
        .expect("create the Run")
        .runs;
        let [run] = &runs[..] else {
            panic!("one Run, not {runs:?}");
        };
        exec.settle(&unit(run, "scan/a1"), exited(137));
        match work {
            Work::Finish => {
                exec.settle(&unit(run, "test/a1"), exited(1));
                exec.settle(&unit(run, "test/a2"), ExecState::Succeeded);
            }
            Work::Cancel => {
                // Up to the point where `test` runs, with nothing lost.
                let test = ExecHandle(unit(run, "test/a1"));
                for _ in 0..ROUNDS {
                    if exec.launch_count(&test) > 0 {
                        break;
                    }
                    self.round(&self.direct, &forge, &clock, &exec).await;
                }
                assert!(exec.launch_count(&test) > 0, "`test` never ran");
            }
        }

        self.cut.arm(lose);
        if work == Work::Cancel {
            // A caller that got an error asks again.
            let mut errors = Vec::new();
            while let Err(e) = cancel_run_request(&self.through, &clock, run, None, None).await {
                errors.push(e.to_string());
                assert!(
                    errors.len() < 3,
                    "the cancel never went through: {errors:?}"
                );
            }
            self.assert_told(!errors.is_empty(), run, work, lose).await;
        }
        for round in 1.. {
            if work == Work::Cancel {
                // A unit that was stopped is gone when it is next polled.
                let test = unit(run, "test/a1");
                if exec.cancelled_handles().contains(&test) {
                    exec.kill(ExecHandle(test));
                }
            }
            self.let_claims_lapse().await;
            let lost_before = self.cut.lost().is_some();
            let failed = self.round(&self.through, &forge, &clock, &exec).await;
            if !lost_before {
                self.assert_told(failed, run, work, lose).await;
            }
            if self.settled(run).await {
                break;
            }
            assert!(
                round < ROUNDS,
                "{work:?}: the Run did not settle after losing write {lose}: {:?}; its outbox \
                 holds {:?}",
                self.cut.lost(),
                self.pending(run).await,
            );
        }
        self.outcome(run, &sha(work, lose), &forge, &exec).await
    }

    /// One pass of the scheduler and one of the status drain, as the driver
    /// makes them. Whether either reported an error.
    async fn round(
        &self,
        db: &PostgresDb,
        forge: &FakeForge,
        clock: &FakeClock,
        exec: &FakeExecutor,
    ) -> bool {
        let ticked = Scheduler::new(db, clock, exec, "sched")
            .with_outbox_visibility_ms(0)
            .tick_all()
            .await;
        let drained = drain_forge_statuses(
            forge,
            &InMemoryIdentities::new(),
            db,
            "drainer",
            32,
            0,
            "http://scarab.test",
        )
        .await;
        drained.is_err() || !ticked.is_ok_and(|isolated| isolated.is_empty())
    }

    /// Time passes: every claim on a message runs out, as when the caller
    /// that made it lost its connection and never came back to it.
    async fn let_claims_lapse(&self) {
        sqlx::query("UPDATE outbox SET claimed_until = 0 WHERE claimed_until > 0")
            .execute(self.pool())
            .await
            .unwrap();
    }

    /// If the answer was lost just now, the caller was told so: it got an
    /// error, or the scheduler counted a failed delivery of the message it
    /// was working on.
    async fn assert_told(&self, failed: bool, run: &RunId, work: Work, lose: u32) {
        let Some(lost) = self.cut.lost() else {
            return;
        };
        let counted: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM outbox WHERE run_id = $1 AND delivery_attempts > 0)",
        )
        .bind(&run.0)
        .fetch_one(self.pool())
        .await
        .unwrap();
        assert!(
            failed || counted,
            "{work:?}: nothing reported the lost answer to write {lose}: {lost}"
        );
    }

    /// The Run ended and no message of it waits for the scheduler or the
    /// status drain.
    async fn settled(&self, run: &RunId) -> bool {
        let status = self.direct.run_status(run).await.unwrap().unwrap();
        status.is_terminal() && self.pending(run).await.is_empty()
    }

    async fn pending(&self, run: &RunId) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT kind FROM outbox WHERE run_id = $1 AND kind <> $2 AND dispatched_at IS NULL
             ORDER BY id",
        )
        .bind(&run.0)
        // The follow-up drain takes these, and it does not run here.
        .bind(RUN_FINISHED)
        .fetch_all(self.pool())
        .await
        .unwrap()
    }

    async fn outcome(
        &self,
        run: &RunId,
        sha: &str,
        forge: &FakeForge,
        exec: &FakeExecutor,
    ) -> Outcome {
        let last = |context: &str| {
            let of_context = |s: &scarab_forge::Status| s.context == context;
            forge
                .statuses()
                .into_iter()
                .rfind(of_context)
                .map(|s| s.state)
        };
        let journal = self.direct.events(run).await.unwrap();
        let steps = self.direct.steps_of_run(run).await.unwrap();
        let finished =
            sqlx::query_scalar("SELECT count(*) FROM outbox WHERE run_id = $1 AND kind = $2")
                .bind(&run.0)
                .bind(RUN_FINISHED)
                .fetch_one(self.pool())
                .await
                .unwrap();
        let units = unit(run, "");
        let mut stopped: Vec<String> = exec
            .cancelled_handles()
            .iter()
            .map(|h| h.replace(&units, ""))
            .collect();
        // A stop whose answer was lost is asked for again.
        stopped.dedup();
        Outcome {
            status: self.direct.run_status(run).await.unwrap().unwrap(),
            journal: journal
                .iter()
                .filter(|e| !matches!(e.kind, EventPayload::AttemptReadopted { .. }))
                // The ids that differ from Run to Run.
                .map(|e| {
                    format!("{:?}", e.kind)
                        .replace(&run.0, "RUN")
                        .replace(sha, "SHA")
                })
                .collect(),
            finished,
            ci: last("scarab/ci"),
            advisory: last("scarab/ci/advisory"),
            attempts: steps
                .iter()
                .flat_map(|s| {
                    s.attempts
                        .iter()
                        .map(|a| format!("{}/{}", s.step.0, a.id.0))
                })
                .collect(),
            stopped,
        }
    }
}

/// Lose the answer to each write of `work` in turn, over `shards` databases
/// at once. Every Run must end as the one nothing was lost in, which is
/// returned; `None` without a test Postgres.
async fn lose_each_answer(work: Work, shards: u32) -> Option<Outcome> {
    let sweeps = (0..shards).map(|first| async move {
        let shard = Shard::start().await?;
        let undisturbed = shard.drive(work, 0).await;
        let writes = shard.cut.writes();
        assert!(writes > 0, "{work:?} wrote nothing");
        for n in (first + 1..=writes).step_by(shards as usize) {
            let outcome = shard.drive(work, n).await;
            let lost = shard
                .cut
                .lost()
                .unwrap_or_else(|| panic!("{work:?}: write {n} of {writes} never came"));
            assert_eq!(
                outcome, undisturbed,
                "{work:?}: losing the answer to write {n} of {writes} changed the Run: {lost}"
            );
        }
        shard.through.pool_for_tests().close().await;
        shard.tdb.cleanup().await;
        eprintln!("{work:?}: {writes} writes in a Run");
        Some(undisturbed)
    });
    futures::future::join_all(sweeps).await.pop().flatten()
}

/// Whichever write of a Run loses its answer, the Run ends as it would have:
/// no Attempt more, no event twice, no message left waiting, and the last
/// commit status of the Run and of its Check lane is each one's verdict.
#[tokio::test]
async fn a_run_ends_the_same_whichever_write_loses_its_answer() {
    let Some(ended) = lose_each_answer(Work::Finish, 4).await else {
        return;
    };
    assert_eq!(ended.status, RunStatus::Succeeded, "{ended:#?}");
    assert_eq!(ended.finished, 1);
    assert_eq!(ended.ci, Some(StatusState::Success));
    assert_eq!(ended.advisory, Some(StatusState::Failure));
    assert_eq!(ended.attempts, ["scan/a1", "test/a1", "test/a2"]);
    assert!(ended.stopped.is_empty(), "{ended:#?}");
}

/// Whichever write of a cancel loses its answer, the Run is cancelled once
/// and the unit that ran is stopped.
#[tokio::test]
async fn a_cancel_stops_the_unit_whichever_write_loses_its_answer() {
    let Some(ended) = lose_each_answer(Work::Cancel, 1).await else {
        return;
    };
    assert_eq!(ended.status, RunStatus::Cancelled, "{ended:#?}");
    assert_eq!(ended.ci, Some(StatusState::Error));
    assert_eq!(ended.advisory, Some(StatusState::Failure));
    assert_eq!(ended.stopped, ["test/a1"]);
}

fn push(work: Work, lose: u32) -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "app".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: sha(work, lose),
        message: "scan the image".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

/// A commit of its own for each Run.
fn sha(work: Work, lose: u32) -> String {
    format!("{:020x}{lose:020x}", work as u32 + 1)
}

/// The handle [`FakeExecutor`] gives the unit of `attempt` (`step/a1`).
fn unit(run: &RunId, attempt: &str) -> String {
    format!("fake://{}/{attempt}", run.0)
}

fn exited(code: i32) -> ExecState {
    ExecState::Failed {
        exit_code: Some(code),
        class: FailureClass::Step,
        cause: None,
    }
}
