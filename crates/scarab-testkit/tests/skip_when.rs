//! A Step's `skip_when` (ADR-0094) on the pure engine: decided once when the
//! Step is reached, before a gate's wait and before a container Step's
//! launch. True: the Step is Skipped by condition, the Steps after it are
//! Skipped, and the Run settles `Succeeded`. Not true: a gate waits as
//! without the key, a container Step runs, and one whose condition has no
//! value fails with failure class `config`. A Rerun that reaches it again
//! decides again; one behind it is refused; Ask anyway re-arms a gate
//! without it, and a gate a person rejected asks a person for the rest of
//! the Run.
//!
//! Classical: the real scheduler over the in-memory Db, a fake clock and a
//! fake executor.

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    ask_anyway, guarded_off_steps, reject_gate, release_gate, rerun_step, retry_step,
    skip_when_reach, skipped_by_condition, waiting_gates, AttemptOutcome, Clock, Db, Executor,
    GateRejection, RerunError, RunId, RunStatus, Scheduler, SkipWhenReach, StepId, StepRun,
    StepSpec, StepStatus, Timestamp,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};
use serde_json::json;

fn run_id() -> RunId {
    RunId("r1".into())
}

fn id(s: &str) -> StepId {
    StepId(s.into())
}

fn spec() -> StepSpec {
    serde_json::from_value(json!({ "image": "img", "command": ["x"], "env": [] })).unwrap()
}

/// One Step of a [`World`]: its id, its needs, whether it is a `manual`
/// gate, and its `skip_when`.
struct S<'a>(&'a str, &'a [&'a str], bool, Option<&'a str>);

struct World {
    db: InMemoryDb,
    clock: FakeClock,
    exec: FakeExecutor,
}

/// `skip_when` of the deploy Pipeline of ADR-0094 §1.
const NO_CHANGES: &str = "outputs.build.changes == 0";

impl World {
    async fn new(steps: &[S<'_>]) -> World {
        let w = World {
            db: InMemoryDb::new(),
            clock: FakeClock::new(1_000),
            exec: FakeExecutor::new(),
        };
        w.create_run(&run_id(), steps).await;
        w
    }

    /// Run `run` of `steps`, beside the others of this World.
    async fn create_run(&self, run: &RunId, steps: &[S<'_>]) {
        let db = &self.db;
        db.create_run(run, 1, 1, Timestamp(1_000)).await.unwrap();
        let mut ir_steps = Vec::new();
        for S(step, needs, gate, skip_when) in steps {
            let needs_ids: Vec<StepId> = needs.iter().map(|n| id(n)).collect();
            let stored = (!gate).then(spec);
            db.create_step_run(
                run,
                &id(step),
                stored.as_ref(),
                &needs_ids,
                Timestamp(1_000),
            )
            .await
            .unwrap();
            let mut ir = json!({ "id": step, "needs": needs });
            if *gate {
                db.set_step_gate(run, &id(step), "manual", None)
                    .await
                    .unwrap();
                ir["gate"] = json!({ "kind": "manual" });
            } else {
                ir["image"] = json!("img");
            }
            if let Some(c) = skip_when {
                ir["skip_when"] = json!(c);
            }
            ir_steps.push(ir);
        }
        db.store_run_ir(run, &json!({ "ir_version": 5, "steps": ir_steps }))
            .await
            .unwrap();
    }

    /// `build` → `approve` (a `manual` gate with `skip_when`) → `deploy`.
    async fn deploy_pipeline() -> World {
        World::new(&[
            S("build", &[], false, None),
            S("approve", &["build"], true, Some(NO_CHANGES)),
            S("deploy", &["approve"], false, None),
        ])
        .await
    }

    async fn tick(&self) {
        self.tick_run(&run_id()).await;
    }

    async fn tick_run(&self, run: &RunId) {
        Scheduler::new(
            &self.db as &dyn Db,
            &self.clock as &dyn Clock,
            &self.exec as &dyn Executor,
            "sched",
        )
        .with_outbox_visibility_ms(0)
        .tick(run)
        .await
        .unwrap();
    }

    /// `build` succeeds publishing `results`, and the scheduler runs until
    /// nothing changes.
    async fn build_publishes(&self, results: serde_json::Value) {
        self.exec
            .set_results("build", serde_json::from_value(results).unwrap());
        self.settle().await;
    }

    /// Tick until the run stops moving, every Step that launches
    /// succeeding. A gate Skipped by condition is never listed as waiting.
    async fn settle(&self) {
        for _ in 0..8 {
            let steps = self.steps().await;
            let skipped = skipped_by_condition(&self.events().await, &steps);
            for g in waiting_gates(&steps) {
                assert!(!skipped.contains(&g.step), "{} waits", g.step.0);
            }
            self.exec.script_outcome(ExecState::Succeeded);
            self.tick().await;
        }
    }

    async fn steps(&self) -> Vec<StepRun> {
        self.db.steps_of_run(&run_id()).await.unwrap()
    }

    async fn step(&self, name: &str) -> StepRun {
        self.steps()
            .await
            .into_iter()
            .find(|s| s.step.0 == name)
            .unwrap()
    }

    async fn events(&self) -> Vec<scarab_engine::EventKind> {
        self.db.events(&run_id()).await.unwrap()
    }

    async fn reach(&self, step: &str) -> Option<SkipWhenReach> {
        skip_when_reach(&self.events().await, &id(step))
    }

    async fn run_status(&self) -> Option<RunStatus> {
        self.db.run_status(&run_id()).await.unwrap()
    }
}

#[tokio::test]
async fn a_gate_skipped_by_condition_skips_the_steps_after_it_and_the_run_succeeds() {
    let w = World::deploy_pipeline().await;
    w.build_publishes(json!({ "changes": 0 })).await;

    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Skipped);
    assert!(
        gate.attempts.is_empty(),
        "no wait opened: {:?}",
        gate.attempts
    );
    match w.reach("approve").await {
        Some(SkipWhenReach::Skipped { condition }) => {
            assert_eq!(condition.expression, NO_CHANGES);
            assert_eq!(condition.values["outputs.build.changes"], json!(0));
        }
        other => panic!("not skipped by condition: {other:?}"),
    }
    assert_eq!(w.step("deploy").await.status, StepStatus::Skipped);
    assert_eq!(w.run_status().await, Some(RunStatus::Succeeded));
    assert!(
        guarded_off_steps(&w.events().await).is_empty(),
        "a skip by condition is never guarded off"
    );
}

#[tokio::test]
async fn a_gate_its_condition_does_not_skip_waits_for_a_person() {
    let w = World::deploy_pipeline().await;
    w.build_publishes(json!({ "changes": 3 })).await;

    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(gate.attempts.len(), 1);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Running);
    assert!(matches!(
        w.reach("approve").await,
        Some(SkipWhenReach::NotSkipped { error: false, .. })
    ));
    assert_eq!(w.run_status().await, Some(RunStatus::Suspended));
    // Decided once for the reach: the record is not written again.
    let records = w
        .events()
        .await
        .iter()
        .filter(|e| scarab_engine::SkipWhenNotSkipped::from_payload(&e.kind).is_some())
        .count();
    assert_eq!(records, 1);

    release_gate(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.step("deploy").await.status, StepStatus::Succeeded);
}

/// A gate whose condition has no value is decided as without the key; a
/// container Step whose condition has no value fails when it is reached,
/// once, without an Attempt.
#[tokio::test]
async fn a_condition_with_no_value_waits_on_a_gate_and_fails_a_container_step() {
    let w = World::new(&[
        S("build", &[], false, None),
        S("approve", &["build"], true, Some(NO_CHANGES)),
        S("apply", &["build"], false, Some(NO_CHANGES)),
    ])
    .await;
    w.build_publishes(json!({})).await;

    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Running);

    // Failed when it was reached, with the decision: no Attempt is minted,
    // so nothing is claimed or launched, nothing retries it, and a deploy
    // Step would not reach its Run's commit point.
    let apply = w.step("apply").await;
    assert_eq!(apply.status, StepStatus::Failed);
    assert!(apply.attempts.is_empty(), "{:?}", apply.attempts);
    match w.reach("apply").await {
        Some(SkipWhenReach::NotSkipped {
            condition,
            reason,
            error: true,
        }) => {
            assert_eq!(condition.expression, NO_CHANGES);
            assert_eq!(reason, "`outputs.build.changes` has no value");
        }
        other => panic!("{other:?}"),
    }
    assert!(!apply.is_allowed_failure());
}

#[tokio::test]
async fn a_container_step_its_condition_does_not_skip_runs() {
    let w = World::new(&[
        S("build", &[], false, None),
        S("apply", &["build"], false, Some(NO_CHANGES)),
    ])
    .await;
    w.build_publishes(json!({ "changes": 2 })).await;
    assert_eq!(w.step("apply").await.status, StepStatus::Succeeded);
    assert_eq!(w.run_status().await, Some(RunStatus::Succeeded));
}

#[tokio::test]
async fn a_rerun_of_the_upstream_decides_again_and_a_rerun_behind_the_skip_is_refused() {
    let w = World::deploy_pipeline().await;
    w.build_publishes(json!({ "changes": 0 })).await;
    assert_eq!(w.step("approve").await.status, StepStatus::Skipped);

    let refused = rerun_step(&w.db, &w.clock, &run_id(), &id("deploy"), None).await;
    assert!(
        matches!(
            &refused,
            Err(RerunError::BehindSkippedByCondition { step, skipped })
                if step.0 == "deploy" && skipped.0 == "approve"
        ),
        "{refused:?}"
    );

    rerun_step(&w.db, &w.clock, &run_id(), &id("build"), Some("bob".into()))
        .await
        .unwrap();
    w.build_publishes(json!({ "changes": 4 })).await;
    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending, "decided again: it waits");
    assert_eq!(
        gate.attempts.last().unwrap().outcome,
        AttemptOutcome::Running
    );
    assert_eq!(w.step("deploy").await.status, StepStatus::Pending);
}

#[tokio::test]
async fn ask_anyway_re_arms_the_gate_without_its_condition() {
    let w = World::deploy_pipeline().await;
    w.build_publishes(json!({ "changes": 0 })).await;

    // Refused on a Step that is not a gate, and on a gate not skipped by
    // its condition.
    let not_gate = ask_anyway(&w.db, &w.clock, None, &run_id(), &id("build"), None, None).await;
    assert!(
        matches!(not_gate, Err(RerunError::AskAnywayNotManual(_))),
        "{not_gate:?}"
    );

    ask_anyway(
        &w.db,
        &w.clock,
        None,
        &run_id(),
        &id("approve"),
        Some("alice".into()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        w.reach("approve").await,
        Some(SkipWhenReach::AskedAnyway {
            by: Some("alice".into())
        })
    );
    w.settle().await;
    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending, "it waits for a person");
    assert_eq!(gate.attempts.len(), 1);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Running);
    assert_eq!(w.step("deploy").await.status, StepStatus::Pending);
    assert_eq!(w.run_status().await, Some(RunStatus::Suspended));

    let again = ask_anyway(&w.db, &w.clock, None, &run_id(), &id("approve"), None, None).await;
    assert!(
        matches!(again, Err(RerunError::NotSkippedByCondition(_))),
        "{again:?}"
    );

    release_gate(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.step("deploy").await.status, StepStatus::Succeeded);
    assert_eq!(w.run_status().await, Some(RunStatus::Succeeded));
}

impl World {
    /// `name` waits for a person, on an open wait.
    async fn assert_waits(&self, name: &str) {
        let gate = self.step(name).await;
        assert_eq!(gate.status, StepStatus::Pending, "{name} waits");
        assert_eq!(
            gate.attempts.last().map(|a| a.outcome),
            Some(AttemptOutcome::Running),
            "{name} has an open wait"
        );
    }

    async fn reject(&self, gate: &str, by: &str) {
        let rejected = reject_gate(
            &self.db,
            &self.clock,
            &run_id(),
            &id(gate),
            GateRejection {
                by,
                reason: "not now",
                via: None,
                wait: None,
            },
        )
        .await
        .unwrap();
        assert!(rejected);
        self.settle().await;
    }

    /// `build` → `approve` asked anyway by alice, waiting for a person.
    async fn asked_anyway(&self) {
        self.build_publishes(json!({ "changes": 0 })).await;
        assert_eq!(self.step("approve").await.status, StepStatus::Skipped);
        ask_anyway(
            &self.db,
            &self.clock,
            None,
            &run_id(),
            &id("approve"),
            Some("alice".into()),
            None,
        )
        .await
        .unwrap();
        self.settle().await;
        self.assert_waits("approve").await;
    }
}

/// The scheduler skips a gate asked anyway once nothing needs it (a Rerun
/// of `other`, another need of `deploy`, failed), and brings it back when a
/// Retry makes `deploy` wait again: the same reach, so it still waits for
/// the person asked for.
#[tokio::test]
async fn a_gate_asked_anyway_still_waits_when_the_scheduler_brings_it_back() {
    let w = World::new(&[
        S("build", &[], false, None),
        S("approve", &["build"], true, Some(NO_CHANGES)),
        S("other", &[], false, None),
        S("deploy", &["approve", "other"], false, None),
    ])
    .await;
    w.asked_anyway().await;

    rerun_step(&w.db, &w.clock, &run_id(), &id("other"), None)
        .await
        .unwrap();
    w.exec.clear_scripted_outcomes();
    w.exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    for _ in 0..8 {
        w.tick().await;
    }
    assert_eq!(w.step("other").await.status, StepStatus::Failed);
    assert_eq!(w.step("deploy").await.status, StepStatus::Skipped);
    assert_eq!(w.step("approve").await.status, StepStatus::Skipped);
    assert_eq!(w.run_status().await, Some(RunStatus::Failed));

    retry_step(&w.db, &w.clock, &run_id(), &id("other"), None)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.step("other").await.status, StepStatus::Succeeded);
    w.assert_waits("approve").await;
    assert_eq!(
        w.reach("approve").await,
        Some(SkipWhenReach::AskedAnyway {
            by: Some("alice".into())
        })
    );
    assert_eq!(w.step("deploy").await.status, StepStatus::Pending);
    assert_eq!(w.run_status().await, Some(RunStatus::Suspended));
}

impl World {
    /// The reach of `approve` asks a person, naming carol, who rejected it.
    async fn asks_carol_again(&self) {
        self.assert_waits("approve").await;
        assert_eq!(
            self.reach("approve").await,
            Some(SkipWhenReach::AskedAgain {
                rejected_by: "carol".into()
            })
        );
        assert_eq!(self.step("deploy").await.status, StepStatus::Pending);
        assert_eq!(self.run_status().await, Some(RunStatus::Suspended));
    }
}

/// A person's rejection holds for the rest of the Run: whatever re-arms
/// the gate (a Retry, a Rerun of it while it waits, a Rerun of `build` with
/// the same Results or with others), it waits for a person and its
/// `skip_when` is not decided again. A new Run decides afresh.
#[tokio::test]
async fn a_gate_a_person_rejected_asks_a_person_for_the_rest_of_the_run() {
    let w = World::deploy_pipeline().await;
    w.asked_anyway().await;
    w.reject("approve", "carol").await;
    assert_eq!(w.step("approve").await.status, StepStatus::Failed);
    assert_eq!(w.run_status().await, Some(RunStatus::Failed));

    retry_step(
        &w.db,
        &w.clock,
        &run_id(),
        &id("approve"),
        Some("dave".into()),
    )
    .await
    .unwrap();
    w.settle().await;
    w.asks_carol_again().await;

    // A Rerun of the gate while it waits.
    rerun_step(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    w.asks_carol_again().await;

    // A Rerun of `build` with the same Results, then with others.
    for changes in [0, 5] {
        rerun_step(&w.db, &w.clock, &run_id(), &id("build"), None)
            .await
            .unwrap();
        w.build_publishes(json!({ "changes": changes })).await;
        w.asks_carol_again().await;
    }
    let asked = w
        .events()
        .await
        .iter()
        .filter(|e| scarab_engine::GateAskedAgain::from_payload(&e.kind).is_some())
        .count();
    assert_eq!(asked, 4, "one record per reach");

    release_gate(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.step("deploy").await.status, StepStatus::Succeeded);
    assert_eq!(w.run_status().await, Some(RunStatus::Succeeded));

    // A new Run of the same Pipeline decides by condition.
    let next = RunId("r2".into());
    w.create_run(
        &next,
        &[
            S("build", &[], false, None),
            S("approve", &["build"], true, Some(NO_CHANGES)),
            S("deploy", &["approve"], false, None),
        ],
    )
    .await;
    w.exec.set_results(
        "build",
        serde_json::from_value(json!({ "changes": 0 })).unwrap(),
    );
    for _ in 0..8 {
        w.exec.script_outcome(ExecState::Succeeded);
        w.tick_run(&next).await;
    }
    let events = w.db.events(&next).await.unwrap();
    assert!(matches!(
        skip_when_reach(&events, &id("approve")),
        Some(SkipWhenReach::Skipped { .. })
    ));
    assert_eq!(
        w.db.run_status(&next).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// A wait that expires is not a rejection, and it does not clear an
/// earlier one: the Retry after it still asks a person.
#[tokio::test]
async fn a_retry_after_an_expiry_still_asks_the_person_who_rejected_it() {
    let w = World::deploy_pipeline().await;
    let mut ir = w.db.run_ir(&run_id()).await.unwrap().unwrap();
    ir["steps"][1]["gate"]["expires_after"] = json!(300);
    w.db.store_run_ir(&run_id(), &ir).await.unwrap();
    w.asked_anyway().await;
    w.reject("approve", "carol").await;
    retry_step(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    w.asks_carol_again().await;

    w.clock.advance(301_000);
    w.settle().await;
    assert_eq!(w.step("approve").await.status, StepStatus::Failed);
    retry_step(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    w.asks_carol_again().await;
}

/// Only a `manual` gate asks a person: a timer, external or plugin gate
/// asked anyway would pass with no one asked.
#[tokio::test]
async fn ask_anyway_is_refused_on_a_gate_that_is_not_manual() {
    let w = World::deploy_pipeline().await;
    w.db.set_step_gate(&run_id(), &id("approve"), "timer", Some(60))
        .await
        .unwrap();
    w.build_publishes(json!({ "changes": 0 })).await;
    assert_eq!(w.step("approve").await.status, StepStatus::Skipped);
    let refused = ask_anyway(&w.db, &w.clock, None, &run_id(), &id("approve"), None, None).await;
    match refused {
        Err(e @ RerunError::AskAnywayNotManual(_)) => {
            assert!(
                e.to_string()
                    .contains("only a manual gate can ask a person"),
                "{e}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// A gate asked anyway waits for a person: its `approve_when`, true from
/// the same Results, does not release it.
#[tokio::test]
async fn a_gate_asked_anyway_does_not_decide_its_approve_when() {
    let w = World::deploy_pipeline().await;
    let mut ir = w.db.run_ir(&run_id()).await.unwrap().unwrap();
    ir["steps"][1]["approve_when"] = json!(NO_CHANGES);
    w.db.store_run_ir(&run_id(), &ir).await.unwrap();
    w.build_publishes(json!({ "changes": 0 })).await;
    assert_eq!(w.step("approve").await.status, StepStatus::Skipped);

    ask_anyway(&w.db, &w.clock, None, &run_id(), &id("approve"), None, None)
        .await
        .unwrap();
    w.settle().await;
    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending, "it waits for a person");
    assert_eq!(
        gate.attempts.last().unwrap().outcome,
        AttemptOutcome::Running
    );
    assert_eq!(w.step("deploy").await.status, StepStatus::Pending);
}

/// A Step with no needs is reached on the first pass, among the events Run
/// creation's guarded-off skips are read from by position: its skip is
/// still never read as guarded off, and a Rerun of it decides again.
#[tokio::test]
async fn a_step_with_no_needs_skipped_by_condition_is_not_guarded_off() {
    let w = World::new(&[
        S("lone", &[], false, Some("true")),
        S("after", &["lone"], false, None),
    ])
    .await;
    w.settle().await;

    assert_eq!(w.step("lone").await.status, StepStatus::Skipped);
    assert_eq!(w.step("after").await.status, StepStatus::Skipped);
    assert_eq!(w.run_status().await, Some(RunStatus::Succeeded));
    let events = w.events().await;
    assert!(guarded_off_steps(&events).is_empty());
    assert!(skipped_by_condition(&events, &w.steps().await).contains(&id("lone")));

    let behind = rerun_step(&w.db, &w.clock, &run_id(), &id("after"), None).await;
    assert!(
        matches!(behind, Err(RerunError::BehindSkippedByCondition { .. })),
        "{behind:?}"
    );
    rerun_step(&w.db, &w.clock, &run_id(), &id("lone"), None)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.step("lone").await.status, StepStatus::Skipped);
    let skips = w
        .events()
        .await
        .iter()
        .filter(|e| scarab_engine::StepSkippedByCondition::from_payload(&e.kind).is_some())
        .count();
    assert_eq!(skips, 2, "the Rerun decided again");
}

/// A Run stored at IR version 6 (0.23) kept the scope its `skip_when`
/// reads in `skip_scope`, where a matrix need is the list of its legs. A
/// newer server reads it there (ADR-0095 §1): with no change in any leg it
/// skips the Step, with one it runs it.
#[tokio::test]
async fn a_run_stored_with_a_skip_scope_reads_its_matrix_need_as_a_list() {
    const NO_CHANGES_IN_ANY_LEG: &str = "outputs.plan.all(i, i.results.changes == 0)";
    let legs = ["plan[phase=base]", "plan[phase=app]"];
    for (app_changes, want) in [(0, StepStatus::Skipped), (2, StepStatus::Succeeded)] {
        let w = World::new(&[
            S(legs[0], &[], false, None),
            S(legs[1], &[], false, None),
            S("apply", &legs, false, Some(NO_CHANGES_IN_ANY_LEG)),
        ])
        .await;
        // The IR as a 0.23 server stored it.
        let mut ir = w.db.run_ir(&run_id()).await.unwrap().unwrap();
        ir["ir_version"] = json!(6);
        let leg = |phase: &str| json!({ "step": format!("plan[phase={phase}]"), "matrix": { "phase": phase } });
        ir["steps"][2]["skip_scope"] = json!({
            "inputs": "run",
            "outputs": {
                "plan": { "instances": [leg("base"), leg("app")] },
                (legs[0]): { "step": legs[0] },
                (legs[1]): { "step": legs[1] },
            },
        });
        w.db.store_run_ir(&run_id(), &ir).await.unwrap();
        for (leg, changes) in legs.iter().zip([0, app_changes]) {
            w.exec.set_results(
                leg,
                serde_json::from_value(json!({ "changes": changes })).unwrap(),
            );
        }
        w.settle().await;

        assert_eq!(w.step("apply").await.status, want, "{app_changes}");
        assert_eq!(
            w.run_status().await,
            Some(RunStatus::Succeeded),
            "{app_changes}"
        );
    }
}
