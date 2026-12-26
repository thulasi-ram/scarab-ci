//! A Rerun, a Retry and a cancel are each one store commit, and every
//! writer that ends a Run checks the Run's intervention count
//! (git-bug 05a9dc5, 9e01721). Each test puts a second writer inside the
//! first one's window between its reads and its commit, through the
//! in-memory store's interleave hook, and checks that neither is lost.
//!
//! The plain Run: `build` → `test`; `test` uses the shared service `db`.

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    cancel_run_request, reject_gate, release_gate, rerun_step_widened, retry_step_widened, Attempt,
    AttemptId, AttemptOutcome, Clock, Db, EventKind, EventPayload, Executor, FailureKind,
    GateRejection, RerunError, RunId, RunStatus, Scheduler, StepId, StepSpec, StepStatus,
    Timestamp, EVENT_VERSION,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};
use serde_json::json;
use std::sync::Arc;

use StepStatus::{Failed, Pending, Succeeded};

fn id(s: &str) -> StepId {
    StepId(s.into())
}

fn run_id() -> RunId {
    RunId("run-1".into())
}

fn spec_using(uses: &[&str]) -> StepSpec {
    serde_json::from_value(json!({
        "image": "busybox", "command": ["true"], "env": [], "uses": uses
    }))
    .unwrap()
}

fn failed() -> ExecState {
    ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    }
}

struct World {
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    exec: Arc<FakeExecutor>,
}

impl World {
    fn new() -> Self {
        Self {
            db: Arc::new(InMemoryDb::new()),
            clock: Arc::new(FakeClock::new(1_000)),
            exec: Arc::new(FakeExecutor::new()),
        }
    }

    fn sched(&self) -> Scheduler<'_> {
        Scheduler::new(
            &*self.db as &dyn Db,
            &*self.clock as &dyn Clock,
            &*self.exec as &dyn Executor,
            "drv",
        )
        .with_outbox_visibility_ms(0)
    }

    async fn tick(&self) {
        self.sched().tick(&run_id()).await.unwrap();
    }

    async fn tick_to_end(&self) {
        for _ in 0..20 {
            if self.status().await.is_terminal() {
                return;
            }
            self.tick().await;
        }
    }

    async fn status(&self) -> RunStatus {
        self.db.run_status(&run_id()).await.unwrap().unwrap()
    }

    async fn step(&self, step: &str) -> scarab_engine::StepRun {
        self.db
            .steps_of_run(&run_id())
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step.0 == step)
            .unwrap()
    }

    /// The shared services launched and not torn down since.
    fn live_services(&self) -> Vec<String> {
        let gone = self.exec.torn_down_services();
        self.exec
            .launched_services()
            .into_iter()
            .filter(|h| !gone.contains(h))
            .collect()
    }

    fn ready(&self, take: i64) {
        self.exec
            .mark_service_ready(&FakeExecutor::service_handle("run-1", take, "db"));
    }

    /// Run `hook` at the start of the next call of `method`.
    fn inside<F, Fut>(&self, method: &'static str, hook: F)
    where
        F: FnOnce(Arc<InMemoryDb>, Arc<FakeClock>, Arc<FakeExecutor>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (d, c, e) = (self.db.clone(), self.clock.clone(), self.exec.clone());
        self.db
            .interleave_before_next(method, Box::new(move || Box::pin(hook(d, c, e))));
    }

    async fn rerun(&self, step: &str) -> Result<scarab_engine::RerunPlan, RerunError> {
        rerun_step_widened(
            &*self.db,
            &*self.clock,
            None,
            &run_id(),
            &id(step),
            None,
            None,
        )
        .await
    }

    async fn events_where(&self, f: fn(&EventPayload) -> bool) -> usize {
        self.db
            .events(&run_id())
            .await
            .unwrap()
            .iter()
            .filter(|e| f(&e.kind))
            .count()
    }

    /// The plain Run created, with its IR (plus `extra` at the top level),
    /// its Run started in the journal and Running.
    async fn create(&self, extra: serde_json::Value) {
        let mut ir = json!({
            "ir_version": 2,
            "services": [{ "name": "db", "image": "postgres:16" }],
            "steps": [
                { "id": "build", "image": "busybox" },
                { "id": "test", "image": "busybox", "needs": ["build"], "uses": ["db"] }
            ],
        });
        for (k, v) in extra.as_object().into_iter().flatten() {
            ir[k] = v.clone();
        }
        self.create_with(ir, &["db"]).await;
    }

    /// A Run of `ir` (`build` → `test`, `test` using `test_uses`), started
    /// and Running.
    async fn create_with(&self, ir: serde_json::Value, test_uses: &[&str]) {
        let run = run_id();
        self.db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
        self.db.store_run_ir(&run, &ir).await.unwrap();
        self.db
            .create_step_run(
                &run,
                &id("build"),
                Some(&spec_using(&[])),
                &[],
                Timestamp(0),
            )
            .await
            .unwrap();
        self.db
            .create_step_run(
                &run,
                &id("test"),
                Some(&spec_using(test_uses)),
                &[id("build")],
                Timestamp(0),
            )
            .await
            .unwrap();
        self.db
            .append_event(&EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::RunTransitioned {
                    from: RunStatus::Pending,
                    to: RunStatus::Running,
                },
                at: Timestamp(0),
            })
            .await
            .unwrap();
        self.db.seed_run(&run, RunStatus::Running);
    }

    /// The plain Run ticked until `test` fails and the Run settles
    /// `Failed`, its `db` (take 1) torn down.
    async fn settled(&self) {
        self.create(json!({})).await;
        self.ready(1);
        self.exec.script_outcome(ExecState::Succeeded);
        self.exec.script_outcome(failed());
        self.tick_to_end().await;
        assert_eq!(self.status().await, RunStatus::Failed);
        assert!(self.live_services().is_empty());
    }

    /// The plain Run still `Running` with every Step terminal (`build`
    /// Succeeded, `test` Failed), its `db` (take 1) launched and Ready: the
    /// next pass settles it.
    async fn about_to_settle(&self) {
        self.create(json!({})).await;
        let run = run_id();
        self.db
            .record_step_transition(&run, &id("build"), Pending, Succeeded)
            .await
            .unwrap();
        self.db
            .record_step_transition(&run, &id("test"), Pending, Failed)
            .await
            .unwrap();
        self.ready(1);
        self.sched().reconcile_services(&run).await.unwrap();
        self.sched().reconcile_services(&run).await.unwrap();
        assert_eq!(self.live_services().len(), 1);
    }
}

/// (i) A pass lands inside a Rerun of a settled Run, between the Rerun's
/// reads and its commit. The Run is still settled then, so the pass only
/// tears down the services of the Takes it had; it changes nothing the
/// Rerun read, the Rerun's one commit reopens the Run with `test` re-armed
/// and a new Take, and the Run reaches a verdict. (Where a writer inside
/// the window does change what the Rerun read, it plans again: (v), (vii).)
/// Kills: a pass on a settled Run that settles, tears down or re-arms
/// anything the Rerun is about to write, which loses the Rerun (05a9dc5).
#[tokio::test]
async fn a_pass_inside_a_rerun_of_a_settled_run_leaves_the_rerun_whole() {
    let w = World::new();
    w.settled().await;
    w.inside("commit_intervention", |d, c, e| async move {
        Scheduler::new(&*d, &*c, &*e, "drv")
            .tick(&run_id())
            .await
            .unwrap();
    });
    w.rerun("test").await.unwrap();
    assert!(!w.db.interleave_armed(), "the pass ran inside the Rerun");
    assert_eq!(w.status().await, RunStatus::Running);
    assert_eq!(w.step("test").await.status, Pending);

    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    assert_eq!(w.step("test").await.attempts.len(), 2, "test ran again");
}

/// (ii) A Rerun commits inside a settle, between the settle's reads and its
/// commit. The settle loses and the Run goes on to run the Rerun's target.
/// Kills: a settle that commits `Failed` over a Rerun it did not see.
#[tokio::test]
async fn a_rerun_inside_a_settle_keeps_the_run_going() {
    let w = World::new();
    w.about_to_settle().await;
    w.inside("commit_run_transition", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("test"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the settle");
    assert_eq!(w.status().await, RunStatus::Running);

    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    assert_eq!(w.step("test").await.attempts.len(), 1, "test ran");
}

/// (iv) A settled Run's service teardown reads the Run as terminal, and a
/// Rerun commits before it reads the services. The teardown leaves the
/// Rerun's new Take alone, and the Run reaches a verdict on it.
/// Kills: a teardown of every service the Run has, which tore down the
/// Take the Rerun had just born.
#[tokio::test]
async fn a_teardown_racing_a_rerun_spares_the_new_take() {
    let w = World::new();
    w.settled().await;
    w.inside("run_services", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("test"), None, None)
            .await
            .unwrap();
    });
    w.sched().reconcile_services(&run_id()).await.unwrap();
    assert!(
        !w.db.interleave_armed(),
        "the Rerun ran inside the teardown"
    );
    let take_2 = FakeExecutor::service_handle("run-1", 2, "db").0;
    assert!(!w.exec.torn_down_services().contains(&take_2));
    let row =
        w.db.run_services(&run_id())
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.take == 2)
            .expect("take 2 born");
    assert!(!row.status.is_terminal(), "{row:?}");

    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
}

/// (v) A second Rerun commits inside the first. Each is its own Take
/// boundary with its own service generation: two `RunRerunRequested`, and
/// Takes 2 and 3.
/// Kills: two Reruns that both planned Take 2, so the second boundary event
/// had no generation of its own.
#[tokio::test]
async fn two_racing_reruns_open_two_takes() {
    let w = World::new();
    w.settled().await;
    w.inside("commit_intervention", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("test"), None, None)
            .await
            .unwrap();
    });
    w.rerun("test").await.unwrap();
    assert!(!w.db.interleave_armed(), "the second Rerun ran inside");
    assert_eq!(
        w.events_where(|k| matches!(k, EventPayload::RunRerunRequested { .. }))
            .await,
        2
    );
    let mut takes: Vec<i64> =
        w.db.run_services(&run_id())
            .await
            .unwrap()
            .iter()
            .map(|r| r.take)
            .collect();
    takes.sort();
    assert_eq!(takes, vec![1, 2, 3]);

    w.ready(3);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
}

/// (vi) The Run settles inside a Retry of `test`, tearing down `db`. The
/// Retry, which reads `db` up and planned on it, plans again, finds it torn
/// down and is refused (409) with nothing written.
/// Kills: a Retry that reopens the Run on a Take whose services the settle
/// tore down, so `test` fails on a missing `db` instead of the person being
/// told to Rerun.
#[tokio::test]
async fn a_retry_racing_a_settle_is_refused_when_its_take_is_torn_down() {
    let w = World::new();
    w.about_to_settle().await;
    w.inside("commit_intervention", |d, c, e| async move {
        Scheduler::new(&*d, &*c, &*e, "drv")
            .tick(&run_id())
            .await
            .unwrap();
    });
    let res = retry_step_widened(&*w.db, &*w.clock, None, &run_id(), &id("test"), None, None).await;
    assert!(!w.db.interleave_armed(), "the settle ran inside the Retry");
    assert!(
        matches!(&res, Err(RerunError::ServicesTornDown { step, .. }) if step.0 == "test"),
        "{res:?}"
    );
    assert_eq!(w.status().await, RunStatus::Failed);
    assert_eq!(w.step("test").await.status, Failed);
    assert!(w.live_services().is_empty());
    assert_eq!(
        w.events_where(|k| matches!(k, EventPayload::StepRetryRequested { .. }))
            .await,
        0
    );
}

/// (vii) An operator cancel commits inside a Rerun: the Rerun plans again
/// on the cancelled Run, reopens it and its target runs on a new Take,
/// which the cancel's service teardown leaves alone.
/// Kills: a Rerun that re-arms `test` in a Run a cancel ended in between,
/// leaving it Pending in a Cancelled Run.
#[tokio::test]
async fn a_cancel_inside_a_rerun_is_answered_by_the_rerun() {
    let w = World::new();
    w.about_to_settle().await;
    w.inside("commit_intervention", |d, c, _| async move {
        assert!(cancel_run_request(&*d, &*c, &run_id(), None, None)
            .await
            .unwrap());
    });
    w.rerun("test").await.unwrap();
    assert!(!w.db.interleave_armed(), "the cancel ran inside the Rerun");
    assert_eq!(w.status().await, RunStatus::Running);
    assert_eq!(w.step("test").await.status, Pending);

    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    let take_2 = FakeExecutor::service_handle("run-1", 2, "db").0;
    assert!(w.exec.launched_services().contains(&take_2));
}

/// (vii) The other order: a Rerun commits inside an operator cancel. The
/// cancel plans again and cancels the Steps the Rerun re-armed, so the
/// Cancelled Run holds no Step that is still to run.
/// Kills: a cancel that ends the Run over Steps a Rerun re-armed after
/// the cancel read them.
#[tokio::test]
async fn a_rerun_inside_a_cancel_is_cancelled_with_it() {
    let w = World::new();
    w.about_to_settle().await;
    w.inside("commit_intervention", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("test"), None, None)
            .await
            .unwrap();
    });
    assert!(cancel_run_request(&*w.db, &*w.clock, &run_id(), None, None)
        .await
        .unwrap());
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the cancel");
    assert_eq!(w.status().await, RunStatus::Cancelled);
    for s in ["build", "test"] {
        assert!(w.step(s).await.status.is_terminal(), "{s}");
    }
    w.tick().await;
    w.sched().reconcile_cancellations().await.unwrap();
    assert!(w.live_services().is_empty(), "{:?}", w.live_services());
}

/// (vii) A Rerun lands after a Run's ending and before the drain of the
/// ending's service teardown, which then finds Take 1's unit still
/// terminating: after a settle (which tore Take 1 down inline), and after
/// an operator cancel (which tears down nothing inline). The next tick
/// launches Take 2, adopting the service's DNS name, and then drains the
/// teardown of Take 1. Take 2 keeps the name its Steps resolve.
/// Kills: a Take's teardown that deletes the per-service DNS name (the k8s
/// Service) a later Take adopted; no launch recreates it, so every Step of
/// the later Take that uses the service fails to resolve it.
#[tokio::test]
async fn a_late_teardown_of_an_ended_take_leaves_the_next_take_its_dns() {
    for cancelled in [false, true] {
        let w = World::new();
        if cancelled {
            w.about_to_settle().await;
            assert!(cancel_run_request(&*w.db, &*w.clock, &run_id(), None, None)
                .await
                .unwrap());
        } else {
            w.settled().await;
        }
        w.rerun("test").await.unwrap();
        w.sched().tick_all().await.unwrap();
        let take_2 = FakeExecutor::service_handle("run-1", 2, "db").0;
        assert!(
            w.exec.launched_services().contains(&take_2),
            "cancelled={cancelled}"
        );
        assert!(
            w.exec
                .torn_down_services()
                .contains(&FakeExecutor::service_handle("run-1", 1, "db").0),
            "the ending's teardown of Take 1 was drained (cancelled={cancelled})"
        );
        assert_eq!(
            w.exec.service_dns_owner("run-1", "db"),
            Some(2),
            "Take 2's Steps can resolve `db` (cancelled={cancelled})"
        );
    }
}

/// (viii) A Rerun commits inside a budget failure. The budget counts the
/// new Take from the Rerun, so it is not spent, and the Run goes on.
/// Kills: a budget failure that cancels the Steps and fails the Run over a
/// Rerun it did not see, leaving the Rerun's target Pending in a Failed Run.
#[tokio::test]
async fn a_rerun_inside_a_budget_failure_keeps_the_run_going() {
    let w = World::new();
    w.create(json!({ "budget": 1 })).await;
    let run = run_id();
    w.db.record_step_transition(&run, &id("build"), Pending, Succeeded)
        .await
        .unwrap();
    w.ready(1);
    w.clock.advance(10_000);
    w.inside("commit_intervention", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("build"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the budget");
    assert_eq!(w.status().await, RunStatus::Running);
    assert_eq!(
        w.events_where(|k| matches!(k, EventPayload::RunBudgetExhausted { .. }))
            .await,
        0
    );

    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
}

/// (viii) A Rerun commits inside a dead-letter: `test` lost its last
/// Attempt with no verdict, and the settle that would dead-letter the Run
/// loses to the Rerun of `test`. No `RunDeadLettered` is journalled, and
/// the Run goes on.
/// Kills: a `RunDeadLettered` journalled before the Run's commit, and a
/// dead-letter committed over a Rerun it did not see.
#[tokio::test]
async fn a_rerun_inside_a_dead_letter_keeps_the_run_going() {
    let w = World::new();
    w.about_to_settle().await;
    let (run, a1) = (run_id(), AttemptId("a1".into()));
    w.db.record_attempt(
        &run,
        &id("test"),
        &Attempt {
            id: a1.clone(),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        },
    )
    .await
    .unwrap();
    w.db.set_attempt_failure(&run, &id("test"), &a1, FailureKind::Lost, None, None)
        .await
        .unwrap();
    w.inside("commit_run_transition", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("test"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(
        !w.db.interleave_armed(),
        "the Rerun ran inside the dead-letter"
    );
    assert_eq!(w.status().await, RunStatus::Running);
    assert_eq!(
        w.events_where(|k| matches!(k, EventPayload::RunDeadLettered { .. }))
            .await,
        0
    );

    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
}

/// The IR of `build` → `test` with no shared service.
fn plain_ir() -> serde_json::Value {
    json!({
        "ir_version": 2,
        "steps": [
            { "id": "build", "image": "busybox" },
            { "id": "test", "image": "busybox", "needs": ["build"] }
        ],
    })
}

/// Both Steps succeeded, then a Rerun of `build` made the same output again:
/// `test` is Pending with its input signature kept, and the next pass skips
/// it as unchanged.
async fn about_to_skip_unchanged_test(w: &World) {
    w.create_with(plain_ir(), &[]).await;
    w.exec.set_output("build", "o-build");
    w.exec.set_output("test", "o-test");
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);

    w.rerun("build").await.unwrap();
    w.exec.script_outcome(ExecState::Succeeded);
    for _ in 0..5 {
        if w.step("build").await.status == Succeeded {
            break;
        }
        w.tick().await;
    }
    assert_eq!(w.step("build").await.status, Succeeded);
    assert_eq!(w.step("test").await.status, Pending);
}

/// (ix) Admission read `test` re-armed with unchanged inputs and is about
/// to skip it; a Rerun naming `test` commits first and clears its stored
/// input signature. The skip must not land: `test` runs again.
/// Kills: a skip decided on a stale signature, which marked the Rerun's
/// own target Succeeded without running it.
#[tokio::test]
async fn a_stale_skip_never_skips_a_re_armed_target() {
    let w = World::new();
    about_to_skip_unchanged_test(&w).await;
    w.inside("skip_unchanged_step", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("test"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the skip");
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    assert_eq!(w.step("test").await.attempts.len(), 2, "test ran again");
}

/// (x) The other Rerun in that window: of `build`, which leaves `test`
/// `Pending` with its signature. `build` makes another output this time, and
/// `test` must run on it.
/// Kills: a skip guarded by the signature alone, which left `test` Succeeded
/// on the output `build` was about to replace.
#[tokio::test]
async fn a_stale_skip_never_skips_a_step_whose_need_was_rerun() {
    let w = World::new();
    about_to_skip_unchanged_test(&w).await;
    w.inside("skip_unchanged_step", |d, c, e| async move {
        e.set_output("build", "o-build-2");
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("build"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the skip");
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    assert_eq!(w.step("build").await.attempts.len(), 3);
    assert_eq!(w.step("test").await.attempts.len(), 2, "test ran again");
}

/// (xi) A pass read `build` Failed and is about to skip `test` behind it; a
/// Rerun of `build` commits first and finds `test` already `Pending`, so it
/// changes nothing on it the skip's own check can see. `test` must run once
/// `build` passes.
/// Kills: a skip guarded by the Step's status alone. Nothing brings a
/// Skipped Step back, so the Run ended green without ever running `test`.
#[tokio::test]
async fn a_stale_skip_behind_a_failed_need_loses_to_its_rerun() {
    let w = World::new();
    w.create_with(plain_ir(), &[]).await;
    w.db.record_step_transition(&run_id(), &id("build"), Pending, Failed)
        .await
        .unwrap();
    w.inside("commit_step_transition", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("build"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the skip");
    assert_eq!(w.step("test").await.status, Pending);

    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    assert_eq!(w.step("test").await.attempts.len(), 1, "test ran");
}

// --- A Run with a Fork Run approval gate (9e01721) -------------------------
//
// `approve` (the gate) → `build` (uses `db`) → `test`, all done, take 1 of
// `db` launched and Ready.

async fn fork_run_released(w: &World) {
    let run = run_id();
    w.db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
    w.db.store_run_ir(
        &run,
        &json!({
            "ir_version": 2,
            "services": [{ "name": "db", "image": "postgres:16" }],
            "steps": [
                { "id": "approve", "gate": "manual", "origin": [
                    { "kind": "fork_run_approval_gate", "name": "n", "content_hash": "" }
                ] },
                { "id": "build", "image": "busybox", "needs": ["approve"], "uses": ["db"] },
                { "id": "test", "image": "busybox", "needs": ["build"] }
            ],
        }),
    )
    .await
    .unwrap();
    for (s, needs, uses) in [
        ("approve", vec![], vec![]),
        ("build", vec![id("approve")], vec!["db"]),
        ("test", vec![id("build")], vec![]),
    ] {
        let spec = (s != "approve").then(|| spec_using(&uses));
        w.db.create_step_run(&run, &id(s), spec.as_ref(), &needs, Timestamp(0))
            .await
            .unwrap();
    }
    w.db.set_step_gate(&run, &id("approve"), "manual", None)
        .await
        .unwrap();
    for s in ["approve", "build", "test"] {
        w.db.record_step_transition(&run, &id(s), Pending, Succeeded)
            .await
            .unwrap();
    }
    w.db.seed_run(&run, RunStatus::Running);
    w.ready(1);
    w.sched().reconcile_services(&run).await.unwrap();
    w.sched().reconcile_services(&run).await.unwrap();
    assert_eq!(w.live_services().len(), 1);
}

/// (iii) A Rerun of `test` that fails partway writes nothing: the gate
/// stays released and take 1 keeps serving it. A Rerun that lands re-arms
/// the gate and births take 2 in the same commit, so the next reconcile
/// tears take 1 down while the gate waits, and a reject of the gate leaves
/// no service of the earlier Take live.
/// Kills: a gate re-armed in one commit and the next Take born in another,
/// so a crash between them left take 1, released under the earlier
/// approval, running behind a gate that waits for a new one (9e01721).
#[tokio::test]
async fn a_failed_rerun_writes_nothing_and_a_re_armed_fork_gate_leaves_no_old_take_live() {
    let w = World::new();
    fork_run_released(&w).await;
    let run = run_id();
    let take_1 = FakeExecutor::service_handle("run-1", 1, "db").0;
    let events = w.db.events(&run).await.unwrap().len();

    w.db.fail_next_event_append(|p| matches!(p, EventPayload::RunRerunRequested { .. }));
    assert!(w.rerun("test").await.is_err());
    assert!(!w.db.event_append_failure_armed());
    assert_eq!(w.db.events(&run).await.unwrap().len(), events);
    assert_eq!(w.step("approve").await.status, Succeeded);
    assert_eq!(w.db.run_services(&run).await.unwrap().len(), 1);
    w.sched().reconcile_services(&run).await.unwrap();
    assert_eq!(w.live_services(), vec![take_1.clone()]);

    w.rerun("test").await.unwrap();
    w.tick().await;
    assert_eq!(w.step("approve").await.status, Pending);
    assert!(w.live_services().is_empty(), "{:?}", w.live_services());

    assert!(reject_gate(
        &*w.db,
        &*w.clock,
        &run,
        &id("approve"),
        GateRejection {
            by: "amy",
            reason: "no",
            via: None,
            wait: None
        }
    )
    .await
    .unwrap());
    w.tick_to_end().await;
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.status().await, RunStatus::Failed);
    assert!(w.live_services().is_empty(), "{:?}", w.live_services());
}

/// (xii) A pass read the Fork Run approval gate released and `build` done,
/// and is about to start `test`; a Rerun of `build` commits first and puts
/// the gate back to waiting. Nothing behind the gate starts until it is
/// released again.
/// Kills: a promotion guarded by the Step's status alone, which ran the
/// fork's code in the new Take before anyone approved it.
#[tokio::test]
async fn a_stale_promotion_never_starts_a_step_behind_a_re_armed_fork_gate() {
    let w = World::new();
    fork_run_released(&w).await;
    let run = run_id();
    w.db.record_step_transition(&run, &id("test"), Succeeded, Pending)
        .await
        .unwrap();
    w.inside("promote_step", |d, c, _| async move {
        rerun_step_widened(&*d, &*c, None, &run_id(), &id("build"), None, None)
            .await
            .unwrap();
    });
    w.tick().await;
    assert!(!w.db.interleave_armed(), "the Rerun ran inside the pass");
    w.tick().await;
    for s in ["approve", "build", "test"] {
        assert_eq!(w.step(s).await.status, Pending, "{s}");
    }
    assert!(w.step("test").await.attempts.is_empty(), "test started");

    release_gate(&*w.db, &*w.clock, &run, &id("approve"), None)
        .await
        .unwrap();
    w.ready(2);
    w.exec.script_outcome(ExecState::Succeeded);
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_to_end().await;
    assert_eq!(w.status().await, RunStatus::Succeeded);
    assert_eq!(w.step("test").await.attempts.len(), 1);
}

/// Every commit of a Rerun finds the Run changed since its reads (a
/// status toggled by another writer each time): after its bound of re-plans
/// it is refused, and nothing of it landed.
/// Kills: a Rerun that commits against a Run it did not read, and one that
/// re-plans without a bound.
#[tokio::test]
async fn a_rerun_that_keeps_conflicting_is_refused() {
    fn keep_changing(db: Arc<InMemoryDb>) {
        let d = db.clone();
        db.interleave_before_next(
            "commit_intervention",
            Box::new(move || {
                Box::pin(async move {
                    let run = run_id();
                    let (from, to) = match d.run_status(&run).await.unwrap().unwrap() {
                        RunStatus::Running => (RunStatus::Running, RunStatus::Suspended),
                        _ => (RunStatus::Suspended, RunStatus::Running),
                    };
                    d.record_transition(&run, from, to).await.unwrap();
                    keep_changing(d);
                })
            }),
        );
    }
    let w = World::new();
    w.about_to_settle().await;
    keep_changing(w.db.clone());
    let res = w.rerun("test").await;
    assert!(matches!(res, Err(RerunError::Contended)), "{res:?}");
    assert_eq!(
        w.events_where(|k| matches!(k, EventPayload::RunRerunRequested { .. }))
            .await,
        0
    );
    assert_eq!(w.step("test").await.status, Failed);
}
