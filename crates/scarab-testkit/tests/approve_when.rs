//! A `manual` gate's `approve_when` (ADR-0091 §2) on the pure engine: decided
//! once when the gate is reached, from the Results and statuses upstream of
//! it. True, and the `gate.resolve` Policies allow it: the gate passes with
//! no wait ever open, journalled as `GateResolved` with the condition and
//! the values it read. Anything else: the wait opens as for any `manual`
//! gate, with the reason journalled beside it.
//!
//! Classical: the real scheduler over the in-memory Db, a fake clock, and a
//! fake executor whose `check_condition` plays the Policies.

use std::collections::BTreeMap;

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    reject_gate, release_gate, rerun_step, waiting_gates, AttemptOutcome, Clock, Db, EventKind,
    EventPayload, Executor, GateCondition, GateConditionNotApproved, GateReach, GateRejection,
    RunId, RunStatus, Scheduler, StepId, StepRun, StepSpec, StepStatus, Timestamp,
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

struct World {
    db: InMemoryDb,
    clock: FakeClock,
    exec: FakeExecutor,
}

impl World {
    /// `build` → `approve` (a `manual` gate with `condition`) → `deploy`;
    /// `build` publishes `results`. Each gate of `gates` is a further copy
    /// of `approve` (a matrix's instances), with its coordinate.
    async fn new(condition: &str, gates: &[(&str, &[(&str, &str)])]) -> World {
        World::with_build(condition, gates, spec()).await
    }

    /// [`World::new`] with `build` launched from `build_spec`.
    async fn with_build(
        condition: &str,
        gates: &[(&str, &[(&str, &str)])],
        build_spec: StepSpec,
    ) -> World {
        let w = World {
            db: InMemoryDb::new(),
            clock: FakeClock::new(1_000),
            exec: FakeExecutor::new(),
        };
        let (db, run) = (&w.db, run_id());
        db.create_run(&run, 1, 1, Timestamp(1_000)).await.unwrap();
        db.create_step_run(&run, &id("build"), Some(&build_spec), &[], Timestamp(1_000))
            .await
            .unwrap();
        let mut ir_steps = vec![json!({ "id": "build", "image": "img" })];
        for (gate, coordinate) in gates {
            db.create_step_run(&run, &id(gate), None, &[id("build")], Timestamp(1_000))
                .await
                .unwrap();
            db.set_step_gate(&run, &id(gate), "manual", None)
                .await
                .unwrap();
            let matrix: BTreeMap<&str, &str> = coordinate.iter().copied().collect();
            ir_steps.push(json!({
                "id": gate,
                "needs": ["build"],
                "gate": { "kind": "manual", "approve_when": condition },
                "matrix_values": matrix,
            }));
            let deploy = format!("deploy-{gate}");
            db.create_step_run(
                &run,
                &id(&deploy),
                Some(&spec()),
                &[id(gate)],
                Timestamp(1_000),
            )
            .await
            .unwrap();
        }
        db.store_run_ir(&run, &json!({ "steps": ir_steps }))
            .await
            .unwrap();
        w
    }

    async fn tick(&self) {
        Scheduler::new(
            &self.db as &dyn Db,
            &self.clock as &dyn Clock,
            &self.exec as &dyn Executor,
            "sched",
        )
        .with_outbox_visibility_ms(0)
        .tick(&run_id())
        .await
        .unwrap();
    }

    /// `build` succeeds publishing `results`, and the scheduler runs until
    /// nothing changes.
    async fn build_publishes(&self, results: serde_json::Value) {
        self.exec
            .set_results("build", serde_json::from_value(results).unwrap());
        self.exec.script_outcome(ExecState::Succeeded);
        self.settle().await;
    }

    /// Tick until the run's steps and status stop moving, every deploy
    /// that launches succeeding.
    async fn settle(&self) {
        for _ in 0..8 {
            // Assert at every pass: a gate approved by condition is never
            // listed as waiting.
            self.assert_no_wait_shown_for_an_approved_gate().await;
            self.exec.script_outcome(ExecState::Succeeded);
            self.tick().await;
        }
    }

    async fn assert_no_wait_shown_for_an_approved_gate(&self) {
        let steps = self.steps().await;
        let events = self.events().await;
        for g in waiting_gates(&steps) {
            assert!(
                !events.iter().any(|e| matches!(&e.kind,
                    EventPayload::GateResolved { step, condition: Some(_), .. } if step == &g.step)),
                "{} is listed as waiting after its condition approved it",
                g.step.0
            );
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

    async fn events(&self) -> Vec<EventKind> {
        self.db.events(&run_id()).await.unwrap()
    }

    /// Every decision journalled for `gate`: `Ok(condition)` for an
    /// approval, `Err((condition, reason))` for a wait.
    async fn decisions(
        &self,
        gate: &str,
    ) -> Vec<Result<GateCondition, (GateCondition, Option<String>)>> {
        self.events()
            .await
            .into_iter()
            .filter_map(|e| match e.kind {
                EventPayload::GateResolved {
                    step,
                    condition: Some(c),
                    passed: true,
                    by: None,
                    ..
                } if step.0 == gate => Some(Ok(c)),
                other => GateConditionNotApproved::from_payload(&other)
                    .filter(|d| d.step.0 == gate)
                    .map(|d| Err((d.condition, d.reason))),
            })
            .collect()
    }
}

const COVERAGE: &str = "outputs.build.percent >= 80";

fn approve() -> [(&'static str, &'static [(&'static str, &'static str)]); 1] {
    [("approve", &[])]
}

#[tokio::test]
async fn a_true_condition_approves_the_gate_and_the_steps_after_it_run() {
    let w = World::new(COVERAGE, &approve()).await;
    w.build_publishes(json!({ "percent": 91.2 })).await;

    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Succeeded);
    assert_eq!(gate.attempts.len(), 1);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Succeeded);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1, "{decided:?}");
    let condition = decided[0].clone().expect("approved");
    assert_eq!(condition.expression, COVERAGE);
    assert_eq!(condition.values["outputs.build.percent"], json!(91.2));
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Succeeded);
    assert_eq!(
        w.db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    // The Policies were asked once, with the condition and its values.
    let asks = w.exec.condition_asks();
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].1, condition);
}

#[tokio::test]
async fn a_false_condition_opens_the_wait_for_a_person() {
    let w = World::new(COVERAGE, &approve()).await;
    w.build_publishes(json!({ "percent": 61 })).await;

    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(gate.attempts.len(), 1);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Running);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1, "decided once: {decided:?}");
    let (condition, reason) = decided[0].clone().expect_err("waits");
    assert_eq!(reason, None, "a plain false gives no reason");
    assert_eq!(condition.values["outputs.build.percent"], json!(61));
    assert!(
        w.exec.condition_asks().is_empty(),
        "only true is decided by the Policies"
    );
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Pending);
    assert_eq!(
        w.db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );
    // A person releases it as any manual gate.
    release_gate(&w.db, &w.clock, &run_id(), &id("approve"), None)
        .await
        .unwrap();
    w.settle().await;
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Succeeded);
}

#[tokio::test]
async fn a_result_the_step_did_not_publish_waits_with_the_reason() {
    let w = World::new(COVERAGE, &approve()).await;
    w.build_publishes(json!({})).await;

    assert_eq!(w.step("approve").await.status, StepStatus::Pending);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1);
    let (condition, reason) = decided[0].clone().expect_err("waits");
    assert_eq!(
        reason.as_deref(),
        Some("`outputs.build.percent` has no value")
    );
    assert!(condition.values.is_empty());
}

/// A Run stored before the declared-Results check (its IR names no
/// version, so it predates every one) whose need succeeded and published
/// nothing: `!has(...)` of it has no value, as it did when the Run was
/// created, and the gate waits (ADR-0095 §3).
#[tokio::test]
async fn an_older_run_whose_need_published_nothing_waits() {
    let w = World::new("!has(outputs.build.percent)", &approve()).await;
    w.build_publishes(json!({})).await;

    assert_eq!(w.step("build").await.status, StepStatus::Succeeded);
    assert_eq!(w.step("approve").await.status, StepStatus::Pending);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1, "{decided:?}");
    let (_, reason) = decided[0].clone().expect_err("waits");
    assert_eq!(
        reason.as_deref(),
        Some("`outputs.build.percent` has no value")
    );
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Pending);
}

/// The same older Run reading `outputs` whole: `size(outputs) == 0` is
/// true of a need that published nothing, and has no value there.
#[tokio::test]
async fn an_older_run_reading_outputs_whole_waits() {
    let w = World::new("size(outputs) == 0", &approve()).await;
    w.build_publishes(json!({})).await;

    assert_eq!(w.step("approve").await.status, StepStatus::Pending);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1, "{decided:?}");
    let (_, reason) = decided[0].clone().expect_err("waits");
    assert_eq!(reason.as_deref(), Some("`build` published no Result"));
}

/// An allowed failure publishes no Results, so `!has(...)` of one is true;
/// the gate waits anyway, naming the Step (ADR-0095 §3).
#[tokio::test]
async fn a_condition_over_an_allowed_failure_waits_with_the_step_named() {
    let build: StepSpec = serde_json::from_value(json!({
        "image": "img", "command": ["x"], "env": [],
        "allow_failure": { "exit_codes": [1] },
    }))
    .unwrap();
    let w = World::with_build("!has(outputs.build.percent)", &approve(), build).await;
    w.exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    w.settle().await;

    assert!(w.step("build").await.is_allowed_failure());
    assert_eq!(w.step("approve").await.status, StepStatus::Pending);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1, "{decided:?}");
    let (_, reason) = decided[0].clone().expect_err("waits");
    assert_eq!(reason.as_deref(), Some("`build` was an allowed failure"));
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Pending);
}

#[tokio::test]
async fn a_policy_deny_leaves_the_gate_waiting_with_its_reason() {
    let w = World::new(COVERAGE, &approve()).await;
    w.exec
        .refuse_condition("approve", "policy `p`: a person decides");
    w.build_publishes(json!({ "percent": 99 })).await;

    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(gate.attempts[0].outcome, AttemptOutcome::Running);
    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 1);
    let (condition, reason) = decided[0].clone().expect_err("waits");
    assert_eq!(reason.as_deref(), Some("policy `p`: a person decides"));
    assert_eq!(condition.values["outputs.build.percent"], json!(99));
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Pending);
}

#[tokio::test]
async fn a_rerun_of_the_upstream_decides_again_from_the_new_results() {
    let w = World::new(COVERAGE, &approve()).await;
    w.build_publishes(json!({ "percent": 61 })).await;
    assert_eq!(w.step("approve").await.status, StepStatus::Pending);

    rerun_step(&w.db, &w.clock, &run_id(), &id("build"), Some("bob".into()))
        .await
        .unwrap();
    w.build_publishes(json!({ "percent": 85 })).await;

    let decided = w.decisions("approve").await;
    assert_eq!(decided.len(), 2, "one decision per reach: {decided:?}");
    assert!(decided[0].is_err(), "the first reach waited");
    let second = decided[1].clone().expect("the second reach approved");
    assert_eq!(second.values["outputs.build.percent"], json!(85));
    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Succeeded);
    assert_eq!(
        gate.attempts.iter().map(|a| a.outcome).collect::<Vec<_>>(),
        [AttemptOutcome::Superseded, AttemptOutcome::Succeeded],
        "the first wait closed with the rerun; the second reach opened none"
    );
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Succeeded);
}

/// A person rejected the gate: a Rerun of `build` whose new Results make
/// the condition true does not approve it. Its wait asks a person, for the
/// rest of the Run.
#[tokio::test]
async fn a_condition_never_approves_a_gate_a_person_rejected_in_the_run() {
    let w = World::new(COVERAGE, &approve()).await;
    w.build_publishes(json!({ "percent": 61 })).await;
    reject_gate(
        &w.db,
        &w.clock,
        &run_id(),
        &id("approve"),
        GateRejection {
            by: "carol",
            reason: "coverage is low",
            via: None,
            wait: None,
        },
    )
    .await
    .unwrap();
    w.settle().await;
    assert_eq!(w.step("approve").await.status, StepStatus::Failed);

    rerun_step(&w.db, &w.clock, &run_id(), &id("build"), None)
        .await
        .unwrap();
    w.build_publishes(json!({ "percent": 85 })).await;

    assert_eq!(
        w.decisions("approve").await.len(),
        1,
        "decided once, before the rejection"
    );
    let gate = w.step("approve").await;
    assert_eq!(gate.status, StepStatus::Pending);
    assert_eq!(
        gate.attempts.last().map(|a| a.outcome),
        Some(AttemptOutcome::Running)
    );
    assert_eq!(
        scarab_engine::skip_when_reach(&w.events().await, &id("approve")),
        Some(scarab_engine::SkipWhenReach::AskedAgain {
            rejected_by: "carol".into()
        })
    );
    assert_eq!(w.step("deploy-approve").await.status, StepStatus::Pending);
}

#[tokio::test]
async fn a_matrix_gate_decides_each_combination_from_its_own_values() {
    let w = World::new(
        "matrix.os == 'linux' && outputs.build.percent >= 80",
        &[
            ("approve[os=linux]", &[("os", "linux")]),
            ("approve[os=mac]", &[("os", "mac")]),
        ],
    )
    .await;
    w.build_publishes(json!({ "percent": 90 })).await;

    assert_eq!(
        w.step("approve[os=linux]").await.status,
        StepStatus::Succeeded
    );
    let mac = w.step("approve[os=mac]").await;
    assert_eq!(mac.status, StepStatus::Pending);
    assert_eq!(mac.attempts[0].outcome, AttemptOutcome::Running);
    let (condition, _) = w.decisions("approve[os=mac]").await[0]
        .clone()
        .expect_err("mac waits");
    assert_eq!(condition.values["matrix.os"], json!("mac"));
}

/// A pass that finds the wait open does not decide again: neither a new
/// scheduler (a restart, a new leader) nor the next tick.
#[tokio::test]
async fn the_condition_is_decided_once_per_reach() {
    let w = World::new(COVERAGE, &approve()).await;
    w.build_publishes(json!({ "percent": 61 })).await;
    // The Result changes after the decision (as if read again): nothing
    // decides it again.
    w.exec.set_results("build", Default::default());
    for _ in 0..3 {
        w.tick().await;
    }
    assert_eq!(w.decisions("approve").await.len(), 1);
}

/// The write is fenced on the Run's interventions: a decision made from
/// reads older than a Rerun writes nothing, and the next pass decides from
/// the new Results.
#[tokio::test]
async fn a_decision_older_than_a_rerun_writes_nothing() {
    let w = World::new(COVERAGE, &approve()).await;
    w.exec.set_results(
        "build",
        serde_json::from_value(json!({ "percent": 99 })).unwrap(),
    );
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick().await; // build ✓; the gate is not decided yet in this pass
    let before = w.db.run_guard(&run_id()).await.unwrap().unwrap();
    rerun_step(&w.db, &w.clock, &run_id(), &id("build"), None)
        .await
        .unwrap();
    let leader =
        w.db.lease(scarab_engine::ports::SCHEDULER_LEASE, "sched", 60_000)
            .await
            .unwrap()
            .held_by(scarab_engine::ports::SCHEDULER_LEASE, "sched")
            .expect("the scheduler's lease");
    let wrote =
        w.db.decide_gate_reach(
            &leader,
            &run_id(),
            &id("approve"),
            before.rearm_seq,
            Timestamp(1_000),
            Timestamp(1_000),
            &GateReach::Waits(
                GateConditionNotApproved {
                    step: id("approve"),
                    condition: GateCondition {
                        expression: COVERAGE.into(),
                        values: Default::default(),
                    },
                    reason: None,
                }
                .payload(),
            ),
            None,
        )
        .await
        .unwrap();
    assert_eq!(wrote, None);
    assert!(w.decisions("approve").await.is_empty());
}
