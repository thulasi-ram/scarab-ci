//! Check lanes through the scheduler: a failure of a Step in a lane stays in
//! that lane whatever its cause, and the messages the forge posts of each
//! lane follow its Steps through a Rerun. The in-memory store reads a
//! Step's lane as Postgres does (`contracts/db`, `check_lane`).

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    check_lanes, CheckLaneChanged, ExecError, LaneVerdict, RunId, RunStatus, Scheduler, StepId,
    StepSpec, StepStatus, Timestamp, CHECK_LANE_CHANGED, MAX_DELIVERY_ATTEMPTS,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

fn spec(lane: Option<&str>) -> StepSpec {
    let mut v = serde_json::json!({ "image": "img", "command": ["x"], "env": [] });
    if let Some(lane) = lane {
        v["check_lane"] = lane.into();
    }
    serde_json::from_value(v).unwrap()
}

fn id(s: &str) -> StepId {
    StepId(s.into())
}

fn crash() -> ExecState {
    ExecState::Failed {
        exit_code: Some(137),
        class: FailureClass::Step,
        cause: None,
    }
}

/// A Run of `steps`, each `(id, needs, lane)`, created in order.
async fn seed(run: &RunId, steps: &[(&str, &[&str], Option<&str>)]) -> InMemoryDb {
    let db = InMemoryDb::new();
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    for (step, needs, lane) in steps {
        let needs: Vec<StepId> = needs.iter().map(|n| id(n)).collect();
        db.create_step_run(run, &id(step), Some(&spec(*lane)), &needs, Timestamp(0))
            .await
            .unwrap();
    }
    db
}

async fn ticks(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, run: &RunId, n: u32) {
    let sched = Scheduler::new(db, clock, exec, "sched").with_outbox_visibility_ms(0);
    for _ in 0..n {
        sched.tick(run).await.expect("tick");
    }
}

/// Take the lane messages written since the last call, in order, as
/// `(lane, verdict)`.
async fn told(db: &InMemoryDb) -> Vec<(String, LaneVerdict)> {
    let mut out = Vec::new();
    for msg in db
        .claim_outbox("test", Some(CHECK_LANE_CHANGED), 100, 60_000)
        .await
        .unwrap()
    {
        let changed: CheckLaneChanged = serde_json::from_value(msg.payload).unwrap();
        out.push((changed.lane, changed.to));
        db.mark_dispatched(msg.id).await.unwrap();
    }
    out
}

/// `scan` crashes in lane `advisory`: the Step after it runs, the Run
/// succeeds, and the lane fails.
#[tokio::test]
async fn a_crash_in_a_lane_fails_the_lane_and_not_the_run() {
    let run = RunId("r-lane".into());
    let db = seed(
        &run,
        &[("scan", &[], Some("advisory")), ("test", &["scan"], None)],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(crash());
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 10).await;

    let steps = db.steps_of_run(&run).await.unwrap();
    let status = |s: &str| steps.iter().find(|r| r.step.0 == s).unwrap().status;
    assert_eq!(status("scan"), StepStatus::Failed);
    assert_eq!(status("test"), StepStatus::Succeeded);
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let lanes = check_lanes(&steps, RunStatus::Succeeded);
    assert_eq!(lanes[0].verdict, LaneVerdict::Failed);
    assert_eq!(told(&db).await.last().unwrap().1, LaneVerdict::Failed);
}

/// The lane's verdict is told while the Run still runs, and a Rerun of its
/// Step then reopens it: pending again, then the new verdict.
#[tokio::test]
async fn a_rerun_reopens_the_lane_of_a_running_run() {
    let run = RunId("r-reopen".into());
    let db = seed(&run, &[("lint", &[], Some("advisory"))]).await;
    // A gate keeps the Run open.
    db.create_step_run(&run, &id("hold"), None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(&run, &id("hold"), "manual", None)
        .await
        .unwrap();
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    let lane = |v| ("advisory".to_string(), v);

    ticks(&db, &clock, &exec, &run, 3).await;
    assert_eq!(told(&db).await, [lane(LaneVerdict::Pending)]);
    exec.script_outcome(crash());
    ticks(&db, &clock, &exec, &run, 4).await;
    assert!(!db.run_status(&run).await.unwrap().unwrap().is_terminal());
    assert_eq!(told(&db).await, [lane(LaneVerdict::Failed)]);

    scarab_engine::rerun_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("rerun");
    ticks(&db, &clock, &exec, &run, 3).await;
    assert_eq!(told(&db).await, [lane(LaneVerdict::Pending)]);
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 4).await;
    assert_eq!(told(&db).await, [lane(LaneVerdict::Succeeded)]);
}

/// A pass that finds the lanes as the one before told them writes nothing,
/// however long the Run waits, and a Rerun that leaves the verdict as it was
/// is still told.
/// Kills: a message written on every tick of a waiting Run; a memory of the
/// verdicts alone, which keeps a new round from the forge.
#[tokio::test]
async fn a_waiting_run_tells_its_lanes_once_a_round() {
    let run = RunId("r-quiet".into());
    // A gate in the lane keeps it pending, whatever `lint` does.
    let lane = Some("advisory");
    let db = seed(&run, &[("lint", &[], lane), ("hold", &[], lane)]).await;
    db.set_step_gate(&run, &id("hold"), "manual", None)
        .await
        .unwrap();
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(crash());
    // One scheduler throughout, as a driver keeps one memory for its ticks.
    let sched = Scheduler::new(&db, &clock, &exec, "sched").with_outbox_visibility_ms(0);
    let pending = [("advisory".to_string(), LaneVerdict::Pending)];
    let ticks = async |n: u32| {
        for _ in 0..n {
            sched.tick_all().await.unwrap();
        }
    };

    ticks(4).await;
    assert_eq!(told(&db).await, pending);
    let before = db.outbox_enqueues();
    ticks(5).await;
    assert_eq!(db.outbox_enqueues(), before, "nothing changed");

    scarab_engine::rerun_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("rerun");
    ticks(3).await;
    assert_eq!(told(&db).await, pending, "the new round");
}

/// A launch that fails until Scarab gives up dead-letters its Run, except in
/// a lane, whose failure it is.
#[tokio::test]
async fn a_launch_given_up_on_stays_in_its_lane() {
    for (lane, ends) in [
        (Some("advisory"), RunStatus::Succeeded),
        (None, RunStatus::DeadLettered),
    ] {
        let run = RunId("r-launch".into());
        let db = seed(&run, &[("scan", &[], lane)]).await;
        let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
        exec.fail_launches(
            (0..MAX_DELIVERY_ATTEMPTS).map(|_| ExecError::Other("the API is down".into())),
        );
        ticks(&db, &clock, &exec, &run, MAX_DELIVERY_ATTEMPTS + 4).await;
        assert_eq!(
            db.run_status(&run).await.unwrap(),
            Some(ends),
            "lane {lane:?}"
        );
    }
}
