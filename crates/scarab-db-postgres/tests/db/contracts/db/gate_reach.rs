//! A `manual` gate's reach decided by its `approve_when` (ADR-0091 §2), the
//! same in both stores: an approval passes the gate with its Attempt minted
//! closed and `GateResolved` carrying the condition; a wait opens with the
//! decision journalled right after its `AttemptStarted`; and nothing is
//! written once an intervention landed since the decision's reads, or once
//! the wait is open. The `gate.resolve` decision a reach was decided with is
//! recorded with the reach, and only when the reach is written.

use super::*;
use scarab_engine::ports::SCHEDULER_LEASE;
use scarab_engine::{
    EventPayload, GateCondition, GateConditionNotApproved, GateReach, GateResolution, LeaderTerm,
};

pub(super) async fn leader(db: &dyn Db) -> LeaderTerm {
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
            None,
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
            &approval,
            None,
        )
        .await
        .unwrap(),
        None
    );

    // Waits: the wait opens, the decision right after its AttemptStarted.
    let run = RunId("waits".into());
    let step = gate(db, &run).await;
    let decided = GateConditionNotApproved {
        step: step.clone(),
        condition: condition(),
        reason: Some("`outputs.build.percent` has no value".into()),
    }
    .payload();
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
            None,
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
            &wait,
            None,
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
            &approval,
            None,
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

/// A `gate.resolve` decision for the gate `approve` of `run`, as the server
/// hands it to the store: its decision-log record as JSON.
fn policy_decision(id: &str, run: &RunId) -> serde_json::Value {
    let decision = scarab_policy::decision::PolicyDecision {
        checkpoint: scarab_policy::policy::Checkpoint::GateResolve,
        schema_version: scarab_policy::gate_resolve::SCHEMA_VERSION,
        input: serde_json::json!({ "condition": { "expression": "true" } }),
        policy_set_digest: "digest".into(),
        results: Vec::new(),
        outcome: scarab_policy::decision::DecisionOutcome::Allow,
    };
    serde_json::to_value(scarab_policy::store::DecisionRecord {
        id: id.into(),
        org: "acme".into(),
        project: Some("web".into()),
        run_id: Some(run.0.clone()),
        step_id: Some("approve".into()),
        attempt: None,
        decision,
        at: 7,
    })
    .unwrap()
}

/// The decision is recorded exactly when the reach is: a reach that writes
/// nothing (an intervention since its reads, a wait already open) records
/// no decision, so a recorded approval by condition always happened.
async fn a_reach_records_its_policy_decision_only_when_written(
    db: &dyn Db,
    log: &dyn scarab_policy::store::PolicyStore,
) {
    let leader = leader(db).await;
    let wait = |step: &StepId| {
        GateReach::Waits(
            GateConditionNotApproved {
                step: step.clone(),
                condition: condition(),
                reason: Some("not you".into()),
            }
            .payload(),
        )
    };

    // An intervention since the reads: no reach, no decision.
    let run = RunId("stale-decision".into());
    let step = gate(db, &run).await;
    let stale = seq(db, &run).await + 1;
    let decision = policy_decision("d-stale", &run);
    let wrote = db
        .decide_gate_reach(
            &leader,
            &run,
            &step,
            stale,
            Timestamp(5),
            Timestamp(7),
            &wait(&step),
            Some(&decision),
        )
        .await
        .unwrap();
    assert_eq!(wrote, None);
    assert!(log.decisions_for_run(&run.0).await.unwrap().is_empty());

    // Written: the decision with it. Decided again while the wait is open:
    // nothing more.
    let run = RunId("decision".into());
    let step = gate(db, &run).await;
    for id in ["d-1", "d-2"] {
        db.decide_gate_reach(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            Timestamp(5),
            Timestamp(7),
            &wait(&step),
            Some(&policy_decision(id, &run)),
        )
        .await
        .unwrap();
    }
    let recorded: Vec<String> = log
        .decisions_for_run(&run.0)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.id)
        .collect();
    assert_eq!(recorded, ["d-1"]);
}

mod decide_gate_reach_records_its_policy_decision {
    use super::*;

    #[tokio::test]
    async fn in_memory() {
        let db = InMemoryDb::new();
        let log = std::sync::Arc::new(scarab_testkit::InMemoryPolicies::new());
        db.record_policy_decisions_in(log.clone());
        a_reach_records_its_policy_decision_only_when_written(&db, log.as_ref()).await;
    }

    #[tokio::test]
    async fn postgres() {
        let Some(tdb) = migrated_db().await else {
            eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
            return;
        };
        let db = PostgresDb::with_pool(tdb.pool.clone());
        db.migrate().await.unwrap();
        a_reach_records_its_policy_decision_only_when_written(&db, &db).await;
        tdb.cleanup().await;
    }
}

/// A Step's `skip_when` reach (ADR-0094 §1), the same in both stores: a
/// skip moves the Step `Pending → Skipped` with its decision in one write;
/// a decision that did not skip writes its record and moves nothing; and
/// nothing is written once an intervention landed since the reads, once
/// the Step left `Pending`, or once its latest Attempt moved.
async fn decide_skip_when_writes_once_and_only_on_its_reads(db: &dyn Db) {
    let leader = leader(db).await;
    let skip = |step: &StepId, run: &RunId| {
        vec![
            scarab_engine::EventKind {
                version: scarab_engine::EVENT_VERSION,
                run: run.clone(),
                kind: scarab_engine::StepSkippedByCondition {
                    step: step.clone(),
                    condition: condition(),
                }
                .payload(),
                at: Timestamp(7),
            },
            scarab_engine::EventKind {
                version: scarab_engine::EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::StepTransitioned {
                    step: step.clone(),
                    from: StepStatus::Pending,
                    to: StepStatus::Skipped,
                },
                at: Timestamp(7),
            },
        ]
    };

    // Skipped: one write, the record before the transition.
    let run = RunId("skipped".into());
    let step = gate(db, &run).await;
    let events = skip(&step, &run);
    let s = seq(db, &run).await;
    assert!(db
        .decide_skip_when(&leader, &run, &step, s, None, StepStatus::Skipped, &events)
        .await
        .unwrap());
    assert_eq!(
        db.steps_of_run(&run).await.unwrap()[0].status,
        StepStatus::Skipped
    );
    let kinds: Vec<EventPayload> = db
        .events(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        events.into_iter().map(|e| e.kind).collect::<Vec<_>>()
    );
    // The Step left `Pending`: a second decision writes nothing.
    assert!(!db
        .decide_skip_when(
            &leader,
            &run,
            &step,
            s,
            None,
            StepStatus::Skipped,
            &skip(&step, &run)
        )
        .await
        .unwrap());

    // Not skipped: the record alone, the Step stays `Pending`.
    let run = RunId("not-skipped".into());
    let step = gate(db, &run).await;
    let record = vec![scarab_engine::EventKind {
        version: scarab_engine::EVENT_VERSION,
        run: run.clone(),
        kind: scarab_engine::SkipWhenNotSkipped {
            step: step.clone(),
            condition: condition(),
            reason: "`skip_when` is false".into(),
            error: false,
        }
        .payload(),
        at: Timestamp(7),
    }];
    assert!(db
        .decide_skip_when(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            None,
            StepStatus::Pending,
            &record
        )
        .await
        .unwrap());
    assert_eq!(
        db.steps_of_run(&run).await.unwrap()[0].status,
        StepStatus::Pending
    );
    assert_eq!(db.events(&run).await.unwrap().len(), 1);

    // An intervention since the reads, or an Attempt minted since: nothing.
    let run = RunId("stale".into());
    let step = gate(db, &run).await;
    let stale = seq(db, &run).await + 1;
    assert!(!db
        .decide_skip_when(
            &leader,
            &run,
            &step,
            stale,
            None,
            StepStatus::Skipped,
            &skip(&step, &run)
        )
        .await
        .unwrap());
    let s = seq(db, &run).await;
    db.open_gate_wait(&leader, &run, &step, s, Timestamp(1), Timestamp(1))
        .await
        .unwrap()
        .expect("the wait opens");
    assert!(!db
        .decide_skip_when(
            &leader,
            &run,
            &step,
            seq(db, &run).await,
            None,
            StepStatus::Skipped,
            &skip(&step, &run)
        )
        .await
        .unwrap());
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Pending);
    assert!(db
        .events(&run)
        .await
        .unwrap()
        .iter()
        .all(|e| scarab_engine::StepSkippedByCondition::from_payload(&e.kind).is_none()));
}

contract_test!(
    decide_skip_when,
    decide_skip_when_writes_once_and_only_on_its_reads
);

/// An intervention that leaves `step` of `run` `Pending` on the same Attempt,
/// as a Rerun of a Step it needs does.
async fn intervene(db: &dyn Db, run: &RunId, step: &StepId) {
    use scarab_engine::{InterventionWrite, RunIntervention, StepChange};
    db.commit_intervention(
        None,
        &RunIntervention {
            run: run.clone(),
            guard: db.run_guard(run).await.unwrap().unwrap(),
            at: Timestamp(5),
            writes: vec![InterventionWrite::Step(StepChange {
                step: step.clone(),
                from: StepStatus::Pending,
                to: StepStatus::Pending,
                frontier: None,
                stamp: None,
                events: Vec::new(),
                outbox: Vec::new(),
            })],
        },
    )
    .await
    .unwrap();
}

/// A gate found reached by a read from before a Rerun opens no wait: the Step
/// it needs may be running again. A read from after it opens one.
/// Kills: a wait opened on the gate's status alone.
async fn a_gate_wait_opens_only_at_the_count_it_read(db: &dyn Db) {
    let leader = leader(db).await;
    let run = RunId("wait".into());
    let step = gate(db, &run).await;
    let read = seq(db, &run).await;
    intervene(db, &run, &step).await;
    let open = async |count| {
        db.open_gate_wait(&leader, &run, &step, count, Timestamp(1), Timestamp(1))
            .await
            .unwrap()
    };
    assert_eq!(open(read).await, None);
    assert!(db.steps_of_run(&run).await.unwrap()[0].attempts.is_empty());
    assert!(db.events(&run).await.unwrap().is_empty());
    assert!(open(seq(db, &run).await).await.is_some());
}

contract_test!(
    gate_wait_read_before_a_rerun,
    a_gate_wait_opens_only_at_the_count_it_read
);

/// Admission's three writes of a Step (a promotion, a skip for unchanged
/// inputs, a transition), the same in both stores: each lands at the
/// intervention count read with the Steps, and writes nothing (status, input
/// signature, events) once an intervention landed since, even one that left
/// the Step `Pending` on the same Attempt with its signature kept, as a Rerun
/// of a Step it needs does.
/// Kills: a write guarded by the Step's status alone.
async fn admission_moves_a_step_only_at_the_count_it_read(db: &dyn Db) {
    use scarab_engine::{AttemptFrontier, EventKind, EVENT_VERSION};
    let leader = leader(db).await;
    let step = StepId("test".into());
    for (write, to) in [
        ("promote", StepStatus::Ready),
        ("skip-unchanged", StepStatus::Succeeded),
        ("transition", StepStatus::Skipped),
    ] {
        let run = RunId(write.into());
        seed_run_and_step(db, &run, &step).await;
        db.set_step_input(&run, &step, Some("sig")).await.unwrap();
        let events = [EventKind {
            version: EVENT_VERSION,
            run: run.clone(),
            kind: EventPayload::StepTransitioned {
                step: step.clone(),
                from: StepStatus::Pending,
                to,
            },
            at: Timestamp(7),
        }];
        let attempt_at = async |count: u64| match write {
            "promote" => {
                db.promote_step(&leader, &run, &step, count, "sig-2", &events)
                    .await
            }
            "skip-unchanged" => {
                db.skip_unchanged_step(&leader, &run, &step, count, "sig", &events)
                    .await
            }
            _ => {
                db.commit_step_transition(
                    &run,
                    &step,
                    StepStatus::Pending,
                    to,
                    AttemptFrontier::Any,
                    Some(count),
                    None,
                    &events,
                    &[],
                )
                .await
            }
        };

        let (read, steps) = db.steps_with_rearm_seq(&run).await.unwrap();
        assert_eq!(steps, db.steps_of_run(&run).await.unwrap(), "{write}");
        intervene(db, &run, &step).await;

        let stale = attempt_at(read).await;
        assert!(
            matches!(stale, Err(DbError::Conflict)),
            "{write}: {stale:?}"
        );
        let (now, steps) = db.steps_with_rearm_seq(&run).await.unwrap();
        assert_eq!(now, read + 1, "{write}");
        assert_eq!(steps[0].status, StepStatus::Pending, "{write}");
        assert_eq!(
            db.step_input(&run, &step).await.unwrap().as_deref(),
            Some("sig"),
            "{write}"
        );
        assert!(db.events(&run).await.unwrap().is_empty(), "{write}");

        attempt_at(now).await.unwrap();
        let (after, steps) = db.steps_with_rearm_seq(&run).await.unwrap();
        assert_eq!(after, now, "{write}: an admission write is no intervention");
        assert_eq!(steps[0].status, to, "{write}");
        assert_eq!(db.events(&run).await.unwrap().len(), 1, "{write}");
    }
}

contract_test!(
    admission_step_moves,
    admission_moves_a_step_only_at_the_count_it_read
);
