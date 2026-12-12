//! ADR-0047 retry-loop acceptance on the pure engine (InMemoryDb +
//! FakeExecutor, no Postgres/cluster):
//!
//! - never-started infra auto-retries within a bounded budget, no assertion;
//! - post-start infra / Step / Timeout / Lost retry only under the author's
//!   `retry:` assertion, each retry consuming the attempt budget;
//! - a retry mints a NEW Attempt (and therefore a new fence); re-adoption
//!   after a control-plane crash reuses the fence and consumes NO budget.

use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    Clock, Db, Executor, FailureKind, RunId, RunStatus, Scheduler, StepId, StepSpec, Timestamp,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

const RUN: &str = "r1";
const STEP: &str = "s";

fn run_id() -> RunId {
    RunId(RUN.into())
}

fn step_id() -> StepId {
    StepId(STEP.into())
}

fn spec() -> StepSpec {
    serde_json::from_value(serde_json::json!({
        "image": "img",
        "command": ["x"],
        "env": [],
    }))
    .unwrap()
}

/// Seed a one-step run; `retry_max` = the authored `retry: {max}` assertion.
async fn seed(db: &InMemoryDb, retry_max: Option<u32>) {
    let at = Timestamp(1_000);
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step_id(), Some(&spec()), &[], at)
        .await
        .unwrap();
    let step_ir = match retry_max {
        Some(max) => serde_json::json!({ "id": STEP, "image": "img",
            "retry": { "on": "failure", "max": max } }),
        None => serde_json::json!({ "id": STEP, "image": "img" }),
    };
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1, "steps": [step_ir] }),
    )
    .await
    .unwrap();
}

/// One scheduler cycle with instantly-reclaimable outbox leases, so each tick
/// re-polls in-flight work (models successive driver passes).
async fn tick(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor) {
    Scheduler::new(
        db as &dyn Db,
        clock as &dyn Clock,
        exec as &dyn Executor,
        "sched",
    )
    .with_outbox_visibility_ms(0)
    .tick(&run_id())
    .await
    .unwrap();
}

/// The FakeExecutor handle of attempt `a{n}` (mirrors its fence derivation).
fn handle(n: u32) -> ExecHandle {
    ExecHandle(format!("fake://{RUN}/{STEP}/a{n}"))
}

fn failed(class: FailureClass) -> ExecState {
    ExecState::Failed {
        exit_code: None,
        class,
        cause: None,
    }
}

async fn attempts(db: &InMemoryDb) -> Vec<scarab_engine::Attempt> {
    db.attempts_of_step(&run_id(), &step_id()).await.unwrap()
}

#[tokio::test]
async fn never_started_infra_auto_retries_to_success_without_config() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;
    exec.script_outcome(failed(FailureClass::Infra {
        never_started: true,
    }));
    exec.script_outcome(failed(FailureClass::Infra {
        never_started: true,
    }));
    exec.script_outcome(ExecState::Succeeded);

    for _ in 0..4 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let a = attempts(&db).await;
    // Three attempts: two auto-retried never-started failures, then success —
    // each retry a NEW attempt id (and thus a new fence).
    assert_eq!(
        a.iter().map(|x| x.id.0.as_str()).collect::<Vec<_>>(),
        ["a1", "a2", "a3"]
    );
    assert_eq!(
        a[0].failure,
        Some(FailureKind::Infra {
            never_started: true
        })
    );
    assert_eq!(
        a[1].failure,
        Some(FailureKind::Infra {
            never_started: true
        })
    );
    // Every fence launched exactly once — retries never reuse a fence.
    for n in 1..=3 {
        assert_eq!(exec.launch_count(&handle(n)), 1, "a{n}");
    }
}

#[tokio::test]
async fn never_started_infra_exhausts_its_bounded_budget() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;
    for _ in 0..3 {
        exec.script_outcome(failed(FailureClass::Infra {
            never_started: true,
        }));
    }

    for _ in 0..4 {
        tick(&db, &clock, &exec).await;
    }

    // Budget (3 attempts) exhausted with no verdict → DeadLettered (the
    // operator signal, ADR-0047), never an infinite loop.
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    assert_eq!(attempts(&db).await.len(), 3);
}

#[tokio::test]
async fn post_start_classes_fail_immediately_without_the_assertion() {
    for class in [
        FailureClass::Infra {
            never_started: false,
        },
        FailureClass::Step,
        FailureClass::Timeout,
    ] {
        let (db, clock, exec) = (
            InMemoryDb::new(),
            FakeClock::new(1_000),
            FakeExecutor::new(),
        );
        seed(&db, None).await;
        exec.script_outcome(failed(class));

        for _ in 0..2 {
            tick(&db, &clock, &exec).await;
        }

        // Terminal semantics (ADR-0047): a code verdict (Step/Timeout) fails
        // the run; a verdict-less post-start infra failure dead-letters it.
        let expected = match class {
            FailureClass::Infra { .. } | FailureClass::DepotUnavailable => RunStatus::DeadLettered,
            // Config/MissingInputs are never-started (not iterated here), but
            // fail fast to a developer verdict like Step/Timeout.
            FailureClass::Step
            | FailureClass::Timeout
            | FailureClass::Config
            | FailureClass::MissingInputs => RunStatus::Failed,
        };
        assert_eq!(
            db.run_status(&run_id()).await.unwrap(),
            Some(expected),
            "{class:?}"
        );
        // A side effect may exist: no retry without the author's assertion.
        assert_eq!(attempts(&db).await.len(), 1, "{class:?}");
    }
}

/// An attempt that ends before its process ran has its unit torn down, the
/// way the provisioning deadline already tears one down. The demo box
/// (2026-11-10): an Unschedulable Pod was kept after its attempt ended, its
/// forge-token Secret was deleted, and when CPU freed up the Pod was
/// scheduled, could never mount the Secret, and held its CPU request in Init.
/// Two of those made every later step Unschedulable. A unit whose process
/// ran is kept for inspection, as before.
#[tokio::test]
async fn a_failure_before_the_process_ran_tears_the_unit_down() {
    for (class, torn_down) in [
        (
            FailureClass::Infra {
                never_started: true,
            },
            true,
        ),
        (FailureClass::Config, true),
        (FailureClass::MissingInputs, true),
        (FailureClass::DepotUnavailable, true),
        (
            FailureClass::Infra {
                never_started: false,
            },
            false,
        ),
        (FailureClass::Step, false),
        (FailureClass::Timeout, false),
    ] {
        let (db, clock, exec) = (
            InMemoryDb::new(),
            FakeClock::new(1_000),
            FakeExecutor::new(),
        );
        seed(&db, None).await;
        exec.script_outcome(failed(class));
        tick(&db, &clock, &exec).await; // a1 launches
        tick(&db, &clock, &exec).await; // a1's poll reports the failure

        assert!(
            attempts(&db).await[0].failure.is_some(),
            "{class:?}: a1 settled"
        );
        assert_eq!(
            exec.cancelled_handles().contains(&handle(1).0),
            torn_down,
            "{class:?}"
        );
    }
}

#[tokio::test]
async fn configured_retry_covers_post_start_failures_and_consumes_budget() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, Some(2)).await; // 1 + max(2) = 3 attempts allowed
    exec.script_outcome(failed(FailureClass::Step));
    exec.script_outcome(failed(FailureClass::Timeout));
    exec.script_outcome(ExecState::Succeeded);

    for _ in 0..4 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let a = attempts(&db).await;
    assert_eq!(a.len(), 3);
    assert_eq!(a[0].failure, Some(FailureKind::Step));
    assert_eq!(a[1].failure, Some(FailureKind::Timeout));
}

/// Ticket e140121: an input snapshot gone from every tier (`MissingInputs`)
/// gets exactly ONE attempt — even against an author `retry:` budget, because
/// re-launching the identical spec cannot re-create evicted content — and the
/// run settles `Failed` (a developer-actionable verdict: Rerun/Retry widens to
/// the producing steps), never `DeadLettered` (the operator fixed nothing).
///
/// Mutations killed: mapping the class into `Infra { never_started: true }`
/// (the old behaviour — 3 futile pods, then a DeadLettered run), and letting
/// `retry:` cover it (2 more futile pods).
#[tokio::test]
async fn missing_inputs_fails_fast_to_a_failed_run_never_dead_lettered() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, Some(2)).await; // an author budget that must NOT apply
    exec.script_outcome(failed(FailureClass::MissingInputs));

    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed),
        "a developer verdict — the recovery (Rerun widening) is the author's move"
    );
    let a = attempts(&db).await;
    assert_eq!(a.len(), 1, "one attempt: retrying cannot re-create content");
    assert_eq!(a[0].failure, Some(FailureKind::MissingInputs));
}

#[tokio::test]
async fn configured_retry_exhausts_and_fails() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, Some(1)).await; // 2 attempts allowed
    exec.script_outcome(failed(FailureClass::Step));
    exec.script_outcome(failed(FailureClass::Step));

    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
    assert_eq!(attempts(&db).await.len(), 2);
}

#[tokio::test]
async fn author_retry_budget_resets_per_take_on_rerun() {
    // Regression (ADR-0056): the `retry:` budget is per-Take. A step that
    // exhausted its retries in Take 1 must retry AGAIN when a Rerun opens Take 2 —
    // the budget must not be billed against the flat cross-Take attempt history.
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, Some(2)).await; // 1 + max(2) = 3 attempts allowed PER TAKE
    for _ in 0..6 {
        exec.script_outcome(failed(FailureClass::Step));
    }

    // Take 1: initial + 2 retries = 3 attempts, then the step (and run) Failed.
    for _ in 0..6 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
    assert_eq!(attempts(&db).await.len(), 3, "take 1: initial + 2 retries");

    // Rerun opens Take 2 and re-arms the step with a fresh attempt.
    scarab_engine::rerun_step(
        &db as &dyn Db,
        &clock as &dyn Clock,
        &run_id(),
        &step_id(),
        Some("op".into()),
    )
    .await
    .unwrap();

    // Take 2: the budget RESETS — 3 more attempts (a4..a6), not zero.
    for _ in 0..6 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        attempts(&db).await.len(),
        6,
        "take 2 retries reset: 3 more attempts, not a single doomed one"
    );
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
}

#[tokio::test]
async fn lost_without_the_assertion_is_terminal_and_never_relaunched() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;

    // Tick 1: a1 launches and is Running (unscripted poll default).
    tick(&db, &clock, &exec).await;
    assert_eq!(exec.launch_count(&handle(1)), 1);

    // The backend loses the execution (vanished Pod / dead process).
    exec.kill(handle(1));

    // Tick 2: the stored handle turns the missing object into Lost — settled
    // terminally (no assertion), NOT blindly relaunched under the same fence.
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }

    // Lost = no verdict → the operator signal (ADR-0047).
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    let a = attempts(&db).await;
    assert_eq!(a.len(), 1, "Lost counted against the budget");
    assert_eq!(a[0].failure, Some(FailureKind::Lost));
    assert_eq!(
        exec.launch_count(&handle(1)),
        1,
        "the lost fence was never relaunched"
    );
}

#[tokio::test]
async fn lost_with_the_assertion_retries_on_a_new_fence() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, Some(1)).await; // 2 attempts allowed

    tick(&db, &clock, &exec).await; // a1 Running
    exec.kill(handle(1));
    exec.script_outcome(ExecState::Succeeded); // consumed by a2's poll

    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let a = attempts(&db).await;
    assert_eq!(
        a.iter().map(|x| x.id.0.as_str()).collect::<Vec<_>>(),
        ["a1", "a2"],
        "the retry minted a NEW attempt (new monotonic fence)"
    );
    assert_eq!(
        a[0].failure,
        Some(FailureKind::Lost),
        "Lost consumed budget"
    );
    assert_eq!(
        exec.launch_count(&handle(1)),
        1,
        "the lost fence stayed fenced off"
    );
    assert_eq!(exec.launch_count(&handle(2)), 1);
}

/// ADR-0047 engine-side timeout backstop: when the backend cannot enforce the
/// deadline (the fake reports Running forever), the scheduler cancels and
/// settles `Timeout` once the deadline + grace passes. Not auto-retried
/// (post-start) — terminal without the author's `retry:` assertion.
#[tokio::test]
async fn engine_backstop_times_out_a_hung_step() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    let at = Timestamp(1_000);
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step_id(), Some(&spec()), &[], at)
        .await
        .unwrap();
    // Authored timeout: 5s (read from the run's stored IR).
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1,
            "steps": [{ "id": STEP, "image": "img", "timeout": 5 }] }),
    )
    .await
    .unwrap();

    tick(&db, &clock, &exec).await; // a1 launches; poll defaults to Running
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running)
    );

    // Deadline (5s) + backstop grace (60s) elapse; the backend still says
    // nothing (a hung kubelet). The backstop cancels + settles Timeout.
    clock.advance(5_000 + 60_000 + 1);
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Failed)
    );
    let a = attempts(&db).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].failure, Some(FailureKind::Timeout));
}

/// A Run whose one step has an authored `timeout:` of 5s.
async fn seed_with_timeout(db: &InMemoryDb) {
    let at = Timestamp(1_000);
    db.create_run(&run_id(), 1, 1, at).await.unwrap();
    db.create_step_run(&run_id(), &step_id(), Some(&spec()), &[], at)
        .await
        .unwrap();
    db.store_run_ir(
        &run_id(),
        &serde_json::json!({ "ir_version": 1,
            "steps": [{ "id": STEP, "image": "img", "timeout": 5 }] }),
    )
    .await
    .unwrap();
}

/// git-bug cfb5edb: the timeout was measured from the attempt's claim, so a
/// step that waited ten minutes for a node failed as `Timeout` before its
/// process ever ran. It is measured from the first poll that sees the
/// process running.
#[tokio::test]
async fn waiting_for_a_node_does_not_use_up_the_step_timeout() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_with_timeout(&db).await;
    exec.script_outcome(ExecState::Pending);
    exec.script_outcome(ExecState::Pending);
    tick(&db, &clock, &exec).await; // a1 launches; the Pod is Pending

    // Ten minutes of waiting for a node: far past the 5s timeout + grace.
    clock.advance(10 * 60_000);
    tick(&db, &clock, &exec).await;
    let a = attempts(&db).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].failure, None, "a step that never ran did not time out");

    tick(&db, &clock, &exec).await; // the process is running now
    clock.advance(5_000 + 60_000 - 1);
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await[0].failure, None, "inside its timeout");

    clock.advance(2);
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }
    let a = attempts(&db).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].failure, Some(FailureKind::Timeout));
}

/// git-bug cfb5edb: an attempt that never gets its process running fails at
/// the provisioning deadline as never-started infra, which says why and is
/// auto-retried — not as a `Timeout`.
#[tokio::test]
async fn a_step_that_never_starts_fails_at_the_provisioning_deadline_not_as_a_timeout() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed_with_timeout(&db).await;
    exec.script_outcome(ExecState::Pending);
    exec.script_outcome(ExecState::Pending);
    exec.script_outcome(ExecState::Pending);
    tick(&db, &clock, &exec).await; // a1 launches; the Pod is Pending

    let deadline_ms = i64::from(scarab_engine::PROVISIONING_DEADLINE_SECS) * 1000;
    clock.advance(deadline_ms - 1_000 - 1);
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await[0].failure, None, "inside the deadline");

    clock.advance(1_000 + 1);
    tick(&db, &clock, &exec).await;
    let a = attempts(&db).await;
    assert_eq!(
        a[0].failure,
        Some(FailureKind::Infra {
            never_started: true
        })
    );
    let detail = a[0].failure_detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("did not start running within 30 minutes"),
        "{detail}"
    );
    assert!(
        exec.cancelled_handles().contains(&handle(1).0),
        "the Pending unit is torn down"
    );
    tick(&db, &clock, &exec).await;
    assert_eq!(
        attempts(&db).await.len(),
        2,
        "never-started is auto-retried"
    );
}

#[tokio::test]
async fn re_adoption_after_a_crash_reuses_the_fence_and_consumes_no_budget() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;

    // Tick 1: a1 launches and is Running.
    tick(&db, &clock, &exec).await;
    assert_eq!(exec.launch_count(&handle(1)), 1);

    // Control-plane crash: a brand-new scheduler instance over the same
    // durable state; the backend object (the "Pod") still exists.
    // Its reconcile polls via the stored handle — adoption, not relaunch.
    tick(&db, &clock, &exec).await; // still Running under the same fence
    assert_eq!(
        exec.launch_count(&handle(1)),
        1,
        "no relaunch on re-adoption"
    );

    exec.script_outcome(ExecState::Succeeded);
    for _ in 0..2 {
        tick(&db, &clock, &exec).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    assert_eq!(
        attempts(&db).await.len(),
        1,
        "re-adoption consumed no budget"
    );
    assert_eq!(exec.launch_count(&handle(1)), 1);
}

/// One scheduler cycle like [`tick`], with the Data Depot wait set to
/// `wait_ms` (GH 298).
async fn tick_waiting(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, wait_ms: i64) {
    Scheduler::new(
        db as &dyn Db,
        clock as &dyn Clock,
        exec as &dyn Executor,
        "sched",
    )
    .with_outbox_visibility_ms(0)
    .with_depot_outage_wait_ms(wait_ms)
    .tick(&run_id())
    .await
    .unwrap();
}

async fn step_status(db: &InMemoryDb) -> scarab_engine::StepStatus {
    db.steps_of_run(&run_id())
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == step_id())
        .expect("the step")
        .status
}

/// GH 298: a Data Depot outage longer than the fetcher's window × 3 attempts
/// dead-lettered the Run. A step whose inputs could not be fetched because
/// the Depot was unavailable now waits: back to `Pending`, held there until
/// its not-before time, launched again, and none of those attempts uses the
/// budget. Each tick builds a new Scheduler, as a restarted server would,
/// so the hold is read from the journal, not from memory.
#[tokio::test]
async fn a_depot_outage_waits_with_a_growing_delay_and_uses_no_attempts() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;
    for _ in 0..4 {
        exec.script_outcome(failed(FailureClass::DepotUnavailable));
    }
    exec.script_outcome(ExecState::Succeeded);

    tick(&db, &clock, &exec).await;
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await.len(), 1, "a1 failed on the Depot");
    assert_eq!(
        step_status(&db).await,
        scarab_engine::StepStatus::Pending,
        "a deferred step waits Pending, where the claim cannot take it"
    );
    // Held for 15 s: passes before then launch nothing.
    clock.advance(14_000);
    tick(&db, &clock, &exec).await;
    tick(&db, &clock, &exec).await;
    assert_eq!(
        attempts(&db).await.len(),
        1,
        "held until its not-before time"
    );
    clock.advance(1_000);
    tick(&db, &clock, &exec).await;
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await.len(), 2, "launched again at 15 s");
    // The second failure waits 30 s, not 15.
    clock.advance(29_000);
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await.len(), 2, "the delay doubled");

    for _ in 0..10 {
        clock.advance(5 * 60 * 1000);
        tick(&db, &clock, &exec).await;
    }
    // Five attempts, more than the budget of three: the four on the Depot
    // used none of it, and the Run succeeded instead of dead-lettering.
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let a = attempts(&db).await;
    assert_eq!(a.len(), 5);
    for x in &a[..4] {
        assert_eq!(
            x.failure,
            Some(FailureKind::Infra {
                never_started: true
            }),
            "{}: recorded as never-started infra",
            x.id.0
        );
        let detail = x.failure_detail.as_deref().unwrap_or_default();
        assert!(detail.contains("without using an attempt"), "{detail}");
    }
}

/// The wait is bounded: once a step has waited the server's limit since its
/// first failure on the Depot, the next one fails it as never-started infra
/// does when its attempts are spent, naming the Depot and the setting.
#[tokio::test]
async fn a_depot_outage_past_the_limit_fails_the_step_naming_the_depot() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;
    for _ in 0..40 {
        exec.script_outcome(failed(FailureClass::DepotUnavailable));
    }

    for _ in 0..40 {
        tick(&db, &clock, &exec).await;
        clock.advance(5 * 60 * 1000);
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    let a = attempts(&db).await;
    assert!(
        a.len() > 3 && a.len() < 40,
        "it waited past the attempt budget, and stopped: {} attempts",
        a.len()
    );
    let last = a.last().unwrap();
    let detail = last.failure_detail.as_deref().unwrap_or_default();
    assert!(
        detail.contains("Data Depot") && detail.contains("SCARAB_DEPOT_OUTAGE_WAIT_SECS"),
        "{detail}"
    );
}

/// Only the Depot failures are free: in a mixed sequence the other
/// never-started failures still count, three of them fail the step.
#[tokio::test]
async fn in_a_mixed_sequence_only_the_other_failures_use_attempts() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;
    let infra = failed(FailureClass::Infra {
        never_started: true,
    });
    let depot = failed(FailureClass::DepotUnavailable);
    for outcome in [depot.clone(), infra.clone(), depot, infra.clone(), infra] {
        exec.script_outcome(outcome);
    }

    for _ in 0..12 {
        tick(&db, &clock, &exec).await;
        clock.advance(60_000);
    }

    // a1 (Depot), a2 (infra, 1 of 3), a3 (Depot), a4 (2 of 3), a5 (3 of 3).
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    assert_eq!(attempts(&db).await.len(), 5);
}

/// `SCARAB_DEPOT_OUTAGE_WAIT_SECS=0` turns the wait off: a Depot failure
/// uses an attempt, as before GH 298.
#[tokio::test]
async fn with_the_wait_off_a_depot_failure_uses_an_attempt() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, None).await;
    for _ in 0..3 {
        exec.script_outcome(failed(FailureClass::DepotUnavailable));
    }

    for _ in 0..4 {
        tick_waiting(&db, &clock, &exec, 0).await;
    }

    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::DeadLettered)
    );
    assert_eq!(attempts(&db).await.len(), 3);
}

/// A wait for the Depot ends when an attempt finishes without being
/// deferred. A blip defers a1; a2 gets past the fetch, runs 40 minutes and
/// exits non-zero; the author's `retry:` launches a3, which meets a new
/// outage. a3 starts a new wait (15 s, the whole limit): it was failed at
/// once for the 40 minutes since a1's blip, skipping its `retry:` budget.
#[tokio::test]
async fn a_new_outage_after_an_attempt_that_ran_starts_a_new_wait() {
    let (db, clock, exec) = (
        InMemoryDb::new(),
        FakeClock::new(1_000),
        FakeExecutor::new(),
    );
    seed(&db, Some(1)).await;

    exec.script_outcome(failed(FailureClass::DepotUnavailable));
    tick(&db, &clock, &exec).await;
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await.len(), 1, "a1 failed on the Depot");

    // a2 fetches its inputs and runs for 40 minutes.
    clock.advance(15_000);
    tick(&db, &clock, &exec).await;
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await.len(), 2, "a2 launched");
    clock.advance(40 * 60 * 1000);
    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    tick(&db, &clock, &exec).await;
    tick(&db, &clock, &exec).await;
    assert_eq!(attempts(&db).await.len(), 3, "retry: launched a3");

    // a3 meets a new outage: deferred 15 s, not failed.
    exec.script_outcome(failed(FailureClass::DepotUnavailable));
    tick(&db, &clock, &exec).await;
    assert_eq!(step_status(&db).await, scarab_engine::StepStatus::Pending);
    let a = attempts(&db).await;
    let detail = a[2].failure_detail.as_deref().unwrap_or_default();
    assert!(detail.contains("launched again in 15s"), "{detail}");

    clock.advance(15_000);
    exec.script_outcome(ExecState::Succeeded);
    for _ in 0..3 {
        tick(&db, &clock, &exec).await;
    }
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    assert_eq!(attempts(&db).await.len(), 4);
}
