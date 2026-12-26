//! ADR-0047 terminal-state semantics on the pure engine:
//!
//! - `Failed` — code produced a failing verdict (Step, Timeout, cancelled):
//!   the developer signal.
//! - `DeadLettered` — the system could not obtain a verdict (infra retries
//!   exhausted, Lost): the operator signal, with diagnostics on the event log.
//! - Gate expiry (opt-in, indefinite default) fails an unapproved gate.
//! - The opt-in active-time run budget cancels in-flight work and fails the
//!   run; gate-suspended time never counts.

use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    reject_gate, release_gate, rerun_step, AttemptOutcome, Clock, Db, EventKind, EventPayload,
    ExecError, Executor, FailureKind, GateRejection, InfraCondition, LaunchHold, OutboxId,
    OutboxMessage, RunId, RunStatus, Scheduler, StepId, StepRun, StepSpec, StepStatus, Timestamp,
    LAUNCH_STEP, MAX_DELIVERY_ATTEMPTS, REFUSED_LAUNCH_TRIES,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

const RUN: &str = "r1";

fn run_id() -> RunId {
    RunId(RUN.into())
}

fn spec() -> StepSpec {
    serde_json::from_value(serde_json::json!({
        "image": "img",
        "command": ["x"],
        "env": [],
    }))
    .unwrap()
}

async fn tick(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor) {
    fleet(db, clock, exec).tick(&run_id()).await.unwrap();
}

fn failed(class: FailureClass) -> ExecState {
    ExecState::Failed {
        exit_code: None,
        class,
        cause: None,
    }
}

async fn events(db: &InMemoryDb) -> Vec<EventPayload> {
    db.events(&run_id())
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

/// Seed a one-step run with the given per-step IR json.
async fn seed_one_step(db: &InMemoryDb, step_ir: serde_json::Value) {
    let at = Timestamp(1_000);
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &StepId("s".into()), Some(&spec()), &[], at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": [step_ir] }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn infra_exhaustion_dead_letters_the_run_with_diagnostics() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_one_step(&db, serde_json::json!({ "id": "s", "image": "img" })).await;
    for _ in 0..3 {
        exec.script_outcome(failed(FailureClass::Infra {
            never_started: true,
        }));
    }

    for _ in 0..4 {
        tick(&db, &clock, &exec).await;
    }

    // The system never obtained a verdict → the OPERATOR signal.
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    let evs = events(&db).await;
    let reason = evs
        .iter()
        .find_map(|e| match e {
            EventPayload::RunDeadLettered { reason } => Some(reason.clone()),
            _ => None,
        })
        .expect("diagnostics on the event log");
    assert!(reason.contains("step `s`"), "{reason}");
    assert!(
        evs.iter().any(|e| matches!(
            e,
            EventPayload::RunTransitioned {
                to: RunStatus::DeadLettered,
                ..
            }
        )),
        "transition_run(.., DeadLettered) actually produced"
    );
}

#[tokio::test]
async fn lost_exhaustion_dead_letters_the_run() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_one_step(
        &db,
        serde_json::json!({ "id": "s", "image": "img", "retry": { "max": 1 } }),
    )
    .await;

    tick(&db, &clock, &exec).await; // a1 Running
    exec.kill(scarab_engine::ports::ExecHandle(format!(
        "fake://{RUN}/s/a1"
    )));
    tick(&db, &clock, &exec).await; // Lost → retry (assertion present)
    exec.kill(scarab_engine::ports::ExecHandle(format!(
        "fake://{RUN}/s/a2"
    )));
    for _ in 0..3 {
        tick(&db, &clock, &exec).await; // a2 launches, is lost, budget exhausted
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered),
        "Lost without a verdict is the operator signal"
    );
}

#[tokio::test]
async fn step_and_timeout_verdicts_fail_the_run_not_dead_letter() {
    for class in [FailureClass::Step, FailureClass::Timeout] {
        let (db, clock, exec) = (
            InMemoryDb::new(),
            FakeClock::new(1_000),
            FakeExecutor::new(),
        );
        // Even with retries configured and exhausted: a verdict exists.
        seed_one_step(
            &db,
            serde_json::json!({ "id": "s", "image": "img", "retry": { "max": 1 } }),
        )
        .await;
        exec.script_outcome(failed(class));
        exec.script_outcome(failed(class));

        for _ in 0..3 {
            tick(&db, &clock, &exec).await;
        }

        assert_eq!(
            db.run_status(&run_id()).await.unwrap(),
            Some(RunStatus::Failed),
            "{class:?} is the developer signal"
        );
        assert!(
            !events(&db)
                .await
                .iter()
                .any(|e| matches!(e, EventPayload::RunDeadLettered { .. })),
            "{class:?}: no dead-letter diagnostics"
        );
    }
}

/// Regression (ADR-0047): a permanent config/admission rejection (`Config`)
/// fails fast — a single attempt, no auto-retry even with `retry:` configured —
/// and settles the run as `Failed` (the developer signal), NOT `DeadLettered`.
/// It is the twin of never-started infra (the process never ran) but is
/// author-fixable, so it must not churn the infra auto-retry budget nor be
/// mislabeled an operator problem.
#[tokio::test]
async fn config_rejection_fails_fast_as_a_developer_verdict() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    // Retries are configured, yet a Config rejection is still not retried.
    seed_one_step(
        &db,
        serde_json::json!({ "id": "s", "image": "img", "retry": { "max": 3 } }),
    )
    .await;
    exec.script_outcome(failed(FailureClass::Config));

    for _ in 0..4 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed),
        "a config rejection is a developer verdict, not an operator dead-letter"
    );
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Failed);
    assert_eq!(
        steps[0].attempts.len(),
        1,
        "fail fast: exactly one attempt, no auto-retry despite retry: max 3"
    );
    assert!(
        !events(&db)
            .await
            .iter()
            .any(|e| matches!(e, EventPayload::RunDeadLettered { .. })),
        "no dead-letter diagnostics for an author-fixable config error"
    );
}

#[tokio::test]
async fn unapproved_gate_expires_at_its_deadline_and_fails_the_run() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    let (build, gate) = (StepId("build".into()), StepId("approve".into()));
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &build, Some(&spec()), &[], at)
        .await
        .unwrap();
    db.create_step_run(&run_id(), &gate, None, std::slice::from_ref(&build), at)
        .await
        .unwrap();
    db.set_step_gate(&run_id(), &gate, "manual", None)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": [
            { "id": "build", "image": "img" },
            { "id": "approve", "gate": { "kind": "manual", "expires_after": 300 },
              "needs": ["build"] },
        ]}),
    )
    .await
    .unwrap();

    exec.script_outcome(ExecState::Succeeded);
    for _ in 0..3 {
        tick(&db, &clock, &exec).await; // build succeeds; gate suspends the run
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );

    // Within the deadline: still waiting (default would be forever).
    clock.advance(299_000);
    tick(&db, &clock, &exec).await;
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );

    // Past the deadline: the gate fails, the run resumes and settles Failed —
    // a code verdict ("nobody approved in time"), not a dead-letter.
    clock.advance(2_000);
    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    let gate_step = steps.iter().find(|s| s.step == gate).unwrap();
    assert_eq!(gate_step.status, StepStatus::Failed);
    assert!(
        events(&db).await.iter().any(|e| matches!(e,
            EventPayload::GateExpired { step } if step == &gate)),
        "GateExpired surfaced on the event log"
    );
}

#[tokio::test]
async fn run_budget_counts_active_time_only_and_fails_on_exhaustion() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    let step = StepId("s".into());
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step, Some(&spec()), &[], at)
        .await
        .unwrap();
    // Budget: 60s of ACTIVE time.
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "budget": 60,
            "steps": [{ "id": "s", "image": "img" }] }),
    )
    .await
    .unwrap();

    tick(&db, &clock, &exec).await; // a1 Running (unscripted poll default)
    clock.advance(30_000);
    tick(&db, &clock, &exec).await; // 30s active — within budget
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running)
    );

    clock.advance(31_000); // 61s active — exhausted
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed),
        "budget exhaustion is a liveness verdict — Failed, not DeadLettered"
    );
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(
        steps[0].status,
        StepStatus::Cancelled,
        "in-flight step cancelled"
    );
    assert!(
        events(&db).await.iter().any(|e| matches!(
            e,
            EventPayload::RunBudgetExhausted {
                budget_ms: 60_000,
                ..
            }
        )),
        "diagnostics on the event log"
    );
}

/// Regression (ADR-0047): the run's active-time budget counts only time spent
/// in `Running`, so time the run sat queued in `Pending` before admission ever
/// launched it does NOT bill the budget. The old accounting billed wall-clock
/// since creation, so a run that waited out a long queue was failed the instant
/// it started — before doing any work.
#[tokio::test]
async fn budget_ignores_time_queued_before_the_run_started() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    let step = StepId("s".into());
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step, Some(&spec()), &[], at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "budget": 60,
            "steps": [{ "id": "s", "image": "img" }] }),
    )
    .await
    .unwrap();
    // The `RunCreated` anchor the real event log carries (the in-memory
    // create_run omits it): without it, "wall time since creation" and "since
    // first Running" coincide and the queue gap below would be invisible.
    db.append_event(&EventKind {
        version: 1,
        run: run_id(),
        kind: EventPayload::RunCreated,
        at,
    })
    .await
    .unwrap();

    // The run sits queued for 10 hours before admission ever runs it.
    clock.advance(10 * 3_600_000);
    tick(&db, &clock, &exec).await; // Pending → Running; a1 launches at the 10h mark
    tick(&db, &clock, &exec).await; // budget check sees ~0s of ACTIVE time
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running),
        "queue time is not active time — a 10h wait must not blow a 60s budget"
    );
}

/// Regression (ADR-0047 / ADR-0056): a Rerun of a budget-carrying run must make
/// progress, not re-fail on the first tick. Time the run spent `Failed` awaiting
/// a human Rerun is idle, not active compute, so it must not bill the budget.
/// The old accounting billed wall-clock since creation, so any Rerun of a run
/// older than its budget re-failed at once (the reported bug).
#[tokio::test]
async fn rerun_after_failure_does_not_bill_idle_time_to_the_budget() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    let step = StepId("s".into());
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step, Some(&spec()), &[], at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "budget": 60,
            "steps": [{ "id": "s", "image": "img" }] }),
    )
    .await
    .unwrap();

    // The step fails on its verdict → the run settles Failed after only a moment
    // of active time (well under the 60s budget).
    exec.script_outcome(failed(FailureClass::Step));
    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );

    // It then sits Failed for 10 hours awaiting a human Rerun — idle, not active.
    clock.advance(10 * 3_600_000);
    rerun_step(&db, &clock, &run_id(), &step, Some("alice".into()))
        .await
        .unwrap();

    // The reopened run must NOT be instantly re-failed on the budget.
    tick(&db, &clock, &exec).await;
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running),
        "a Rerun must make progress, not re-fail on the idle time it spent Failed"
    );
}

/// Regression (ADR-0008/0023): a gate whose upstream can never succeed is
/// itself Skipped, so the run SETTLES to its verdict instead of hanging Running
/// on a gate that will never activate. Before the fix the gate lingered Pending
/// — the non-gate skip path `continue`s past gates and the gate pre-pass only
/// handled satisfied deps — so `advance` never saw an all-terminal DAG and the
/// run burned time until its budget (a liveness backstop) failed it.
#[tokio::test]
async fn gate_with_a_dead_dependency_is_skipped_so_the_run_settles() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    let (build, gate) = (StepId("build".into()), StepId("approve".into()));
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &build, Some(&spec()), &[], at)
        .await
        .unwrap();
    db.create_step_run(&run_id(), &gate, None, std::slice::from_ref(&build), at)
        .await
        .unwrap();
    db.set_step_gate(&run_id(), &gate, "manual", None)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": [
            { "id": "build", "image": "img" },
            { "id": "approve", "gate": "manual", "needs": ["build"] },
        ]}),
    )
    .await
    .unwrap();

    // build fails on its verdict → the gate downstream can never be approved.
    exec.script_outcome(failed(FailureClass::Step));
    for _ in 0..5 {
        tick(&db, &clock, &exec).await;
    }

    let steps = db.steps_of_run(&run_id()).await.unwrap();
    let gate_step = steps.iter().find(|s| s.step == gate).unwrap();
    assert_eq!(
        gate_step.status,
        StepStatus::Skipped,
        "a gate whose dep can never succeed must be Skipped, not left Pending"
    );
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed),
        "the run settles to its verdict instead of hanging Running on a dead gate"
    );
}

/// `build` → `approve` (manual gate) → `deploy`, and `build` → `test` →
/// `deploy`. With `leaf`, `approve` has no dependent: `deploy` needs `test`
/// alone.
async fn seed_gate_beside_a_sibling(db: &InMemoryDb, leaf: bool) {
    let at = Timestamp(1_000);
    let id = |s: &str| StepId(s.into());
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &id("build"), Some(&spec()), &[], at)
        .await
        .unwrap();
    db.create_step_run(&run_id(), &id("approve"), None, &[id("build")], at)
        .await
        .unwrap();
    db.set_step_gate(&run_id(), &id("approve"), "manual", None)
        .await
        .unwrap();
    db.create_step_run(&run_id(), &id("test"), Some(&spec()), &[id("build")], at)
        .await
        .unwrap();
    let deploy_needs = if leaf {
        vec![id("test")]
    } else {
        vec![id("approve"), id("test")]
    };
    db.create_step_run(&run_id(), &id("deploy"), Some(&spec()), &deploy_needs, at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": [
            { "id": "build", "image": "img" },
            { "id": "approve", "gate": "manual", "needs": ["build"] },
            { "id": "test", "image": "img", "needs": ["build"] },
            { "id": "deploy", "image": "img", "needs": deploy_needs },
        ]}),
    )
    .await
    .unwrap();
}

fn step_of<'a>(steps: &'a [scarab_engine::StepRun], id: &str) -> &'a scarab_engine::StepRun {
    steps.iter().find(|s| s.step.0 == id).unwrap()
}

/// git-bug 2c37802: `test` fails while `approve` waits, so `deploy` is
/// Skipped and no verdict on `approve` can change the Run. The gate ends
/// Skipped ("no longer needed") and the Run settles Failed at once, instead
/// of staying Suspended until someone acts or the gate expires.
#[tokio::test]
async fn a_waiting_gate_whose_dependents_all_finished_is_skipped_so_the_run_settles() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_gate_beside_a_sibling(&db, false).await;
    exec.script_outcome(ExecState::Succeeded); // build
    exec.script_outcome(failed(FailureClass::Step)); // test
    for _ in 0..6 {
        tick(&db, &clock, &exec).await;
    }

    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(step_of(&steps, "test").status, StepStatus::Failed);
    assert_eq!(step_of(&steps, "deploy").status, StepStatus::Skipped);
    let gate = step_of(&steps, "approve");
    assert_eq!(gate.status, StepStatus::Skipped, "{steps:?}");
    assert_eq!(
        gate.attempts.last().map(|a| a.outcome),
        Some(AttemptOutcome::Cancelled),
        "the gate's wait is closed, not left running: {:?}",
        gate.attempts
    );
    assert!(events(&db).await.iter().any(|e| matches!(e,
        EventPayload::StepSkipped { step, reason }
            if step.0 == "approve" && reason == scarab_engine::GATE_NO_LONGER_NEEDED)));
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed),
        "the Run settles on its verdict instead of waiting on a gate that cannot change it"
    );
}

/// A gate with no dependents keeps waiting after a sibling fails: its
/// verdict is the Run's outcome.
#[tokio::test]
async fn a_leaf_gate_keeps_waiting_after_a_sibling_fails() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_gate_beside_a_sibling(&db, true).await;
    exec.script_outcome(ExecState::Succeeded); // build
    exec.script_outcome(failed(FailureClass::Step)); // test
    for _ in 0..6 {
        tick(&db, &clock, &exec).await;
    }
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(step_of(&steps, "deploy").status, StepStatus::Skipped);
    assert_eq!(step_of(&steps, "approve").status, StepStatus::Pending);
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

/// A rerun of the failed sibling re-arms `deploy`; the gate skipped as no
/// longer needed goes back to waiting, so `deploy` waits on it again rather
/// than being skipped for a gate nobody refused.
#[tokio::test]
async fn a_rerun_of_the_failed_sibling_reopens_the_skipped_gate() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_gate_beside_a_sibling(&db, false).await;
    exec.script_outcome(ExecState::Succeeded); // build
    exec.script_outcome(failed(FailureClass::Step)); // test
    for _ in 0..6 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );

    rerun_step(&db, &clock, &run_id(), &StepId("test".into()), None)
        .await
        .unwrap();
    exec.script_outcome(ExecState::Succeeded); // test, again
    for _ in 0..6 {
        tick(&db, &clock, &exec).await;
    }
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(step_of(&steps, "test").status, StepStatus::Succeeded);
    assert_eq!(step_of(&steps, "deploy").status, StepStatus::Pending);
    let gate = step_of(&steps, "approve");
    assert_eq!(gate.status, StepStatus::Pending, "{steps:?}");
    assert_eq!(
        gate.attempts.last().map(|a| a.outcome),
        Some(AttemptOutcome::Running),
        "a new wait is open: {:?}",
        gate.attempts
    );
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

/// Gates `a` and `b` (manual, no needs) and `deploy`, which needs both.
/// With `ship` gates, also each of those gates and `ship`, which needs them:
/// a branch that nothing on `deploy`'s side settles.
async fn seed_deploy_behind_two_gates(db: &InMemoryDb, ship: &[&str]) {
    let at = Timestamp(1_000);
    let id = |s: &str| StepId(s.into());
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    let mut gates = vec!["a", "b"];
    gates.extend(ship);
    for &g in &gates {
        db.create_step_run(&run_id(), &id(g), None, &[], at)
            .await
            .unwrap();
        db.set_step_gate(&run_id(), &id(g), "manual", None)
            .await
            .unwrap();
    }
    db.create_step_run(
        &run_id(),
        &id("deploy"),
        Some(&spec()),
        &[id("a"), id("b")],
        at,
    )
    .await
    .unwrap();
    let mut ir_steps: Vec<serde_json::Value> = gates
        .iter()
        .map(|g| serde_json::json!({ "id": g, "gate": "manual" }))
        .collect();
    ir_steps.push(serde_json::json!({ "id": "deploy", "image": "img", "needs": ["a", "b"] }));
    if !ship.is_empty() {
        let needs: Vec<StepId> = ship.iter().map(|g| id(g)).collect();
        db.create_step_run(&run_id(), &id("ship"), Some(&spec()), &needs, at)
            .await
            .unwrap();
        ir_steps.push(serde_json::json!({ "id": "ship", "image": "img", "needs": ship }));
    }
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": ir_steps }),
    )
    .await
    .unwrap();
}

/// Reject gate `b` while `a` and `b` both wait, then run the scheduler.
async fn reject_b_with_a_waiting(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor) {
    for _ in 0..3 {
        tick(db, clock, exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended),
        "both gates wait"
    );
    reject_gate(
        db,
        clock,
        &run_id(),
        &StepId("b".into()),
        GateRejection {
            by: "carol",
            reason: "not this one",
            via: None,
            wait: None,
        },
    )
    .await
    .unwrap();
    for _ in 0..6 {
        tick(db, clock, exec).await;
    }
}

/// Whether gate `step` was Skipped as no longer needed.
async fn skipped_as_no_longer_needed(db: &InMemoryDb, step: &str) -> bool {
    events(db).await.iter().any(|e| {
        matches!(e,
        EventPayload::StepSkipped { step: s, reason }
            if s.0 == step && reason == scarab_engine::GATE_NO_LONGER_NEEDED)
    })
}

/// git-bug 92fb685: `deploy` needs gates `a` and `b`; a person rejects `b`
/// while `a` waits. `deploy` can never run, so it is Skipped, `a` ends
/// Skipped as no longer needed, and the Run ends Failed, as it would had
/// `b` been a container Step that failed. Before the fix the Run stayed
/// Suspended asking a person to decide `a`.
#[tokio::test]
async fn a_waiting_gate_beside_a_rejected_one_is_settled_so_the_run_fails() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_deploy_behind_two_gates(&db, &[]).await;
    reject_b_with_a_waiting(&db, &clock, &exec).await;

    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(step_of(&steps, "b").status, StepStatus::Failed);
    assert_eq!(step_of(&steps, "deploy").status, StepStatus::Skipped);
    let gate = step_of(&steps, "a");
    assert_eq!(gate.status, StepStatus::Skipped, "{steps:?}");
    assert_eq!(
        gate.attempts.last().map(|a| a.outcome),
        Some(AttemptOutcome::Cancelled),
        "the gate's wait is closed: {:?}",
        gate.attempts
    );
    assert!(skipped_as_no_longer_needed(&db, "a").await);
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
}

/// A Run Suspended on gate `w` next to gate `a`, Skipped as no longer
/// needed, stays Suspended: further passes neither reopen it nor put `a`
/// back, so they journal nothing.
#[tokio::test]
async fn a_run_suspended_beside_an_unneeded_gate_stays_suspended() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_deploy_behind_two_gates(&db, &["w"]).await;
    reject_b_with_a_waiting(&db, &clock, &exec).await;

    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(step_of(&steps, "deploy").status, StepStatus::Skipped);
    assert_eq!(step_of(&steps, "a").status, StepStatus::Skipped);
    assert!(skipped_as_no_longer_needed(&db, "a").await);
    assert_eq!(step_of(&steps, "w").status, StepStatus::Pending);
    assert_eq!(step_of(&steps, "ship").status, StepStatus::Pending);
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended),
        "`w` still waits and `ship` needs it"
    );

    let journalled = events(&db).await.len();
    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        events(&db).await.len(),
        journalled,
        "a pass over a Suspended Run with nothing new journals nothing: {:?}",
        &events(&db).await[journalled..]
    );
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );
}

/// The suspend check reads a gate Skipped as no longer needed as admission
/// does. A Rerun of `b` on a Run Suspended on `w` and `w2` re-arms
/// `deploy`, which needs `a`, Skipped so, and `b`, waiting again; no pass
/// runs in between. Approving `w` then asks whether the Run has more than
/// gate waits: `deploy` is behind `b` and `ship` behind `w2`, so it stays
/// Suspended and journals no reopen.
#[tokio::test]
async fn approving_a_gate_beside_one_skipped_as_unneeded_does_not_reopen_the_run() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_deploy_behind_two_gates(&db, &["w", "w2"]).await;
    reject_b_with_a_waiting(&db, &clock, &exec).await;
    assert!(skipped_as_no_longer_needed(&db, "a").await);
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );

    let journalled = events(&db).await.len();
    rerun_step(&db, &clock, &run_id(), &StepId("b".into()), None)
        .await
        .unwrap();
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(step_of(&steps, "deploy").status, StepStatus::Pending);
    assert_eq!(step_of(&steps, "a").status, StepStatus::Skipped);
    release_gate(&db, &clock, &run_id(), &StepId("w".into()), None)
        .await
        .unwrap();

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Suspended)
    );
    let since = events(&db).await.split_off(journalled);
    assert!(
        !since.iter().any(|e| matches!(
            e,
            EventPayload::RunTransitioned {
                to: RunStatus::Running,
                ..
            }
        )),
        "the Run never reopened: {since:?}"
    );
}

/// Regression (ADR-0056): the active-time budget is per-Take. A run that
/// exhausts its budget in one Take gets a FRESH ceiling on Rerun — prior-Take
/// active time does not carry over — while the ceiling still applies within the
/// new Take (auto-retries inside a Take accumulate; a human Rerun resets).
#[tokio::test]
async fn budget_is_per_take_a_rerun_starts_a_fresh_ceiling() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    let step = StepId("s".into());
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step, Some(&spec()), &[], at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "budget": 60,
            "steps": [{ "id": "s", "image": "img" }] }),
    )
    .await
    .unwrap();

    // Take 1: 61s of active time → budget exhausted, run Failed.
    tick(&db, &clock, &exec).await;
    clock.advance(61_000);
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );

    // Rerun opens Take 2 — the prior Take's 61s must NOT carry over.
    rerun_step(&db, &clock, &run_id(), &step, Some("alice".into()))
        .await
        .unwrap();
    tick(&db, &clock, &exec).await; // reopened; a fresh attempt launches
    clock.advance(30_000); // 30s into Take 2 — within the fresh 60s ceiling
    tick(&db, &clock, &exec).await;
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running),
        "Take 2 gets a fresh budget — prior-Take active time does not carry over"
    );

    // The ceiling still applies WITHIN Take 2: cross 60s of Take-2 active time.
    clock.advance(31_000); // 61s into Take 2
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed),
        "the per-Take ceiling still fires once THIS Take exceeds the budget"
    );
}

/// No budget configured = no run-level ceiling: a long-running run keeps going
/// (forward progress rests on step timeouts + gate expiry, so the step here
/// carries an explicit long `timeout:` to keep the step-deadline backstop out
/// of the picture).
#[tokio::test]
async fn no_budget_means_no_run_ceiling() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_one_step(
        &db,
        serde_json::json!({ "id": "s", "image": "img", "timeout": 500 * 3_600 }),
    )
    .await;

    tick(&db, &clock, &exec).await;
    clock.advance(100 * 3_600_000); // 100 hours — no budget, step deadline far off
    tick(&db, &clock, &exec).await;
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running)
    );
}

/// The test's scheduler. `tick_all` (the whole-fleet tick) also drains the
/// teardown intents (`reconcile_cancellations`) the per-run `tick` skips.
fn fleet<'a>(db: &'a InMemoryDb, clock: &'a FakeClock, exec: &'a FakeExecutor) -> Scheduler<'a> {
    Scheduler::new(
        db as &dyn Db,
        clock as &dyn Clock,
        exec as &dyn Executor,
        "sched",
    )
    .with_outbox_visibility_ms(0)
}

async fn tick_all(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor) {
    let isolated = fleet(db, clock, exec).tick_all().await.unwrap();
    assert!(isolated.is_empty(), "{isolated:?}");
}

/// Run `r1` with its one step `s` Running on a1, its unit launched.
async fn running_on_a1(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor) -> ExecHandle {
    let h = ExecHandle(format!("fake://{RUN}/s/a1"));
    for _ in 0..3 {
        tick_all(db, clock, exec).await;
    }
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Running, "{steps:?}");
    assert!(
        exec.launch_count(&h) > 0,
        "precondition: a1's unit launched"
    );
    h
}

/// The cancel paths' shared promise (git-bug e25c3b5): a step a terminal
/// verdict cancels has its in-flight attempt stamped `Cancelled`, and that
/// attempt's unit is torn down by a durable teardown intent even when the
/// inline best-effort cancel fails.
async fn assert_torn_down_through_its_intent(db: &InMemoryDb, exec: &FakeExecutor, h: &ExecHandle) {
    let steps = db.steps_of_run(&run_id()).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Cancelled);
    assert_eq!(
        steps[0].attempts.last().map(|a| a.outcome),
        Some(AttemptOutcome::Cancelled),
        "the in-flight attempt is stamped Cancelled: {:?}",
        steps[0].attempts
    );
    let cancels = exec
        .cancelled_handles()
        .iter()
        .filter(|c| **c == h.0)
        .count();
    assert!(
        cancels >= 2,
        "the inline cancel failed and nothing retried it: the unit outlives its Run \
         (cancel calls on {}: {cancels})",
        h.0
    );
    assert!(
        !db.outbox_key_pending(&format!("cancel:{RUN}:s/a1"))
            .await
            .unwrap(),
        "the CANCEL_ATTEMPT was drained"
    );
}

/// Regression (git-bug e25c3b5): budget exhaustion cancelled its steps with
/// only a best-effort inline cancel and wrote no attempt-scoped teardown, so a
/// unit whose inline cancel failed ran on past its failed Run.
#[tokio::test]
async fn budget_exhaustion_tears_down_the_unit_through_a_durable_intent() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    db.create_run(&run_id(), 1, 1, Timestamp(1_000))
        .await
        .unwrap();
    db.create_step_run(
        &run_id(),
        &StepId("s".into()),
        Some(&spec()),
        &[],
        Timestamp(1_000),
    )
    .await
    .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "budget": 60,
            "steps": [{ "id": "s", "image": "img" }] }),
    )
    .await
    .unwrap();
    let h = running_on_a1(&db, &clock, &exec).await;

    exec.fail_cancels(1);
    clock.advance(61_000);
    for _ in 0..3 {
        tick_all(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
    assert_torn_down_through_its_intent(&db, &exec, &h).await;
}

/// Regression (git-bug e25c3b5): dead-lettering a run (here a poison outbox
/// message, ADR-0047) moved its steps to `Cancelled` with no teardown at all,
/// so a live unit ran on, owned by nothing.
#[tokio::test]
async fn dead_lettering_a_run_tears_down_its_live_unit() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_one_step(&db, serde_json::json!({ "id": "s", "image": "img" })).await;
    let h = running_on_a1(&db, &clock, &exec).await;

    exec.fail_cancels(1);
    db.enqueue_outbox(&OutboxMessage {
        id: OutboxId(0),
        run: run_id(),
        kind: LAUNCH_STEP.to_string(),
        payload: serde_json::json!("garbage — not a LaunchIntent"),
        idempotency_key: "poison-1".to_string(),
        at: clock.now().await,
    })
    .await
    .unwrap();
    let sched = fleet(&db, &clock, &exec);
    for _ in 0..(MAX_DELIVERY_ATTEMPTS + 2) {
        sched.reconcile().await.unwrap();
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    for _ in 0..3 {
        tick_all(&db, &clock, &exec).await;
    }
    assert_torn_down_through_its_intent(&db, &exec, &h).await;
}

fn held(why: &str, refused: bool) -> ExecError {
    ExecError::Held(LaunchHold {
        condition: InfraCondition::new("CloudIdentityNotGiven", Some(why.to_string())),
        refused,
    })
}

/// Every condition event of the log: its message, and whether it ends one.
async fn conditions(db: &InMemoryDb) -> Vec<(String, bool)> {
    events(db)
        .await
        .into_iter()
        .filter_map(|e| match e {
            EventPayload::StepInfraCondition {
                message, held_ms, ..
            } => Some((message.unwrap(), held_ms.is_some())),
            _ => None,
        })
        .collect()
}

/// Tick a one-step Run, whose `launch` calls return `errors` first, `ticks`
/// times.
async fn launched_with(errors: Vec<ExecError>, ticks: u32) -> (InMemoryDb, FakeExecutor, StepRun) {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_one_step(&db, serde_json::json!({ "id": "s", "image": "img" })).await;
    exec.fail_launches(errors);
    for _ in 0..ticks {
        Scheduler::new(&db, &clock, &exec, "sched")
            .with_outbox_visibility_ms(0)
            .tick(&run_id())
            .await
            .unwrap();
    }
    let step = db.steps_of_run(&run_id()).await.unwrap().remove(0);
    (db, exec, step)
}

/// The server dies between failing a refused Step and the rest of giving up.
/// The redelivered intent keeps the refusal as the reason, launches nothing,
/// and ends what an earlier try may have created.
///
/// Kills: the unit's handle stored before the verdict, so that the
/// redelivery launches again, or polls a unit that is not there.
#[tokio::test]
async fn a_crash_while_giving_up_keeps_the_refusal_as_the_reason() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_one_step(&db, serde_json::json!({ "id": "s", "image": "img" })).await;
    exec.fail_launches((0..REFUSED_LAUNCH_TRIES).map(|_| held("the cloud answered 403", true)));
    for _ in 1..REFUSED_LAUNCH_TRIES {
        tick(&db, &clock, &exec).await;
    }
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let crash = reached.clone();
    db.interleave_before_next(
        "set_attempt_handle",
        Box::new(move || {
            Box::pin(async move {
                crash.notify_one();
                std::future::pending::<()>().await
            })
        }),
    );
    tokio::select! {
        _ = tick(&db, &clock, &exec) => panic!("the last try stores the unit's handle"),
        _ = reached.notified() => {}
    }

    for _ in 0..3 {
        tick_all(&db, &clock, &exec).await;
    }
    let step = db.steps_of_run(&run_id()).await.unwrap().remove(0);
    assert_eq!(step.status, StepStatus::Failed);
    assert_eq!(step.attempts[0].failure, Some(FailureKind::Config));
    let detail = step.attempts[0].failure_detail.as_deref().unwrap();
    assert!(detail.contains("answered 403"), "{detail}");
    let unit = FakeExecutor::handle_for(&step);
    assert_eq!(exec.launch_count(&unit), 0);
    assert!(exec.cancelled_handles().contains(&unit.0));
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
}

/// A launch that Scarab gives up on fails its Step with the reason (git-bug
/// 8faa9f4), in one Attempt: a refusal soon and as a configuration error,
/// anything else after the tries every failing launch gets, as the
/// platform's failure.
///
/// Kills: a Step that ends `Cancelled` with no reason; a refusal tried ten
/// times; a new Attempt for the same refusal.
#[tokio::test]
async fn a_step_that_could_not_be_launched_fails_with_the_reason() {
    let never = FailureKind::Infra {
        never_started: true,
    };
    let unknown = FailureKind::Infra {
        never_started: false,
    };
    type Error = fn() -> ExecError;
    let refused: Error = || held("the cloud answered 403", true);
    let silent: Error = || held("the cloud answered 503", false);
    let other: Error = || ExecError::Other("no route to the API".into());
    for (error, tries, kind, run, why) in [
        (
            refused,
            REFUSED_LAUNCH_TRIES,
            FailureKind::Config,
            RunStatus::Failed,
            "answered 403",
        ),
        (
            silent,
            MAX_DELIVERY_ATTEMPTS,
            never,
            RunStatus::DeadLettered,
            "answered 503",
        ),
        (
            other,
            MAX_DELIVERY_ATTEMPTS,
            unknown,
            RunStatus::DeadLettered,
            "could not start the step, and gave up after 10 tries",
        ),
    ] {
        let errors = |n: u32| (0..n).map(|_| error()).collect::<Vec<_>>();
        let (_, _, step) = launched_with(errors(tries - 1), tries - 1).await;
        assert_eq!(step.status, StepStatus::Running, "{why}: not given up yet");

        let (db, _, step) = launched_with(errors(tries), tries + 1).await;
        assert_eq!(step.status, StepStatus::Failed, "{why}");
        assert_eq!(step.attempts.len(), 1, "{why}");
        assert_eq!(step.attempts[0].failure, Some(kind), "{why}");
        let detail = step.attempts[0].failure_detail.as_deref().unwrap();
        assert!(detail.contains(why), "{detail}");
        assert_eq!(db.run_status(&run_id()).await.unwrap(), Some(run), "{why}");
    }
}

/// What holds a launch back is on the event log once while it stays the same,
/// and is ended when it changes and when the Step launches. A launch that
/// fails in any other way says why too.
///
/// Kills: a row for each try; a Step that runs and still reads as held.
#[tokio::test]
async fn a_held_launch_says_why_once_and_ends_it_when_the_step_launches() {
    let errors = vec![
        held("403", true),
        held("403", true),
        ExecError::Other("no route".into()),
    ];
    let (db, exec, step) = launched_with(errors, 4).await;
    assert_eq!(step.status, StepStatus::Running);
    assert_eq!(exec.launch_count(&FakeExecutor::handle_for(&step)), 1);
    let other = "Scarab could not start the step. Scarab tries again";
    let said: Vec<(String, bool)> = [("403", false), ("403", true), (other, false), (other, true)]
        .map(|(message, ends)| (message.to_string(), ends))
        .into();
    assert_eq!(conditions(&db).await, said);
}
