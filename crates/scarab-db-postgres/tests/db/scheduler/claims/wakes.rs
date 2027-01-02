//! A step's end reaches its scheduler without waiting out the launch
//! intent's claim (GH 287).
//!
//! On k8s a launch intent is claimed for 30 s and polled once per claim, so
//! a step's exit was noticed up to 30 s late, and the poll after its drain
//! (which still saw the sidecars running) held the claim another 30 s. Two
//! things now shorten it, and both shorten only this replica's own claim, on
//! an intent it is not driving:
//!
//! - an attempt wake (the k8s attempt watch saw the step Pod end), read at
//!   the start of the next reconcile;
//! - a poll that answers `Settling` (the step exited, its verdict is
//!   seconds away).
//!
//! Each case uses a claim window of an hour, so a poll the window allows
//! cannot happen inside the test: a second poll is the wake's or the
//! hint's doing. No case waits on a clock.
//!
//! Runs on real Postgres (skips without `SCARAB_TEST_DATABASE_URL`) and on the
//! in-memory twin.

use std::sync::Arc;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::{
    AttemptId, AttemptWakes, ClaimedLaunch, Db, LaunchSlots, RunId, Scheduler, StepId, StepSpec,
    StepStatus, Timestamp,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

/// Longer than any test runs: the window alone never lets an intent be
/// polled twice here.
const HOUR_MS: i64 = 3_600_000;

fn run_id() -> RunId {
    RunId("r1".into())
}

fn step_id() -> StepId {
    StepId("s".into())
}

async fn seed(db: &dyn Db) {
    let spec: StepSpec = serde_json::from_value(serde_json::json!({
        "image": "img", "command": ["x"], "env": [],
    }))
    .unwrap();
    let at = Timestamp(1_000);
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step_id(), Some(&spec), &[], at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": [{ "id": "s", "image": "img" }] }),
    )
    .await
    .unwrap();
}

/// The step's latest Attempt — the one its launch intent drives.
async fn attempt(db: &dyn Db) -> AttemptId {
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    steps[0].attempts.last().unwrap().id.clone()
}

async fn status(db: &dyn Db) -> StepStatus {
    db.steps_of_run(&run_id()).await.unwrap()[0].status
}

/// A wake makes the next reconcile poll an intent this replica holds;
/// without it, the window hides the intent (the control).
async fn a_wake_repolls_a_parked_launch_now(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let wakes = AttemptWakes::new();
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone());

    a.tick(&run_id()).await.unwrap();
    assert_eq!(exec.polls_started(), 1, "launched and polled: Running");

    exec.script_outcome(ExecState::Succeeded);
    a.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 1, "the claim still hides the intent");
    assert_eq!(status(&*db).await, StepStatus::Running);

    wakes.wake(&run_id(), &step_id(), &attempt(&*db).await);
    a.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 2, "the wake freed A's own claim");
    assert_eq!(status(&*db).await, StepStatus::Succeeded);
}

/// The invariant that keeps one driver per intent (git-bug 068cc0b): a wake
/// that arrives while A is inside its poll (a drain, on k8s) frees nothing
/// then, so replica B cannot take the intent over mid-poll. The wake is
/// kept, and A's next reconcile, which drives nothing yet at its start,
/// frees the claim and polls.
async fn a_wake_during_a_poll_never_frees_the_claim_being_driven(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let wakes = AttemptWakes::new();

    let (db_b, clock_b, exec_b, wakes_in_poll) =
        (db.clone(), clock.clone(), exec.clone(), wakes.clone());
    exec.during_next_poll(Box::new(move || {
        Box::pin(async move {
            wakes_in_poll.wake(&run_id(), &step_id(), &attempt(&*db_b).await);
            Scheduler::new(&*db_b, &*clock_b, &*exec_b, "replica-b")
                .with_outbox_visibility_ms(HOUR_MS)
                .reconcile()
                .await
                .unwrap();
        })
    }));

    let a = Scheduler::new(&*db, &*clock, &*exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone());
    a.tick(&run_id()).await.unwrap();
    assert_eq!(
        exec.polls_started(),
        1,
        "B polled the intent while A was still polling it: two drivers for one unit"
    );

    exec.script_outcome(ExecState::Succeeded);
    a.reconcile().await.unwrap();
    assert_eq!(
        exec.polls_started(),
        2,
        "the wake from inside the poll was kept"
    );
    assert_eq!(status(&*db).await, StepStatus::Succeeded);
}

/// A poll that answers `Settling` gets the intent polled again at the next
/// reconcile, with no wake and the hour window as the claim.
async fn a_settling_poll_is_polled_again_without_a_wake(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_settling_repoll_ms(0);

    exec.script_outcome(ExecState::Settling { soon: true });
    exec.script_outcome(ExecState::Succeeded);
    a.tick(&run_id()).await.unwrap();
    assert_eq!(exec.polls_started(), 1);
    assert_eq!(status(&*db).await, StepStatus::Running);

    a.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 2, "Settling shortened A's own claim");
    assert_eq!(status(&*db).await, StepStatus::Succeeded);
}

/// Launches handed over and not driven until the test does.
#[derive(Default)]
struct HeldLaunches(std::sync::Mutex<Vec<ClaimedLaunch>>);

impl LaunchSlots for HeldLaunches {
    fn free(&self) -> u32 {
        16
    }
    fn start(&self, launch: ClaimedLaunch) {
        self.0.lock().unwrap().push(launch);
    }
}

/// A launch handed to the driver's slots counts as driven from its claim on
/// (git-bug f234f79): a wake that comes before its task has started, or
/// while it runs beside the tick, frees no claim, so replica B cannot start a
/// second poll. The wake is kept, and applies once the launch is done.
async fn a_wake_never_frees_the_claim_of_a_launch_in_a_slot(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let wakes = AttemptWakes::new();
    let slots = HeldLaunches::default();
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone())
        .with_launch_slots(Some(&slots));
    a.tick(&run_id()).await.unwrap();
    let launch = slots.0.lock().unwrap().pop().expect("handed over");
    assert_eq!(exec.polls_started(), 0, "nothing drove it yet");

    wakes.wake(&run_id(), &step_id(), &attempt(&*db).await);
    a.reconcile().await.unwrap();
    Scheduler::new(&*db, &clock, &exec, "replica-b")
        .with_outbox_visibility_ms(HOUR_MS)
        .reconcile()
        .await
        .unwrap();
    assert_eq!(exec.polls_started(), 0, "B polled an intent A holds");

    a.drive_launch(launch).await.unwrap();
    assert_eq!(exec.polls_started(), 1);
    a.reconcile().await.unwrap();
    assert_eq!(
        slots.0.lock().unwrap().len(),
        1,
        "the kept wake freed the claim once the launch was done"
    );
}

/// A process paused past its claim window claims the intent again on its
/// next reconcile. While the first launch of it is still held, the second
/// claim starts nothing.
async fn an_intent_claimed_again_is_not_driven_twice(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let slots = HeldLaunches::default();
    // A window of zero: every claim has lapsed by the next reconcile.
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(0)
        .with_launch_slots(Some(&slots));
    a.tick(&run_id()).await.unwrap();
    a.reconcile().await.unwrap();
    assert_eq!(slots.0.lock().unwrap().len(), 1, "started twice");

    slots.0.lock().unwrap().clear();
    a.reconcile().await.unwrap();
    assert_eq!(slots.0.lock().unwrap().len(), 1, "driven again once done");
}

/// A poll that runs past the launch limit is cut off. A wake then frees
/// nothing until one claim window has passed on the injected clock, because
/// what the poll started may still run; the wake is kept and applies then.
async fn a_wake_after_a_cut_off_poll_waits_out_one_window(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let wakes = AttemptWakes::new();
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone());
    exec.during_next_poll(Box::new(|| Box::pin(std::future::pending())));
    Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone())
        .with_launch_limit_ms(3_000)
        .tick(&run_id())
        .await
        .unwrap();
    assert_eq!(exec.polls_started(), 1);
    assert_eq!(exec.polls_in_flight(), 0, "the poll was cut off");
    assert_eq!(status(&*db).await, StepStatus::Running, "not a verdict");
    exec.script_outcome(ExecState::Succeeded);

    wakes.wake(&run_id(), &step_id(), &attempt(&*db).await);
    a.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 1, "withheld: the claim is not freed");

    clock.advance(HOUR_MS - 1);
    a.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 1, "still inside the window");

    clock.advance(1);
    a.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 2, "the kept wake applies after it");
    assert_eq!(status(&*db).await, StepStatus::Succeeded);
}

/// A failed delivery holds the claim (a wake must not turn the retry pause
/// into a hot loop); a successful poll afterwards ends the streak, so a wake
/// frees the claim again. In-memory only: the failure is injected through the
/// store's event-append seam.
async fn a_good_poll_after_a_failed_one_lets_wakes_work_again(db: Arc<InMemoryDb>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let wakes = AttemptWakes::new();
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone());
    a.tick(&run_id()).await.unwrap();
    assert_eq!(exec.polls_started(), 1);

    // A restarted process (same owner, nothing supervised yet) records an
    // adoption before it polls; that write fails, so the delivery fails.
    db.fail_next_event_append(|p| {
        matches!(p, scarab_engine::EventPayload::AttemptReadopted { .. })
    });
    wakes.wake(&run_id(), &step_id(), &attempt(&*db).await);
    let restarted = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(0)
        .with_attempt_wakes(wakes.clone());
    restarted.reconcile().await.unwrap();
    assert!(!db.event_append_failure_armed(), "the delivery failed once");
    assert_eq!(exec.polls_started(), 1, "it failed before polling");

    // The next delivery succeeds (Running) and holds the claim for the hour.
    let after = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(HOUR_MS)
        .with_attempt_wakes(wakes.clone());
    after.reconcile().await.unwrap();
    assert_eq!(exec.polls_started(), 2);

    exec.script_outcome(ExecState::Succeeded);
    wakes.wake(&run_id(), &step_id(), &attempt(&*db).await);
    after.reconcile().await.unwrap();
    assert_eq!(
        exec.polls_started(),
        3,
        "the good poll cleared the failure, so the wake freed the claim"
    );
    assert_eq!(status(&*db).await, StepStatus::Succeeded);
}

/// A step whose process exited in time is not failed for its `timeout:` while
/// the backend still saves what it wrote; one still running past it is.
async fn a_settling_step_does_not_time_out(db: Arc<dyn Db>) {
    seed(&*db).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let a = Scheduler::new(&*db, &clock, &exec, "replica-a")
        .with_outbox_visibility_ms(0)
        .with_default_step_timeout_ms(5_000);
    a.tick(&run_id()).await.unwrap();
    clock.advance(HOUR_MS);
    exec.script_outcome(ExecState::Settling { soon: false });
    a.reconcile().await.unwrap();
    assert_eq!(status(&*db).await, StepStatus::Running);
    a.reconcile().await.unwrap();
    assert_eq!(status(&*db).await, StepStatus::Failed, "the control");
}

async fn pg() -> Option<(Arc<dyn Db>, crate::common::TestDb)> {
    let tdb = migrated_db().await?;
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    Some((Arc::new(db), tdb))
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_wake_repolls_a_parked_launch_now() {
    let Some((db, tdb)) = pg().await else { return };
    a_wake_repolls_a_parked_launch_now(db).await;
    tdb.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_wake_during_a_poll_never_frees_the_claim_being_driven() {
    let Some((db, tdb)) = pg().await else { return };
    a_wake_during_a_poll_never_frees_the_claim_being_driven(db).await;
    tdb.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_settling_poll_is_polled_again_without_a_wake() {
    let Some((db, tdb)) = pg().await else { return };
    a_settling_poll_is_polled_again_without_a_wake(db).await;
    tdb.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_wake_after_a_cut_off_poll_waits_out_one_window() {
    let Some((db, tdb)) = pg().await else { return };
    a_wake_after_a_cut_off_poll_waits_out_one_window(db).await;
    tdb.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_wake_after_a_cut_off_poll_waits_out_one_window() {
    a_wake_after_a_cut_off_poll_waits_out_one_window(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_wake_repolls_a_parked_launch_now() {
    a_wake_repolls_a_parked_launch_now(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_wake_during_a_poll_never_frees_the_claim_being_driven() {
    a_wake_during_a_poll_never_frees_the_claim_being_driven(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_settling_poll_is_polled_again_without_a_wake() {
    a_settling_poll_is_polled_again_without_a_wake(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_good_poll_after_a_failed_one_lets_wakes_work_again() {
    a_good_poll_after_a_failed_one_lets_wakes_work_again(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_a_wake_never_frees_the_claim_of_a_launch_in_a_slot() {
    let Some((db, tdb)) = pg().await else { return };
    a_wake_never_frees_the_claim_of_a_launch_in_a_slot(db).await;
    tdb.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_wake_never_frees_the_claim_of_a_launch_in_a_slot() {
    a_wake_never_frees_the_claim_of_a_launch_in_a_slot(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pg_an_intent_claimed_again_is_not_driven_twice() {
    let Some((db, tdb)) = pg().await else { return };
    an_intent_claimed_again_is_not_driven_twice(db).await;
    tdb.cleanup().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_an_intent_claimed_again_is_not_driven_twice() {
    an_intent_claimed_again_is_not_driven_twice(Arc::new(InMemoryDb::new())).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn inmemory_a_settling_step_does_not_time_out() {
    a_settling_step_does_not_time_out(Arc::new(InMemoryDb::new())).await;
}
