//! The slot of a concurrency group after its holder ended, the same in both
//! stores: a holder that queued keeps it until its step Pods are gone or
//! their teardown gave up, and one stored as `cancel-in-progress` gives it
//! up at once. The scheduler runs over a fake executor whose units linger
//! after a cancel, as a Pod in its termination grace does.

use super::*;
use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::{
    cancel_run_request, rerun_step, ConcurrencyPolicy, Scheduler, CANCEL_ATTEMPT, CANCEL_SERVICES,
    LAUNCH_STEP, MAX_DELIVERY_ATTEMPTS, SUPERSEDE_TEARDOWN,
};
use scarab_testkit::{FakeClock, FakeExecutor};

fn build() -> StepId {
    StepId("build".into())
}

/// A Run of one Step in `group`.
async fn seed(db: &dyn Db, id: &str, group: &str, policy: ConcurrencyPolicy) -> RunId {
    let run = RunId(id.into());
    let spec: StepSpec = serde_json::from_value(serde_json::json!({
        "image": "busybox", "command": ["true"], "env": []
    }))
    .unwrap();
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_concurrency(&run, group, policy).await.unwrap();
    db.create_step_run(&run, &build(), Some(&spec), &[], Timestamp(0))
        .await
        .unwrap();
    run
}

/// Start `run` and launch its Step's unit.
async fn launch(db: &dyn Db, sched: &Scheduler<'_>, run: &RunId) {
    sched.admit(run).await.unwrap();
    sched.reconcile().await.unwrap();
    let a1 = AttemptId("a1".into());
    assert!(db
        .attempt_handle(run, &build(), &a1)
        .await
        .unwrap()
        .is_some());
}

/// `run`'s status after admission has looked at it once more.
async fn admitted(db: &dyn Db, sched: &Scheduler<'_>, run: &RunId) -> RunStatus {
    sched.admit(run).await.unwrap();
    db.run_status(run).await.unwrap().unwrap()
}

/// How a holder ends with its Step's unit running.
#[derive(Debug, Clone, Copy)]
enum End {
    /// A person cancels it.
    ByAPerson,
    /// The scheduler cancels it, as a newer Run replacing it does.
    ByTheScheduler,
    /// Its `budget:` runs out: it ends Failed.
    OutOfBudget,
    /// Its Step runs past its `timeout:`: it ends Failed.
    TimedOut,
    /// The backend loses its Step's unit: it ends DeadLettered.
    Lost,
}

/// A holder ends while its unit takes two more checks to go. The waiting Run
/// holds another policy than the holder, so a rule that read the waiting
/// Run's would answer the other way in every row.
/// Kills: a slot given up when the Run ends, so two deploys overlap; a Step
/// settled with no teardown of its unit; a `cancel-in-progress` group made to
/// wait.
async fn a_holder_that_queued_keeps_its_slot_until_its_pods_are_gone(db: &dyn Db) {
    use ConcurrencyPolicy::{CancelInProgress, Queue, ReplaceWaiting};
    for (policy, waiting, keeps) in [
        (Queue, CancelInProgress, true),
        (ReplaceWaiting, CancelInProgress, true),
        (CancelInProgress, Queue, false),
    ] {
        for end in [
            End::ByAPerson,
            End::ByTheScheduler,
            End::OutOfBudget,
            End::TimedOut,
            End::Lost,
        ] {
            let case = format!("{policy:?} {end:?}");
            let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
            let sched = Scheduler::new(db, &clock, &exec, "sched").with_outbox_visibility_ms(0);
            let a = seed(db, &format!("{case} a"), &case, policy).await;
            let b = seed(db, &format!("{case} b"), &case, waiting).await;
            launch(db, &sched, &a).await;

            exec.linger_after_cancel(2);
            let ended = match end {
                End::ByAPerson => {
                    assert!(cancel_run_request(db, &clock, &a, None, None)
                        .await
                        .unwrap());
                    RunStatus::Cancelled
                }
                End::ByTheScheduler => {
                    assert!(sched.cancel_run(&a).await.unwrap());
                    RunStatus::Cancelled
                }
                End::OutOfBudget => {
                    let ir = serde_json::json!({ "ir_version": 1, "budget": 60 });
                    db.store_run_ir(&a, &ir).await.unwrap();
                    clock.advance(61_000);
                    sched.admit(&a).await.unwrap();
                    RunStatus::Failed
                }
                End::TimedOut => {
                    // The default timeout of an hour, and the slack after it.
                    clock.advance(3_600_000 + 60_000);
                    sched.reconcile().await.unwrap();
                    sched.advance(&a).await.unwrap();
                    RunStatus::Failed
                }
                End::Lost => {
                    let a1 = AttemptId("a1".into());
                    let unit = db.attempt_handle(&a, &build(), &a1).await.unwrap();
                    exec.kill(ExecHandle(unit.unwrap()));
                    sched.reconcile().await.unwrap();
                    sched.advance(&a).await.unwrap();
                    RunStatus::DeadLettered
                }
            };
            assert_eq!(db.run_status(&a).await.unwrap(), Some(ended), "{case}");

            if keeps {
                for check in 1..=3 {
                    assert_eq!(
                        admitted(db, &sched, &b).await,
                        RunStatus::Pending,
                        "{case}: before check {check} of the unit"
                    );
                    sched.reconcile_cancellations().await.unwrap();
                }
            }
            assert_eq!(admitted(db, &sched, &b).await, RunStatus::Running, "{case}");

            // Leave nothing for the next case to drain.
            exec.linger_after_cancel(0);
            sched.cancel_run(&b).await.unwrap();
            sched.reconcile().await.unwrap();
            sched.reconcile_cancellations().await.unwrap();
        }
    }
}

contract_test!(
    ended_holder_keeps_its_slot_for_its_pods,
    a_holder_that_queued_keeps_its_slot_until_its_pods_are_gone
);

/// The unit never goes: the group is free once the teardown gives up, not
/// before.
/// Kills: a group blocked for good by a Pod on a node that never answers.
async fn a_teardown_that_gives_up_frees_the_slot(db: &dyn Db) {
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    let sched = Scheduler::new(db, &clock, &exec, "sched").with_outbox_visibility_ms(0);
    let a = seed(db, "a", "deploy", ConcurrencyPolicy::Queue).await;
    let b = seed(db, "b", "deploy", ConcurrencyPolicy::Queue).await;
    launch(db, &sched, &a).await;
    exec.linger_after_cancel(u32::MAX);
    cancel_run_request(db, &clock, &a, None, None)
        .await
        .unwrap();
    for check in 1..=MAX_DELIVERY_ATTEMPTS {
        assert_eq!(
            admitted(db, &sched, &b).await,
            RunStatus::Pending,
            "before check {check}"
        );
        sched.reconcile_cancellations().await.unwrap();
    }
    assert_eq!(admitted(db, &sched, &b).await, RunStatus::Running);
}

contract_test!(
    abandoned_teardown_frees_the_slot,
    a_teardown_that_gives_up_frees_the_slot
);

/// The ended holder is rerun while its unit is still going away. It holds the
/// slot still, so the waiting Run waits for the Rerun too, and starts when
/// that has finished.
/// Kills: a slot passed on as the old unit goes, beside the Run that is
/// active again.
async fn a_rerun_of_an_ended_holder_keeps_the_slot(db: &dyn Db) {
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    let sched = Scheduler::new(db, &clock, &exec, "sched").with_outbox_visibility_ms(0);
    let a = seed(db, "a", "deploy", ConcurrencyPolicy::Queue).await;
    let b = seed(db, "b", "deploy", ConcurrencyPolicy::Queue).await;
    launch(db, &sched, &a).await;
    exec.linger_after_cancel(1);
    cancel_run_request(db, &clock, &a, None, None)
        .await
        .unwrap();
    rerun_step(db, &clock, &a, &build(), None).await.unwrap();
    sched.reconcile().await.unwrap();
    for _ in 0..2 {
        sched.reconcile_cancellations().await.unwrap();
    }
    let left = db
        .claim_outbox("peek", Some(CANCEL_ATTEMPT), 10, 0)
        .await
        .unwrap();
    assert!(left.is_empty(), "the old unit is gone: {left:?}");
    assert_eq!(admitted(db, &sched, &b).await, RunStatus::Pending);

    // The new unit succeeds; the old one is still polled, and is not it.
    let a1 = AttemptId("a1".into());
    let old = db.attempt_handle(&a, &build(), &a1).await.unwrap().unwrap();
    exec.settle(&old.replace("/a1", "/a2"), ExecState::Succeeded);
    for _ in 0..10 {
        sched.admit(&a).await.unwrap();
        sched.reconcile().await.unwrap();
        sched.advance(&a).await.unwrap();
        if db.run_status(&a).await.unwrap() == Some(RunStatus::Succeeded) {
            break;
        }
    }
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Succeeded));
    assert_eq!(admitted(db, &sched, &b).await, RunStatus::Running);
}

contract_test!(
    rerun_of_an_ended_holder_keeps_its_slot,
    a_rerun_of_an_ended_holder_keeps_the_slot
);

/// Which pending message keeps an ended holder's slot, and `release_slot`
/// frees neither that slot nor an active Run's.
/// Kills: a finished Run whose group waits for its shared services; the Pod
/// of an Attempt a Rerun replaced left out; a late release that frees the
/// slot of a Run that is active again.
async fn only_a_pending_step_teardown_keeps_an_ended_holders_slot(db: &dyn Db) {
    let leader = gate_reach::leader(db).await;
    for (kind, keeps) in [
        (CANCEL_ATTEMPT, true),
        (SUPERSEDE_TEARDOWN, true),
        (CANCEL_SERVICES, false),
        (LAUNCH_STEP, false),
    ] {
        let a = seed(db, &format!("{kind} a"), kind, ConcurrencyPolicy::Queue).await;
        let b = seed(db, &format!("{kind} b"), kind, ConcurrencyPolicy::Queue).await;
        assert_eq!(db.acquire_slot(&leader, kind, &a).await.unwrap(), None);
        db.record_transition(&a, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
        db.release_slot(kind, &a).await.unwrap();
        assert_eq!(
            db.acquire_slot(&leader, kind, &b).await.unwrap(),
            Some(a.clone()),
            "{kind}: an active Run keeps its slot"
        );

        db.enqueue_outbox(&msg(&a, kind, kind)).await.unwrap();
        db.record_transition(&a, RunStatus::Running, RunStatus::Succeeded)
            .await
            .unwrap();
        db.release_slot(kind, &a).await.unwrap();
        assert_eq!(
            db.acquire_slot(&leader, kind, &b).await.unwrap(),
            keeps.then(|| a.clone()),
            "{kind}: pending"
        );
        let pending = db.claim_outbox("t", Some(kind), 1, 0).await.unwrap();
        db.mark_dispatched(pending[0].id).await.unwrap();
        assert_eq!(
            db.acquire_slot(&leader, kind, &b).await.unwrap(),
            None,
            "{kind}: dispatched"
        );
    }
}

contract_test!(
    pending_step_teardown_keeps_the_slot,
    only_a_pending_step_teardown_keeps_an_ended_holders_slot
);
