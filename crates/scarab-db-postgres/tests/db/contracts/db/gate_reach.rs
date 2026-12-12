//! A `manual` gate's reach decided by its `approve_when` (ADR-0091 §2), the
//! same in both stores: an approval passes the gate with its Attempt minted
//! closed and `GateResolved` carrying the condition; a wait opens with the
//! decision journalled right after its `AttemptStarted`; and nothing is
//! written once an intervention landed since the decision's reads, or once
//! the wait is open.

use super::*;
use scarab_engine::ports::SCHEDULER_LEASE;
use scarab_engine::{EventPayload, GateCondition, GateReach, GateResolution, LeaderTerm};

async fn leader(db: &dyn Db) -> LeaderTerm {
    db.lease(SCHEDULER_LEASE, "sched", 60_000)
        .await
        .unwrap()
        .held_by(SCHEDULER_LEASE, "sched")
        .expect("the scheduler's lease")
}

/// A Run with `manual` gate `approve`, not yet reached by the store's
/// reckoning (it has no Attempt).
async fn gate(db: &dyn Db, run: &RunId) -> StepId {
    let step = StepId("approve".into());
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(run, &step, "manual", None).await.unwrap();
    step
}

fn condition() -> GateCondition {
    GateCondition {
        expression: "outputs.build.percent >= 80".into(),
        values: [("outputs.build.percent".to_string(), serde_json::json!(91.2))].into(),
    }
}

async fn seq(db: &dyn Db, run: &RunId) -> u64 {
    db.run_guard(run).await.unwrap().unwrap().rearm_seq
}

async fn decide_gate_reach_writes_once_and_only_on_its_reads(db: &dyn Db) {
    let leader = leader(db).await;

    // Approved: the gate passes, no wait ever open.
    let run = RunId("approved".into());
    let step = gate(db, &run).await;
    let approval = GateReach::Approved(GateResolution {
        passed: true,
        reason: "approved by its condition".into(),
        expired: false,
        by: None,
        via: None,
        fence: None,
        legacy_started_at: Timestamp(0),
        at: Timestamp(0),
        outputs: None,
        condition: Some(condition()),
    });
    let a = db
        .decide_gate_reach(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            Timestamp(5),
            Timestamp(7),
            &approval,
        )
        .await
        .unwrap()
        .expect("written");
    assert_eq!(a.outcome, AttemptOutcome::Succeeded);
    assert_eq!(a.started_at, Timestamp(5));
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Succeeded);
    let kinds: Vec<EventPayload> = db
        .events(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(
        matches!(kinds.first(), Some(EventPayload::AttemptStarted { .. })),
        "{kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| matches!(k,
            EventPayload::GateResolved { passed: true, by: None, condition: Some(c), .. } if *c == condition())),
        "{kinds:?}"
    );
    // A second decision of the same reach writes nothing: the gate passed.
    assert_eq!(
        db.decide_gate_reach(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            Timestamp(5),
            Timestamp(7),
            &approval
        )
        .await
        .unwrap(),
        None
    );

    // Waits: the wait opens, the decision right after its AttemptStarted.
    let run = RunId("waits".into());
    let step = gate(db, &run).await;
    let decided = EventPayload::GateConditionNotApproved {
        step: step.clone(),
        condition: condition(),
        reason: Some("`outputs.build.percent` has no value".into()),
    };
    let wait = GateReach::Waits(decided.clone());
    let a = db
        .decide_gate_reach(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            Timestamp(5),
            Timestamp(7),
            &wait,
        )
        .await
        .unwrap()
        .expect("written");
    assert_eq!(a.outcome, AttemptOutcome::Running);
    let kinds: Vec<EventPayload> = db
        .events(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    let started = kinds
        .iter()
        .position(|k| matches!(k, EventPayload::AttemptStarted { attempt, .. } if *attempt == a.id))
        .expect("AttemptStarted");
    assert_eq!(kinds.get(started + 1), Some(&decided));
    // The wait is open: its reach was decided.
    assert_eq!(
        db.decide_gate_reach(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            Timestamp(5),
            Timestamp(7),
            &wait
        )
        .await
        .unwrap(),
        None
    );

    // An intervention since the reads: nothing written.
    let run = RunId("stale".into());
    let step = gate(db, &run).await;
    let stale = seq(db, &run).await + 1;
    assert_eq!(
        db.decide_gate_reach(
            &leader,
            &run,
            &step,
            stale,
            Timestamp(5),
            Timestamp(7),
            &approval
        )
        .await
        .unwrap(),
        None
    );
    assert!(db.steps_of_run(&run).await.unwrap()[0].attempts.is_empty());
    assert_eq!(
        db.steps_of_run(&run).await.unwrap()[0].status,
        StepStatus::Pending
    );
}

contract_test!(
    decide_gate_reach,
    decide_gate_reach_writes_once_and_only_on_its_reads
);
