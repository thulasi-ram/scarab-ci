//! Allowed failures (ADR-0088), driven through the scheduler over the
//! in-memory store: which failures are allowed, how the Run settles, what the
//! steps after one receive, and how a Retry or Rerun treats it.

use scarab_engine::ports::{ExecHandle, ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    EventPayload, FailureKind, RunId, RunStatus, Scheduler, StepId, StepRun, StepSpec, StepStatus,
    Timestamp,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

fn spec(allow_failure: Option<serde_json::Value>) -> StepSpec {
    let mut v = serde_json::json!({ "image": "img", "command": ["x"], "env": [] });
    if let Some(a) = allow_failure {
        v["allow_failure"] = a;
    }
    serde_json::from_value(v).unwrap()
}

fn id(s: &str) -> StepId {
    StepId(s.into())
}

fn exit(code: i32) -> ExecState {
    ExecState::Failed {
        exit_code: Some(code),
        class: FailureClass::Step,
        cause: None,
    }
}

/// A Run of `steps`, each `(id, needs, spec)`, created in order.
async fn seed(db: &InMemoryDb, run: &RunId, steps: Vec<(&str, Vec<&str>, StepSpec)>) {
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    for (step, needs, spec) in steps {
        let needs: Vec<StepId> = needs.into_iter().map(id).collect();
        db.create_step_run(run, &id(step), Some(&spec), &needs, Timestamp(0))
            .await
            .unwrap();
    }
}

async fn ticks(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, run: &RunId, n: usize) {
    let sched = Scheduler::new(db, clock, exec, "sched");
    for _ in 0..n {
        sched.tick(run).await.expect("tick");
    }
}

async fn step(db: &InMemoryDb, run: &RunId, s: &str) -> StepRun {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.step.0 == s)
        .unwrap()
}

/// Exit 1 with `exit_codes: [1]`: the step stays `Failed`, carries the mark,
/// its attempt and `AttemptFinished` carry the code, and the Run succeeds.
#[tokio::test]
async fn an_allowed_exit_code_fails_the_step_and_not_the_run() {
    let db = InMemoryDb::new();
    let run = RunId("r-allowed".into());
    seed(
        &db,
        &run,
        vec![(
            "lint",
            vec![],
            spec(Some(serde_json::json!({ "exit_codes": [1] }))),
        )],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(exit(1));
    ticks(&db, &clock, &exec, &run, 6).await;

    let lint = step(&db, &run, "lint").await;
    assert_eq!(lint.status, StepStatus::Failed, "still Failed on record");
    assert!(lint.is_allowed_failure(), "with the mark");
    assert_eq!(lint.attempts[0].failure, Some(FailureKind::Step));
    assert_eq!(lint.attempts[0].exit_code, Some(1));
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    assert_eq!(
        scarab_engine::allowed_failures(&db.steps_of_run(&run).await.unwrap()),
        vec![id("lint")]
    );
    let finished: Vec<_> = db
        .events(&run)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventPayload::AttemptFinished {
                exit_code,
                allowed_failure,
                ..
            } => Some((exit_code, allowed_failure)),
            _ => None,
        })
        .collect();
    assert_eq!(finished, vec![(Some(1), true)], "journalled with the mark");
}

/// Exit 2 when only 1 is listed: an ordinary failure, the Run fails.
#[tokio::test]
async fn an_unlisted_exit_code_fails_the_run() {
    let db = InMemoryDb::new();
    let run = RunId("r-unlisted".into());
    seed(
        &db,
        &run,
        vec![(
            "lint",
            vec![],
            spec(Some(serde_json::json!({ "exit_codes": [1] }))),
        )],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(exit(2));
    ticks(&db, &clock, &exec, &run, 6).await;

    let lint = step(&db, &run, "lint").await;
    assert_eq!(lint.status, StepStatus::Failed);
    assert!(!lint.is_allowed_failure());
    assert_eq!(lint.attempts[0].exit_code, Some(2), "recorded all the same");
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
}

/// `any` is 1 to 125: a SIGKILL (137) is a crash, never an allowed verdict.
#[tokio::test]
async fn a_signal_death_is_not_allowed_by_any() {
    let db = InMemoryDb::new();
    let run = RunId("r-137".into());
    seed(
        &db,
        &run,
        vec![(
            "scan",
            vec![],
            spec(Some(serde_json::json!({ "exit_codes": "any" }))),
        )],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(exit(137));
    ticks(&db, &clock, &exec, &run, 6).await;

    assert!(!step(&db, &run, "scan").await.is_allowed_failure());
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
}

/// `any` leaves out 127, the shell's "command not found": the Step never
/// ran, so the Run fails.
#[tokio::test]
async fn a_command_not_found_is_not_allowed_by_any() {
    let db = InMemoryDb::new();
    let run = RunId("r-127".into());
    seed(
        &db,
        &run,
        vec![(
            "scan",
            vec![],
            spec(Some(serde_json::json!({ "exit_codes": "any" }))),
        )],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(exit(127));
    ticks(&db, &clock, &exec, &run, 6).await;

    assert!(!step(&db, &run, "scan").await.is_allowed_failure());
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
}

/// A timeout is never allowed, whatever exit code the backend reports with
/// it.
#[tokio::test]
async fn a_timeout_is_never_allowed() {
    let db = InMemoryDb::new();
    let run = RunId("r-timeout".into());
    seed(
        &db,
        &run,
        vec![(
            "lint",
            vec![],
            spec(Some(serde_json::json!({ "exit_codes": "any" }))),
        )],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Timeout,
        cause: None,
    });
    ticks(&db, &clock, &exec, &run, 6).await;

    let lint = step(&db, &run, "lint").await;
    assert_eq!(
        lint.attempts.last().and_then(|a| a.failure),
        Some(FailureKind::Timeout)
    );
    assert!(!lint.is_allowed_failure());
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
}

/// With `retry: { max: 1 }` the first allowed exit is retried like any
/// failure; the mark comes only once the budget is spent.
#[tokio::test]
async fn the_mark_comes_after_the_retries_are_spent() {
    let db = InMemoryDb::new();
    let run = RunId("r-retries".into());
    seed(
        &db,
        &run,
        vec![(
            "lint",
            vec![],
            spec(Some(serde_json::json!({ "exit_codes": [1] }))),
        )],
    )
    .await;
    db.store_run_ir(
        &run,
        &serde_json::json!({ "ir_version": 1, "steps": [{ "id": "lint", "retry": { "max": 1 } }] }),
    )
    .await
    .unwrap();
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(exit(1));
    exec.script_outcome(exit(1));
    ticks(&db, &clock, &exec, &run, 10).await;

    let lint = step(&db, &run, "lint").await;
    assert_eq!(lint.attempts.len(), 2, "the retry ran");
    assert_eq!(lint.status, StepStatus::Failed);
    assert!(lint.is_allowed_failure());
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let marks: Vec<bool> = db
        .events(&run)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventPayload::AttemptFinished {
                allowed_failure, ..
            } => Some(allowed_failure),
            _ => None,
        })
        .collect();
    assert_eq!(
        marks,
        vec![false, true],
        "the retried attempt is not marked"
    );
}

/// `clone -> lint -> test` with `lint` an allowed failure: `test` runs, on
/// `clone`'s snapshot in `lint`'s place, and a collision index maps to
/// `clone`. A Retry of `lint` clears its mark and reopens the Run; once
/// `lint` succeeds `test` runs again on `lint`'s output. A Rerun in which
/// `lint` fails again hands `test` `clone`'s snapshot, not the output
/// `lint` left from its earlier success.
#[tokio::test]
async fn dependents_run_on_the_passed_through_inputs_and_retry_clears_the_mark() {
    let db = InMemoryDb::new();
    let run = RunId("r-chain".into());
    seed(
        &db,
        &run,
        vec![
            ("clone", vec![], spec(None)),
            (
                "lint",
                vec!["clone"],
                spec(Some(serde_json::json!({ "exit_codes": [1] }))),
            ),
            ("test", vec!["lint"], spec(None)),
        ],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.set_output("clone", "root-clone");
    exec.set_output("lint", "root-lint");
    exec.set_output("test", "root-test");
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(exit(1));
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;

    assert!(step(&db, &run, "lint").await.is_allowed_failure());
    assert_eq!(step(&db, &run, "test").await.status, StepStatus::Succeeded);
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    let launched = |h: &str| {
        exec.launched_spec(&ExecHandle(format!("fake://r-chain/test/{h}")))
            .expect("test launched")
            .workspace_inputs
    };
    assert_eq!(launched("a1"), vec!["root-clone"]);
    assert_eq!(
        db.attempt_workspace_input_steps(&run, &id("test"), &scarab_engine::AttemptId("a1".into()))
            .await
            .unwrap(),
        Some(vec![id("clone")]),
        "the real producer"
    );

    // Retry the allowed failure: back to Pending without its mark.
    scarab_engine::retry_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("an allowed failure can be retried");
    let lint = step(&db, &run, "lint").await;
    assert_eq!(lint.status, StepStatus::Pending);
    assert!(!lint.is_allowed_failure(), "the re-arm clears the mark");
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Running));
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;
    assert_eq!(step(&db, &run, "lint").await.status, StepStatus::Succeeded);
    assert_eq!(launched("a2"), vec!["root-lint"], "lint's output now");
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    // Rerun lint, which fails with an allowed code this time.
    scarab_engine::rerun_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("rerun");
    exec.script_outcome(exit(1));
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;
    assert!(step(&db, &run, "lint").await.is_allowed_failure());
    assert_eq!(
        db.step_output(&run, &id("lint")).await.unwrap().as_deref(),
        Some("root-lint"),
        "the earlier success's output is still recorded"
    );
    assert_eq!(launched("a3"), vec!["root-clone"], "and never handed on");
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// A step after an allowed failure reads `${{ run.steps.lint.status }}` as
/// `failed`, and an earlier step that succeeded as `succeeded`.
#[tokio::test]
async fn run_steps_status_renders_failed_for_an_allowed_failure() {
    let db = InMemoryDb::new();
    let run = RunId("r-status".into());
    let mut report = spec(None);
    report.env = vec![
        ("LINT".into(), "${{ run.steps.lint.status }}".into()),
        ("CLONE".into(), "${{ run.steps.clone.status }}".into()),
    ];
    seed(
        &db,
        &run,
        vec![
            ("clone", vec![], spec(None)),
            (
                "lint",
                vec!["clone"],
                spec(Some(serde_json::json!({ "exit_codes": [1] }))),
            ),
            ("report", vec!["lint"], report),
        ],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(exit(1));
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;

    let launched = exec
        .launched_spec(&ExecHandle("fake://r-status/report/a1".into()))
        .expect("report launched");
    assert_eq!(
        launched.env,
        [
            ("LINT".to_string(), "failed".to_string()),
            ("CLONE".to_string(), "succeeded".to_string()),
        ]
    );
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// An allowed failure publishes no results, and the results of its earlier
/// success are not handed on: after a Rerun in which `lint` fails with an
/// allowed code, a step reading `${{ outputs.lint.x }}` fails at launch as
/// `Config`, and the Run fails.
#[tokio::test]
async fn reading_an_allowed_failures_output_fails_the_reader() {
    let db = InMemoryDb::new();
    let run = RunId("r-outputs".into());
    let mut report = spec(None);
    report.env = vec![("X".into(), "${{ outputs.lint.x }}".into())];
    seed(
        &db,
        &run,
        vec![
            (
                "lint",
                vec![],
                spec(Some(serde_json::json!({ "exit_codes": [1] }))),
            ),
            ("report", vec!["lint"], report),
        ],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.set_results(
        "lint",
        std::collections::BTreeMap::from([("x".to_string(), serde_json::json!("v"))]),
    );
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 10).await;
    let first = exec
        .launched_spec(&ExecHandle("fake://r-outputs/report/a1".into()))
        .expect("report launched");
    assert_eq!(first.env, [("X".to_string(), "v".to_string())]);
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    scarab_engine::rerun_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("rerun");
    exec.script_outcome(exit(1));
    ticks(&db, &clock, &exec, &run, 10).await;

    assert!(step(&db, &run, "lint").await.is_allowed_failure());
    let report = step(&db, &run, "report").await;
    assert_eq!(report.status, StepStatus::Failed);
    assert_eq!(
        report.attempts.last().and_then(|a| a.failure),
        Some(FailureKind::Config)
    );
    assert!(
        exec.launched_spec(&ExecHandle("fake://r-outputs/report/a2".into()))
            .is_none(),
        "never launched with the stale value"
    );
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
}

/// Skip-if-unchanged never turns an allowed failure green. `lint` succeeds
/// (Take 1), then fails with an allowed code on a Rerun (Take 2), keeping
/// its Take 1 output. A Rerun of `clone` that makes the same tree re-arms
/// `lint` with an unchanged input signature: it runs again, because its last
/// Attempt failed, and is still an allowed failure.
#[tokio::test]
async fn an_unchanged_input_does_not_skip_a_step_whose_last_attempt_failed() {
    let db = InMemoryDb::new();
    let run = RunId("r-skip".into());
    seed(
        &db,
        &run,
        vec![
            ("clone", vec![], spec(None)),
            (
                "lint",
                vec!["clone"],
                spec(Some(serde_json::json!({ "exit_codes": [1] }))),
            ),
            ("test", vec!["lint"], spec(None)),
        ],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.set_output("clone", "root-clone");
    exec.set_output("lint", "root-lint");
    exec.set_output("test", "root-test");
    for _ in 0..3 {
        exec.script_outcome(ExecState::Succeeded);
    }
    ticks(&db, &clock, &exec, &run, 12).await;
    assert_eq!(step(&db, &run, "lint").await.status, StepStatus::Succeeded);

    scarab_engine::rerun_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("rerun lint");
    exec.script_outcome(exit(1));
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;
    assert!(step(&db, &run, "lint").await.is_allowed_failure());

    scarab_engine::rerun_step(&db, &clock, &run, &id("clone"), None)
        .await
        .expect("rerun clone");
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(exit(1));
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;
    let lint = step(&db, &run, "lint").await;
    assert_eq!(lint.attempts.len(), 3, "lint ran again: {:?}", lint.status);
    assert!(lint.is_allowed_failure());
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// A step that reads `${{ run.steps.lint.status }}` of a step two needs up
/// runs again when that status changes, though its own workspace does not:
/// `lint` (an allowed failure) -> `test` -> `notify`. A Retry in which
/// `lint` succeeds makes `test` the same tree, and `notify` still runs
/// again and reads `succeeded`.
#[tokio::test]
async fn a_changed_upstream_status_runs_its_reader_again() {
    let db = InMemoryDb::new();
    let run = RunId("r-status-sig".into());
    let mut notify = spec(None);
    notify.env = vec![("LINT".into(), "${{ run.steps.lint.status }}".into())];
    seed(
        &db,
        &run,
        vec![
            (
                "lint",
                vec![],
                spec(Some(serde_json::json!({ "exit_codes": [1] }))),
            ),
            ("test", vec!["lint"], spec(None)),
            ("notify", vec!["test"], notify),
        ],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.set_output("lint", "root-lint");
    exec.set_output("test", "root-test");
    exec.set_output("notify", "root-notify");
    exec.script_outcome(exit(1));
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 12).await;
    let env = |attempt: &str| {
        exec.launched_spec(&ExecHandle(format!("fake://r-status-sig/notify/{attempt}")))
            .map(|s| s.env)
    };
    assert_eq!(
        env("a1"),
        Some(vec![("LINT".to_string(), "failed".to_string())])
    );

    scarab_engine::retry_step(&db, &clock, &run, &id("lint"), None)
        .await
        .expect("retry lint");
    for _ in 0..3 {
        exec.script_outcome(ExecState::Succeeded);
    }
    ticks(&db, &clock, &exec, &run, 12).await;
    assert_eq!(step(&db, &run, "lint").await.status, StepStatus::Succeeded);
    assert_eq!(
        env("a2"),
        Some(vec![("LINT".to_string(), "succeeded".to_string())]),
        "notify ran again and read the new status"
    );
}
