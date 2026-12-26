//! A Rerun and a Retry in a Run with a Fork Run approval gate (ADR-0086
//! §9), against Runs whose gate is a plain or an Environment gate, and a
//! guarded-off Step, which neither brings back in any Run (ADR 0093). Driven
//! over the in-memory store and a `FakeExecutor` (no Postgres, no cluster).
//!
//! The Run: `approve` (the gate) → `build` (uses the shared service `db`) →
//! `test`, and `docs`, which needs `approve` and was skipped by its `when:`.

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{
    release_gate, rerun_step_widened, retry_step_widened, AttemptFrontier, Clock, Db, EventKind,
    EventPayload, Executor, PlanReason, RerunError, RunId, RunStatus, Scheduler, StepId, StepSpec,
    StepStatus, Timestamp, EVENT_VERSION, GATE_NO_LONGER_NEEDED,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};
use serde_json::json;
use std::sync::Arc;

use StepStatus::{Failed, Pending, Skipped, Succeeded};

const FORK: &str = "fork_run_approval_gate";

fn id(s: &str) -> StepId {
    StepId(s.into())
}

/// The stored IR, the gate's `origin` of kind `gate_origin` (none: a plain
/// gate).
fn ir(gate_origin: Option<&str>) -> serde_json::Value {
    let mut gate = json!({ "id": "approve", "gate": "manual" });
    if let Some(kind) = gate_origin {
        gate["origin"] = json!([{ "kind": kind, "name": "n", "content_hash": "" }]);
    }
    json!({
        "ir_version": 2,
        "services": [{ "name": "db", "image": "postgres:16" }],
        "steps": [
            gate,
            { "id": "build", "image": "busybox", "needs": ["approve"], "uses": ["db"] },
            { "id": "test", "image": "busybox", "needs": ["build"] },
            { "id": "docs", "image": "busybox", "needs": ["approve"], "when": "false" }
        ],
    })
}

/// Skip `step` for its `when:` as Run creation does: the transition and its
/// journal entry, before the Run starts.
async fn skip_at_creation(db: &InMemoryDb, run: &RunId, step: &str) {
    let skipped = EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::StepTransitioned {
            step: id(step),
            from: Pending,
            to: Skipped,
        },
        at: Timestamp(0),
    };
    db.commit_step_transition(
        run,
        &id(step),
        Pending,
        Skipped,
        AttemptFrontier::Any,
        None,
        None,
        std::slice::from_ref(&skipped),
        &[],
    )
    .await
    .unwrap();
}

/// Journal the Run's start, as admission does: whatever it skips from here
/// on, it skips for a need.
async fn journal_start(db: &InMemoryDb, run: &RunId) {
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunTransitioned {
            from: RunStatus::Pending,
            to: RunStatus::Running,
        },
        at: Timestamp(0),
    })
    .await
    .unwrap();
}

/// The Run in `statuses` (approve, build, test, docs), with take 1 of `db`.
/// A Skipped `docs` was skipped by its `when:`.
async fn seed(db: &InMemoryDb, run: &RunId, gate_origin: Option<&str>, statuses: [StepStatus; 4]) {
    db.create_run(run, 2, 1, Timestamp(0)).await.unwrap();
    db.store_run_ir(run, &ir(gate_origin)).await.unwrap();
    let steps: [(&str, &[&str]); 4] = [
        ("approve", &[]),
        ("build", &["approve"]),
        ("test", &["build"]),
        ("docs", &["approve"]),
    ];
    for (step, needs) in steps {
        let needs: Vec<StepId> = needs.iter().map(|n| id(n)).collect();
        db.create_step_run(run, &id(step), None, &needs, Timestamp(0))
            .await
            .unwrap();
    }
    db.set_step_gate(run, &id("approve"), "manual", None)
        .await
        .unwrap();
    if statuses[3] == Skipped {
        skip_at_creation(db, run, "docs").await;
    }
    journal_start(db, run).await;
    for ((step, _), status) in steps.into_iter().zip(statuses).take(3) {
        if status != Pending {
            db.record_step_transition(run, &id(step), Pending, status)
                .await
                .unwrap();
        }
    }
    db.create_run_service(None, run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    db.seed_run(run, RunStatus::Running);
}

async fn statuses(db: &InMemoryDb, run: &RunId) -> [StepStatus; 4] {
    let rows = db.steps_of_run(run).await.unwrap();
    ["approve", "build", "test", "docs"].map(|s| {
        rows.iter()
            .find(|r| r.step.0 == s)
            .unwrap_or_else(|| panic!("no Step {s}"))
            .status
    })
}

/// The Steps of the `StepTransitioned` events after the first `skip`.
async fn transitioned_since(db: &InMemoryDb, run: &RunId, skip: usize) -> Vec<String> {
    db.events(run)
        .await
        .unwrap()
        .into_iter()
        .skip(skip)
        .filter_map(|e| match e.kind {
            EventPayload::StepTransitioned { step, .. } => Some(step.0),
            _ => None,
        })
        .collect()
}

/// A Rerun of `test` in a released Run. With a Fork Run approval gate it
/// re-arms the gate and `build` (between the gate and `test`), and the new
/// Take's service is born but not launched while the gate waits. With a
/// plain or an Environment gate nothing upstream of `test` moves, the only
/// Step transitioned is `test`, and the new Take's service launches at once:
/// the Run reruns as it did before Fork Run approval.
/// Kills: a Rerun that runs fork code on the previous Take's release, or
/// starts its service; a re-arm keyed on any `manual` gate (every governed
/// Run would ask for approval again on each Rerun).
#[tokio::test]
async fn a_rerun_re_arms_only_a_fork_run_approval_gate() {
    for (origin, fork) in [
        (Some(FORK), true),
        (Some("environment"), false),
        (None, false),
    ] {
        let db = InMemoryDb::new();
        let run = RunId("run-1".into());
        seed(
            &db,
            &run,
            origin,
            [Succeeded, Succeeded, Succeeded, Skipped],
        )
        .await;
        let before = db.events(&run).await.unwrap().len();

        let clock = FakeClock::new(1_000);
        let plan = rerun_step_widened(
            &db,
            &clock,
            None,
            &run,
            &id("test"),
            Some("alice".into()),
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{origin:?}: {e}"));
        let fork_members: Vec<&str> = plan
            .steps
            .iter()
            .filter(|s| s.reason == PlanReason::ForkRunApproval)
            .map(|s| s.step.0.as_str())
            .collect();

        let exec = FakeExecutor::new();
        Scheduler::new(&db, &clock, &exec, "drv")
            .reconcile_services(&run)
            .await
            .unwrap();
        let take_2 = FakeExecutor::service_handle("run-1", 2, "db").0;

        if fork {
            assert_eq!(fork_members, vec!["approve", "build"], "{origin:?}");
            assert_eq!(
                statuses(&db, &run).await,
                [Pending, Pending, Pending, Skipped],
                "{origin:?}"
            );
            assert!(exec.launched_services().is_empty(), "{origin:?}");
            let rows = db.run_services(&run).await.unwrap();
            let born = rows
                .iter()
                .find(|r| r.take == 2 && r.name == "db")
                .expect("the new Take's service is born");
            assert_eq!(born.handle, None, "{origin:?}");
        } else {
            assert!(fork_members.is_empty(), "{origin:?}");
            assert_eq!(
                statuses(&db, &run).await,
                [Succeeded, Succeeded, Pending, Skipped],
                "{origin:?}"
            );
            assert_eq!(
                transitioned_since(&db, &run, before).await,
                vec!["test".to_string()],
                "{origin:?}"
            );
            assert_eq!(exec.launched_services(), vec![take_2], "{origin:?}");
        }
    }
}

/// A Retry of the failed `test` stays in its Take: the released gate stays
/// released, `build` stays done, and no new Take of the service is born.
/// Kills: a Retry that asks for approval again (it has no Take boundary).
#[tokio::test]
async fn a_retry_re_arms_nothing_before_the_failed_step() {
    let db = InMemoryDb::new();
    let run = RunId("run-1".into());
    seed(
        &db,
        &run,
        Some(FORK),
        [Succeeded, Succeeded, Failed, Skipped],
    )
    .await;

    let clock = FakeClock::new(1_000);
    let plan = retry_step_widened(
        &db,
        &clock,
        None,
        &run,
        &id("test"),
        Some("alice".into()),
        None,
    )
    .await
    .unwrap();
    assert!(plan
        .steps
        .iter()
        .all(|s| s.reason != PlanReason::ForkRunApproval));
    assert_eq!(
        statuses(&db, &run).await,
        [Succeeded, Succeeded, Pending, Skipped]
    );
    let takes: Vec<i64> = db
        .run_services(&run)
        .await
        .unwrap()
        .iter()
        .map(|r| r.take)
        .collect();
    assert_eq!(takes, vec![1]);
}

/// A gate an earlier Rerun left waiting (it re-armed the gate and failed
/// before the rest) still re-arms the path: `build` goes back to Pending
/// behind the waiting gate, so `test` cannot run before the release.
/// Kills: a re-arm that only moves a released gate, which here leaves
/// `build` done and lets `test` run while the gate waits.
#[tokio::test]
async fn a_rerun_from_a_waiting_gate_still_re_arms_the_path() {
    let db = InMemoryDb::new();
    let run = RunId("run-1".into());
    seed(
        &db,
        &run,
        Some(FORK),
        [Pending, Succeeded, Succeeded, Skipped],
    )
    .await;

    let clock = FakeClock::new(1_000);
    rerun_step_widened(
        &db,
        &clock,
        None,
        &run,
        &id("test"),
        Some("alice".into()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        statuses(&db, &run).await,
        [Pending, Pending, Pending, Skipped]
    );
}

/// A Rerun of `docs`, which its `when:` skipped, is refused in every Run,
/// with or without a Fork Run approval gate, names the Step and writes
/// nothing (ADR 0093).
/// Kills: a Rerun that starts a guarded-off Step (a Rerun does not evaluate
/// `when:` again); the refusal kept to Runs with the gate.
#[tokio::test]
async fn a_rerun_of_a_guarded_off_step_is_refused_in_every_run() {
    for origin in [Some(FORK), None] {
        let db = InMemoryDb::new();
        let run = RunId("run-1".into());
        seed(
            &db,
            &run,
            origin,
            [Succeeded, Succeeded, Succeeded, Skipped],
        )
        .await;
        let before = db.events(&run).await.unwrap().len();

        let clock = FakeClock::new(1_000);
        let res = rerun_step_widened(
            &db,
            &clock,
            None,
            &run,
            &id("docs"),
            Some("alice".into()),
            None,
        )
        .await;
        match &res {
            Err(e @ RerunError::GuardedOff(s)) if s.0 == "docs" => assert_eq!(
                e.to_string(),
                "`docs` is guarded off by its `when:` for this Run's Event; start a new Run \
                 to run it",
                "{origin:?}"
            ),
            other => panic!("{origin:?}: {other:?}"),
        }
        assert_eq!(
            db.events(&run).await.unwrap().len(),
            before,
            "nothing written: {origin:?}"
        );
        assert_eq!(statuses(&db, &run).await[3], Skipped, "{origin:?}");
    }
}

// --- A Step below or inside a `when:` skip --------------------------------
//
// The Run: `approve` (the gate) → `build` → `test`, and `docs`, which needs
// `build` and was skipped by its `when:`, → `report`, skipped because
// `docs` was. Every executed Step has a launch spec, so the scheduler runs
// the Run to its end.

fn spec() -> StepSpec {
    serde_json::from_value(json!({ "image": "busybox", "command": ["true"], "env": [] })).unwrap()
}

const BELOW: [&str; 5] = ["approve", "build", "test", "docs", "report"];

/// The stored IR of that Run, the gate's `origin` of kind `gate_origin`.
fn ir_below(gate_origin: Option<&str>) -> serde_json::Value {
    let mut gate = json!({ "id": "approve", "gate": "manual" });
    if let Some(kind) = gate_origin {
        gate["origin"] = json!([{ "kind": kind, "name": "n", "content_hash": "" }]);
    }
    json!({
        "ir_version": 2,
        "steps": [
            gate,
            { "id": "build", "image": "busybox", "needs": ["approve"] },
            { "id": "test", "image": "busybox", "needs": ["build"] },
            { "id": "docs", "image": "busybox", "needs": ["build"], "when": "false" },
            { "id": "report", "image": "busybox", "needs": ["docs"] }
        ],
    })
}

/// That Run after its first Take, `build` ended `build_status`: the gate
/// released, `docs` skipped by its `when:` at creation and `report` for
/// `docs`. With `build` Succeeded, `test` is done and the Run Succeeded;
/// with `build` Failed, `test` is skipped and the Run Failed.
async fn seed_below(
    db: &InMemoryDb,
    run: &RunId,
    gate_origin: Option<&str>,
    build_status: StepStatus,
) {
    db.create_run(run, 2, 1, Timestamp(0)).await.unwrap();
    db.store_run_ir(run, &ir_below(gate_origin)).await.unwrap();
    let passed = build_status == Succeeded;
    let steps: [(&str, &[&str], StepStatus); 5] = [
        ("approve", &[], Succeeded),
        ("build", &["approve"], build_status),
        ("test", &["build"], if passed { Succeeded } else { Skipped }),
        ("docs", &["build"], Skipped),
        ("report", &["docs"], Skipped),
    ];
    for (step, needs, _) in steps {
        let needs: Vec<StepId> = needs.iter().map(|n| id(n)).collect();
        let spec = (step != "approve").then(spec);
        db.create_step_run(run, &id(step), spec.as_ref(), &needs, Timestamp(0))
            .await
            .unwrap();
    }
    db.set_step_gate(run, &id("approve"), "manual", None)
        .await
        .unwrap();
    skip_at_creation(db, run, "docs").await;
    journal_start(db, run).await;
    for (step, _, status) in steps.into_iter().filter(|(s, ..)| *s != "docs") {
        db.record_step_transition(run, &id(step), Pending, status)
            .await
            .unwrap();
    }
    let settled = if passed {
        RunStatus::Succeeded
    } else {
        RunStatus::Failed
    };
    db.seed_run(run, settled);
}

async fn statuses_below(db: &InMemoryDb, run: &RunId) -> [StepStatus; 5] {
    let rows = db.steps_of_run(run).await.unwrap();
    BELOW.map(|s| rows.iter().find(|r| r.step.0 == s).unwrap().status)
}

/// How many Attempts `step` has: a Step that never launched has none.
async fn attempts(db: &InMemoryDb, run: &RunId, step: &str) -> usize {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.step.0 == step)
        .unwrap()
        .attempts
        .len()
}

async fn tick(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, run: &RunId) {
    Scheduler::new(
        db as &dyn Db,
        clock as &dyn Clock,
        exec as &dyn Executor,
        "drv",
    )
    .with_outbox_visibility_ms(0)
    .tick(run)
    .await
    .unwrap();
}

/// Tick until the Run is terminal, at most `n` times.
async fn tick_to_end(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, run: &RunId, n: u32) {
    for _ in 0..n {
        let status = db.run_status(run).await.unwrap().unwrap();
        if matches!(
            status,
            RunStatus::Succeeded | RunStatus::Failed | RunStatus::Cancelled
        ) {
            return;
        }
        tick(db, clock, exec, run).await;
    }
}

/// A Rerun of `build`, whose cascade holds the `when:`-skipped `docs` and
/// `report` behind it, in a Run with a Fork Run approval gate: the gate
/// waits again, `build` and `test` run after the release, and `docs` and
/// `report` stay Skipped and never launch, as in the first Take.
/// Kills: a Rerun that re-arms a Step `when:` excluded (it would run after
/// the release, `when:` never evaluated again), or one behind it.
#[tokio::test]
async fn a_rerun_leaves_a_when_skipped_step_in_its_cascade_skipped() {
    let db = InMemoryDb::new();
    let run = RunId("run-1".into());
    seed_below(&db, &run, Some(FORK), Succeeded).await;
    let clock = FakeClock::new(1_000);
    let plan = rerun_step_widened(
        &db,
        &clock,
        None,
        &run,
        &id("build"),
        Some("alice".into()),
        None,
    )
    .await
    .unwrap();
    let invalidated: Vec<&str> = plan.invalidated.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(invalidated, vec!["approve", "build", "test"]);
    assert_eq!(
        statuses_below(&db, &run).await,
        [Pending, Pending, Pending, Skipped, Skipped]
    );

    let exec = FakeExecutor::new();
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
    }
    tick(&db, &clock, &exec, &run).await; // the gate's wait opens
    assert_eq!(statuses_below(&db, &run).await[1], Pending, "build waits");
    release_gate(&db, &clock, &run, &id("approve"), None)
        .await
        .unwrap();
    tick_to_end(&db, &clock, &exec, &run, 10).await;

    assert_eq!(
        statuses_below(&db, &run).await,
        [Succeeded, Succeeded, Succeeded, Skipped, Skipped]
    );
    assert_eq!(attempts(&db, &run, "build").await, 1, "build ran");
    assert_eq!(attempts(&db, &run, "docs").await, 0, "docs never launched");
    assert_eq!(
        attempts(&db, &run, "report").await,
        0,
        "report never launched"
    );
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// A Rerun of `report`, skipped behind the guarded-off `docs`, is refused in
/// every Run, with or without a Fork Run approval gate, naming `docs`, and
/// writes nothing (ADR 0093): `report` can never run in this Run.
/// Kills: a Rerun below a `when:` skip that re-arms the skipped Step as part
/// of the path from the gate and runs it after the next release; a Rerun
/// accepted for a Step that is only skipped again.
#[tokio::test]
async fn a_rerun_of_a_step_behind_a_guarded_off_step_is_refused() {
    for origin in [Some(FORK), None] {
        let db = InMemoryDb::new();
        let run = RunId("run-1".into());
        seed_below(&db, &run, origin, Succeeded).await;
        // The preview refuses what the Rerun refuses, for the guarded-off
        // Step and for the Step behind it.
        let preview = |step: &'static str| {
            let (db, run) = (&db, &run);
            async move { scarab_engine::plan_rerun(db, None, run, &id(step)).await }
        };
        assert!(
            matches!(preview("docs").await, Err(RerunError::GuardedOff(s)) if s.0 == "docs"),
            "{origin:?}"
        );
        assert!(
            matches!(
                preview("report").await,
                Err(RerunError::BehindGuardedOff { step, guarded_off })
                    if step.0 == "report" && guarded_off.0 == "docs"
            ),
            "{origin:?}"
        );
        preview("build")
            .await
            .expect("a Step that ran is previewed");
        let before = db.events(&run).await.unwrap().len();
        let clock = FakeClock::new(1_000);
        let res = rerun_step_widened(
            &db,
            &clock,
            None,
            &run,
            &id("report"),
            Some("alice".into()),
            None,
        )
        .await;
        match &res {
            Err(e @ RerunError::BehindGuardedOff { step, guarded_off })
                if step.0 == "report" && guarded_off.0 == "docs" =>
            {
                assert_eq!(
                    e.to_string(),
                    "`report` needs `docs`, which is guarded off for this Run",
                    "{origin:?}"
                )
            }
            other => panic!("{origin:?}: {other:?}"),
        }
        assert_eq!(
            db.events(&run).await.unwrap().len(),
            before,
            "nothing written: {origin:?}"
        );
        assert_eq!(
            statuses_below(&db, &run).await,
            [Succeeded, Succeeded, Succeeded, Skipped, Skipped],
            "{origin:?}"
        );
    }
}

/// Without a Fork Run approval gate a Rerun of `build` re-arms `build` and
/// `test` and leaves the gate alone; `docs`, which its `when:` skipped, and
/// `report`, behind it, stay Skipped and never launch (ADR 0093).
/// Kills: a Rerun that brings back a guarded-off Step in a Run without the
/// gate.
#[tokio::test]
async fn without_the_gate_a_rerun_leaves_a_guarded_off_step_in_its_cascade_skipped() {
    let db = InMemoryDb::new();
    let run = RunId("run-1".into());
    seed_below(&db, &run, None, Succeeded).await;
    let clock = FakeClock::new(1_000);
    let plan = rerun_step_widened(
        &db,
        &clock,
        None,
        &run,
        &id("build"),
        Some("alice".into()),
        None,
    )
    .await
    .unwrap();
    let invalidated: Vec<&str> = plan.invalidated.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(invalidated, vec!["build", "test"]);
    assert_eq!(
        statuses_below(&db, &run).await,
        [Succeeded, Pending, Pending, Skipped, Skipped]
    );

    let exec = FakeExecutor::new();
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
    }
    tick_to_end(&db, &clock, &exec, &run, 10).await;
    assert_eq!(
        statuses_below(&db, &run).await,
        [Succeeded, Succeeded, Succeeded, Skipped, Skipped]
    );
    assert_eq!(attempts(&db, &run, "docs").await, 0, "docs never launched");
    assert_eq!(
        attempts(&db, &run, "report").await,
        0,
        "report never launched"
    );
}

// --- A Retry after the Run settled ----------------------------------------
//
// The Run: `build` → `test`, which uses the shared service `db`. No gate:
// a settled Run's services are torn down whatever its gates.

fn spec_using(uses: &[&str]) -> StepSpec {
    serde_json::from_value(json!({
        "image": "busybox", "command": ["true"], "env": [], "uses": uses
    }))
    .unwrap()
}

/// That Run, created and ticked until `test` fails and the Run settles
/// `Failed`, its `db` torn down.
async fn settled_with_torn_down_db(
    db: &InMemoryDb,
    clock: &FakeClock,
    exec: &FakeExecutor,
) -> RunId {
    let run = RunId("run-1".into());
    db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
    db.store_run_ir(
        &run,
        &json!({
            "ir_version": 2,
            "services": [{ "name": "db", "image": "postgres:16" }],
            "steps": [
                { "id": "build", "image": "busybox" },
                { "id": "test", "image": "busybox", "needs": ["build"], "uses": ["db"] }
            ],
        }),
    )
    .await
    .unwrap();
    db.create_step_run(&run, &id("build"), Some(&spec()), &[], Timestamp(0))
        .await
        .unwrap();
    db.create_step_run(
        &run,
        &id("test"),
        Some(&spec_using(&["db"])),
        &[id("build")],
        Timestamp(0),
    )
    .await
    .unwrap();
    db.seed_run(&run, RunStatus::Running);
    exec.mark_service_ready(&FakeExecutor::service_handle("run-1", 1, "db"));
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    });
    tick_to_end(db, clock, exec, &run, 20).await;
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
    let rows = db.run_services(&run).await.unwrap();
    assert!(
        rows.iter()
            .all(|r| r.status == scarab_engine::ServiceStatus::TornDown),
        "{rows:?}"
    );
    run
}

/// A Retry of `test` after the Run settled, its `db` torn down, is refused:
/// the Retry stays in its Take and cannot bring back the Take's service, and
/// `test` would wait for it for good. Nothing is written and the Run stays
/// `Failed`.
/// Kills: a Retry that reopens the Run and leaves `test` Pending behind a
/// torn-down service until a budget or a cancel ends the Run.
#[tokio::test]
async fn a_retry_after_the_run_settled_never_waits_on_a_torn_down_service() {
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let run = settled_with_torn_down_db(&db, &clock, &exec).await;
    let before = db.events(&run).await.unwrap().len();

    let res = retry_step_widened(
        &db,
        &clock,
        None,
        &run,
        &id("test"),
        Some("alice".into()),
        None,
    )
    .await;
    tick_to_end(&db, &clock, &exec, &run, 20).await;
    let status = db.run_status(&run).await.unwrap().unwrap();
    assert!(
        status.is_terminal(),
        "the Run hangs at {status:?} after {res:?}"
    );
    assert!(
        matches!(&res, Err(RerunError::ServicesTornDown { step, services })
            if step.0 == "test" && services == &["db".to_string()]),
        "{res:?}"
    );
    assert_eq!(
        db.events(&run).await.unwrap().len(),
        before,
        "nothing written"
    );
    assert_eq!(status, RunStatus::Failed);
}

/// The refusal is narrow: in a settled Run whose `build` failed, a Retry of
/// `build` re-arms `test`. When `test` uses the torn-down `db` the Retry is
/// refused; when no re-armed Step uses it, the same Retry runs to the end.
/// Kills: a refusal keyed on the Run having services, or on it being
/// settled, rather than on a re-armed Step using a torn-down service.
#[tokio::test]
async fn a_retry_after_the_run_settled_runs_when_no_step_uses_a_torn_down_service() {
    for test_uses_db in [true, false] {
        let db = InMemoryDb::new();
        let clock = FakeClock::new(1_000);
        let exec = FakeExecutor::new();
        let run = RunId("run-1".into());
        db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
        db.store_run_ir(
            &run,
            &json!({
                "ir_version": 2,
                "services": [{ "name": "db", "image": "postgres:16" }],
                "steps": [
                    { "id": "build", "image": "busybox" },
                    { "id": "test", "image": "busybox", "needs": ["build"] }
                ],
            }),
        )
        .await
        .unwrap();
        let uses: &[&str] = if test_uses_db { &["db"] } else { &[] };
        db.create_step_run(&run, &id("build"), Some(&spec()), &[], Timestamp(0))
            .await
            .unwrap();
        db.create_step_run(
            &run,
            &id("test"),
            Some(&spec_using(uses)),
            &[id("build")],
            Timestamp(0),
        )
        .await
        .unwrap();
        db.seed_run(&run, RunStatus::Running);
        exec.mark_service_ready(&FakeExecutor::service_handle("run-1", 1, "db"));
        exec.script_outcome(ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        });
        tick_to_end(&db, &clock, &exec, &run, 20).await;
        assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));

        let res = retry_step_widened(&db, &clock, None, &run, &id("build"), None, None).await;
        if test_uses_db {
            assert!(
                matches!(&res, Err(RerunError::ServicesTornDown { step, .. }) if step.0 == "test"),
                "{res:?}"
            );
            continue;
        }
        res.expect("a Retry that needs no torn-down service runs");
        exec.script_outcome(ExecState::Succeeded);
        exec.script_outcome(ExecState::Succeeded);
        tick_to_end(&db, &clock, &exec, &run, 20).await;
        assert_eq!(
            db.run_status(&run).await.unwrap(),
            Some(RunStatus::Succeeded)
        );
    }
}

// --- A Rerun beside a Step that still waits for a shared service ----------
//
// The Run: `approve` (the Fork Run approval gate) → `build` → `test`, and
// `approve` → `lint`; `test` and `lint` use the shared service `db`.

const BRANCHES: [&str; 4] = ["approve", "build", "test", "lint"];

/// That Run in its first Take: the gate released, `build` and `lint` done,
/// `test` Pending while `db` comes up.
async fn seed_branches(db: &InMemoryDb, run: &RunId) {
    seed_branches_in(db, run, [Succeeded, Succeeded, Pending, Succeeded]).await;
}

/// That Run with its Steps (approve, build, test, lint) in `statuses`, the
/// Run `Running`, take 1 of `db` born.
async fn seed_branches_in(db: &InMemoryDb, run: &RunId, statuses: [StepStatus; 4]) {
    db.create_run(run, 2, 1, Timestamp(0)).await.unwrap();
    db.store_run_ir(
        run,
        &json!({
            "ir_version": 2,
            "services": [{ "name": "db", "image": "postgres:16" }],
            "steps": [
                { "id": "approve", "gate": "manual",
                  "origin": [{ "kind": FORK, "name": "n", "content_hash": "" }] },
                { "id": "build", "image": "busybox", "needs": ["approve"] },
                { "id": "test", "image": "busybox", "needs": ["build"], "uses": ["db"] },
                { "id": "lint", "image": "busybox", "needs": ["approve"], "uses": ["db"] }
            ],
        }),
    )
    .await
    .unwrap();
    let steps: [(&str, &[&str], StepStatus, &[&str]); 4] = [
        ("approve", &[], statuses[0], &[]),
        ("build", &["approve"], statuses[1], &[]),
        ("test", &["build"], statuses[2], &["db"]),
        ("lint", &["approve"], statuses[3], &["db"]),
    ];
    for (step, needs, _, uses) in steps {
        let needs: Vec<StepId> = needs.iter().map(|n| id(n)).collect();
        let spec = (step != "approve").then(|| spec_using(uses));
        db.create_step_run(run, &id(step), spec.as_ref(), &needs, Timestamp(0))
            .await
            .unwrap();
    }
    db.set_step_gate(run, &id("approve"), "manual", None)
        .await
        .unwrap();
    for (step, _, status, _) in steps {
        if status != Pending {
            db.record_step_transition(run, &id(step), Pending, status)
                .await
                .unwrap();
        }
    }
    db.create_run_service(None, run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    db.seed_run(run, RunStatus::Running);
}

async fn statuses_branches(db: &InMemoryDb, run: &RunId) -> [StepStatus; 4] {
    let rows = db.steps_of_run(run).await.unwrap();
    BRANCHES.map(|s| rows.iter().find(|r| r.step.0 == s).unwrap().status)
}

/// A Rerun of `lint` re-arms the gate. `test`, on the other branch, has not
/// run: it now waits for the gate's new release too, with the new Take's
/// `db`. Rejected, the gate stops `test` (Skipped, never launched) and the
/// Run ends `Failed`; released, `test` and `lint` run.
/// Kills: `test` left Pending for good after the reject, its needs met but
/// its service held for a release that will not come; a `test` that runs
/// after the reject.
#[tokio::test]
async fn a_rerun_that_re_arms_the_gate_then_a_reject_stops_the_other_branch() {
    for approve in [false, true] {
        let db = InMemoryDb::new();
        let run = RunId("run-1".into());
        seed_branches(&db, &run).await;
        let clock = FakeClock::new(1_000);
        rerun_step_widened(&db, &clock, None, &run, &id("lint"), None, None)
            .await
            .unwrap();
        assert_eq!(
            statuses_branches(&db, &run).await,
            [Pending, Succeeded, Pending, Pending]
        );

        let exec = FakeExecutor::new();
        exec.mark_service_ready(&FakeExecutor::service_handle("run-1", 2, "db"));
        tick(&db, &clock, &exec, &run).await; // the gate's wait opens
        assert_eq!(attempts(&db, &run, "test").await, 0, "test waits");
        if approve {
            release_gate(&db, &clock, &run, &id("approve"), None)
                .await
                .unwrap();
            exec.script_outcome(ExecState::Succeeded);
            exec.script_outcome(ExecState::Succeeded);
        } else {
            scarab_engine::reject_gate(
                &db,
                &clock,
                &run,
                &id("approve"),
                scarab_engine::GateRejection {
                    by: "bob",
                    reason: "no",
                    via: None,
                    wait: None,
                },
            )
            .await
            .unwrap();
        }
        tick_to_end(&db, &clock, &exec, &run, 20).await;

        let status = db.run_status(&run).await.unwrap().unwrap();
        let steps = statuses_branches(&db, &run).await;
        if approve {
            assert_eq!(status, RunStatus::Succeeded, "{steps:?}");
            assert_eq!(steps, [Succeeded, Succeeded, Succeeded, Succeeded]);
            assert_eq!(attempts(&db, &run, "test").await, 1);
        } else {
            assert_eq!(status, RunStatus::Failed, "the Run hangs: {steps:?}");
            assert_eq!(steps, [Failed, Succeeded, Skipped, Skipped]);
            assert_eq!(attempts(&db, &run, "test").await, 0, "test never ran");
        }
    }
}

/// A Rerun that re-arms no gate births no new Take of `db`, so no service
/// starts on the first Take's release. `report`, behind the guarded-off
/// `docs`, used to be such a Rerun; it can never run in this Run (its only
/// need is `docs`), so its Rerun is now refused and writes nothing
/// (ADR 0093). The Rerun that re-arms no gate is then one of `lint`, a Step
/// the test puts outside the gate (Run creation puts the gate in front of
/// every root, so only a seeded Run has one) that uses no service.
/// Kills: a Rerun that births the next Take's services with no gate
/// re-armed, which the gate's old release then lets launch.
#[tokio::test]
async fn a_rerun_that_re_arms_no_gate_starts_no_service() {
    let db = InMemoryDb::new();
    let run = RunId("run-1".into());
    seed_below(&db, &run, Some(FORK), Succeeded).await;
    let mut ir = ir_below(Some(FORK));
    ir["services"] = json!([{ "name": "db", "image": "postgres:16" }]);
    ir["steps"][2]["uses"] = json!(["db"]);
    ir["steps"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "id": "lint", "image": "busybox" }));
    db.store_run_ir(&run, &ir).await.unwrap();
    db.create_step_run(&run, &id("lint"), Some(&spec()), &[], Timestamp(0))
        .await
        .unwrap();
    db.record_step_transition(&run, &id("lint"), Pending, Succeeded)
        .await
        .unwrap();
    db.create_run_service(None, &run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    db.set_run_service(
        None,
        &run,
        1,
        "db",
        scarab_engine::ServiceStatus::TornDown,
        None,
    )
    .await
    .unwrap();

    let clock = FakeClock::new(1_000);
    let before = db.events(&run).await.unwrap().len();
    let refused = rerun_step_widened(&db, &clock, None, &run, &id("report"), None, None).await;
    assert!(
        matches!(&refused, Err(RerunError::BehindGuardedOff { step, guarded_off })
            if step.0 == "report" && guarded_off.0 == "docs"),
        "{refused:?}"
    );
    assert_eq!(
        db.events(&run).await.unwrap().len(),
        before,
        "nothing written"
    );

    let plan = rerun_step_widened(&db, &clock, None, &run, &id("lint"), None, None)
        .await
        .unwrap();
    let invalidated: Vec<&str> = plan.invalidated.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(invalidated, vec!["lint"], "no gate re-armed");
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    tick_to_end(&db, &clock, &exec, &run, 10).await;

    assert!(
        exec.launched_services().is_empty(),
        "{:?}",
        exec.launched_services()
    );
    let takes: Vec<i64> = db
        .run_services(&run)
        .await
        .unwrap()
        .iter()
        .map(|r| r.take)
        .collect();
    assert_eq!(takes, vec![1]);
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// With or without a Fork Run approval gate, a Rerun or a Retry of
/// `build`, which failed, leaves `docs`, which its `when:` skipped at
/// creation, and `report`, skipped behind it, Skipped: neither launches when
/// `build` passes (ADR 0093). `test`, skipped by the cascade only because
/// `build` failed, is brought back and runs.
/// Kills: a guarded-off Step read from the statuses of the Step's needs (it
/// reads `docs` as skipped for `build` while `build` has not Succeeded, and
/// re-arms it); a Retry that applies no `when:` rule at all; the rule kept
/// to Runs with the gate; a cascade-skipped Step left Skipped.
#[tokio::test]
async fn a_rerun_or_retry_of_a_failed_need_leaves_a_when_skipped_step_skipped() {
    for (origin, retry) in [
        (Some(FORK), false),
        (Some(FORK), true),
        (None, false),
        (None, true),
    ] {
        let fork = origin.is_some();
        let db = InMemoryDb::new();
        let run = RunId("run-1".into());
        seed_below(&db, &run, origin, Failed).await;
        let clock = FakeClock::new(1_000);
        let plan = if retry {
            retry_step_widened(&db, &clock, None, &run, &id("build"), None, None).await
        } else {
            rerun_step_widened(&db, &clock, None, &run, &id("build"), None, None).await
        }
        .unwrap();
        let invalidated: Vec<&str> = plan.invalidated.iter().map(|s| s.0.as_str()).collect();
        let want: &[&str] = if retry || !fork {
            &["build", "test"]
        } else {
            &["approve", "build", "test"]
        };
        assert_eq!(invalidated, want, "{origin:?} retry: {retry}");

        let exec = FakeExecutor::new();
        for _ in 0..4 {
            exec.script_outcome(ExecState::Succeeded);
        }
        tick(&db, &clock, &exec, &run).await;
        if fork && !retry {
            release_gate(&db, &clock, &run, &id("approve"), None)
                .await
                .unwrap();
        }
        tick_to_end(&db, &clock, &exec, &run, 10).await;

        assert_eq!(
            statuses_below(&db, &run).await,
            [Succeeded, Succeeded, Succeeded, Skipped, Skipped],
            "{origin:?} retry: {retry}"
        );
        assert_eq!(attempts(&db, &run, "test").await, 1, "test ran");
        assert_eq!(attempts(&db, &run, "docs").await, 0, "docs never launched");
        assert_eq!(
            attempts(&db, &run, "report").await,
            0,
            "report never launched"
        );
        assert_eq!(
            db.run_status(&run).await.unwrap(),
            Some(RunStatus::Succeeded)
        );
    }
}

// --- A Step held behind a re-armed gate, and a pass inside a Rerun --------
//
// The Run of `seed_branches`: `approve` → `build` → `test` (uses `db`),
// `approve` → `lint` (uses `db`).

/// A Rerun of `lint` re-arms the gate. `test`, on the other branch, has its
/// needs met and waits only for the gate's new release: the Run suspends on
/// that wait, as it does for the gate's own dependents, and stays suspended
/// pass after pass.
/// Kills: a suspend check that reads only a Step's direct `needs`, which
/// keeps the Run Running, and billing its budget, for the whole wait
/// (438c98c).
#[tokio::test]
async fn a_step_behind_a_re_armed_fork_gate_lets_the_run_suspend() {
    let db = InMemoryDb::new();
    let run = RunId("run-1".into());
    seed_branches(&db, &run).await;
    let clock = FakeClock::new(1_000);
    rerun_step_widened(&db, &clock, None, &run, &id("lint"), None, None)
        .await
        .unwrap();

    let exec = FakeExecutor::new();
    tick(&db, &clock, &exec, &run).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended),
        "{:?}",
        statuses_branches(&db, &run).await
    );
    let events = db.events(&run).await.unwrap().len();
    tick(&db, &clock, &exec, &run).await;
    tick(&db, &clock, &exec, &run).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
    assert_eq!(
        db.events(&run).await.unwrap().len(),
        events,
        "the Run does not reopen and suspend again on each pass"
    );
}

/// A scheduler pass (this replica's or another's: the API holds no lease)
/// runs after the Rerun of the failed `lint` has re-armed the gate and
/// before it re-arms `lint`. `test` is still Pending, waiting for `db`. The
/// pass leaves the gate waiting and `test` Pending; after the release both
/// branches run and the Run succeeds.
/// Kills: a gate skipped as no longer needed while a Step behind it, on
/// another branch, can still run, and that Step then skipped for the gate,
/// so a green Run never ran `test` (9f602b4).
#[tokio::test]
async fn a_pass_inside_a_rerun_never_skips_a_step_behind_the_re_armed_gate() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let run = RunId("run-1".into());
    seed_branches_in(&db, &run, [Succeeded, Succeeded, Pending, Failed]).await;

    // The Rerun re-arms the gate and `lint` in one commit (05a9dc5); the
    // pass runs between its reads and that commit.
    let (d, c, e, r) = (db.clone(), clock.clone(), exec.clone(), run.clone());
    db.interleave_before_next(
        "commit_intervention",
        Box::new(move || Box::pin(async move { tick(&d, &c, &e, &r).await })),
    );
    rerun_step_widened(&*db, &*clock, None, &run, &id("lint"), None, None)
        .await
        .unwrap();
    assert!(!db.interleave_armed(), "the pass ran inside the Rerun");
    assert_eq!(
        statuses_branches(&db, &run).await,
        [Pending, Succeeded, Pending, Pending]
    );

    tick(&db, &clock, &exec, &run).await;
    release_gate(&*db, &*clock, &run, &id("approve"), None)
        .await
        .unwrap();
    exec.mark_service_ready(&FakeExecutor::service_handle("run-1", 2, "db"));
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    tick_to_end(&db, &clock, &exec, &run, 20).await;
    assert_eq!(
        statuses_branches(&db, &run).await,
        [Succeeded, Succeeded, Succeeded, Succeeded]
    );
    assert_eq!(attempts(&db, &run, "test").await, 1, "test ran");
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// The other order. The gate waits again (a Rerun re-armed it and stopped)
/// with nothing behind it left to run and `test` Failed, so a pass Skips it
/// as no longer needed. Between that pass's read of the Run and its
/// admission, a Rerun of `test` re-arms `build` and `test`: they wait for the
/// gate, which goes back to Pending on the next pass, and run after its
/// release.
/// Kills: a Step skipped behind a gate skipped as no longer needed, which
/// left the Rerun's target Skipped and the Run green without it (9f602b4).
#[tokio::test]
async fn a_step_re_armed_behind_a_gate_skipped_as_unneeded_waits_for_it() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let run = RunId("run-1".into());
    seed_branches_in(&db, &run, [Succeeded, Succeeded, Failed, Succeeded]).await;
    db.record_step_transition(&run, &id("approve"), Succeeded, Pending)
        .await
        .unwrap();

    // The pass's skip of the gate is its first step transition; the Rerun
    // runs at its start, after the pass read the Run.
    let (d, c, r) = (db.clone(), clock.clone(), run.clone());
    db.interleave_before_next(
        "commit_step_transition",
        Box::new(move || {
            Box::pin(async move {
                rerun_step_widened(&*d, &*c, None, &r, &id("test"), None, None)
                    .await
                    .unwrap();
            })
        }),
    );
    tick(&db, &clock, &exec, &run).await;
    assert!(!db.interleave_armed(), "the Rerun ran inside the pass");
    let after_pass = statuses_branches(&db, &run).await;
    assert_eq!(after_pass[1..3], [Pending, Pending], "{after_pass:?}");

    tick(&db, &clock, &exec, &run).await;
    release_gate(&*db, &*clock, &run, &id("approve"), None)
        .await
        .unwrap();
    exec.mark_service_ready(&FakeExecutor::service_handle("run-1", 2, "db"));
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    tick_to_end(&db, &clock, &exec, &run, 20).await;
    assert_eq!(
        statuses_branches(&db, &run).await,
        [Succeeded, Succeeded, Succeeded, Succeeded]
    );
    assert_eq!(attempts(&db, &run, "test").await, 1, "test ran");
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// The reported case, two Reruns of the failed `test` in a settled Run, as
/// it can interleave now that each Rerun is one commit (05a9dc5): between
/// the first's reads and its commit the second commits, reopening the Run
/// with the gate waiting again, and a pass runs on the reopened Run. The
/// first plans again on the Run the second and the pass left and is
/// refused, `build` re-armed in front of `test`. `build` and `test` wait
/// for the gate and run after its release.
/// Kills: a first Rerun that commits the plan it made on the settled Run
/// over the Run the second Rerun and the pass changed, so `test` runs
/// twice or is left behind a gate nobody is asked about.
#[tokio::test]
async fn two_reruns_of_a_settled_run_racing_a_pass_never_skip_the_target() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let run = RunId("run-1".into());
    seed_branches_in(&db, &run, [Succeeded, Succeeded, Failed, Succeeded]).await;
    db.seed_run(&run, RunStatus::Failed);

    // Each Rerun is one commit (05a9dc5). Between the first one's reads
    // and its commit the second Rerun commits and a pass runs on the Run it
    // reopened: the first plans again on the Run they left.
    let (d, c, e, r) = (db.clone(), clock.clone(), exec.clone(), run.clone());
    db.interleave_before_next(
        "commit_intervention",
        Box::new(move || {
            Box::pin(async move {
                rerun_step_widened(&*d, &*c, None, &r, &id("test"), None, None)
                    .await
                    .unwrap();
                assert_eq!(d.run_status(&r).await.unwrap(), Some(RunStatus::Running));
                tick(&d, &c, &e, &r).await;
            })
        }),
    );
    // The first plans again on the Run the second left, `build` re-armed in
    // front of `test`, and is refused: `test` reruns once, as the second
    // Rerun asked.
    let first = rerun_step_widened(&*db, &*clock, None, &run, &id("test"), None, None).await;
    assert!(
        matches!(first, Err(RerunError::DependencyNotSatisfied { .. })),
        "{first:?}"
    );
    assert!(!db.interleave_armed(), "the second Rerun and the pass ran");
    assert_eq!(
        db.events(&run)
            .await
            .unwrap()
            .iter()
            .filter(|e| matches!(e.kind, EventPayload::RunRerunRequested { .. }))
            .count(),
        1,
        "only the second Rerun landed"
    );
    let after = statuses_branches(&db, &run).await;
    assert_eq!(after, [Pending, Pending, Pending, Succeeded], "{after:?}");

    tick(&db, &clock, &exec, &run).await;
    let waiting = statuses_branches(&db, &run).await;
    assert_eq!(
        waiting,
        [Pending, Pending, Pending, Succeeded],
        "the gate waits again and `test` waits for it"
    );
    release_gate(&*db, &*clock, &run, &id("approve"), None)
        .await
        .unwrap();
    for take in [2, 3] {
        exec.mark_service_ready(&FakeExecutor::service_handle("run-1", take, "db"));
    }
    exec.script_outcome(ExecState::Succeeded);
    exec.script_outcome(ExecState::Succeeded);
    tick_to_end(&db, &clock, &exec, &run, 20).await;
    assert_eq!(
        statuses_branches(&db, &run).await,
        [Succeeded, Succeeded, Succeeded, Succeeded]
    );
    assert_eq!(attempts(&db, &run, "test").await, 1, "test ran");
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// A Rerun of the failed `test` in a Run kept `Running` by `other`, which is
/// not behind the gate and waits for `db`, while the gate waits in front of
/// Steps that have all finished (as a Rerun that an older binary stopped
/// partway left it, 9f602b4). Between the Rerun's reads and its commit a
/// pass Skips the gate as no longer needed. The Rerun plans again, names
/// the Skipped gate and re-arms it: `build` and `test` wait for the gate and
/// run after its release.
/// Kills: a gate Skipped as no longer needed read as refused because a later
/// Rerun named it in its `invalidated` without re-arming it, which Skipped
/// `test` and ended the Run green without it (9f602b4).
#[tokio::test]
async fn a_rerun_that_names_a_gate_skipped_as_unneeded_never_skips_its_target() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let run = RunId("run-1".into());
    db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
    db.store_run_ir(
        &run,
        &json!({
            "ir_version": 2,
            "services": [{ "name": "db", "image": "postgres:16" }],
            "steps": [
                { "id": "approve", "gate": "manual",
                  "origin": [{ "kind": FORK, "name": "n", "content_hash": "" }] },
                { "id": "build", "image": "busybox", "needs": ["approve"] },
                { "id": "test", "image": "busybox", "needs": ["build"] },
                { "id": "other", "image": "busybox", "uses": ["db"] }
            ],
        }),
    )
    .await
    .unwrap();
    let steps: [(&str, &[&str], StepStatus, &[&str]); 4] = [
        ("approve", &[], Pending, &[]),
        ("build", &["approve"], Succeeded, &[]),
        ("test", &["build"], Failed, &[]),
        ("other", &[], Pending, &["db"]),
    ];
    for (step, needs, _, uses) in steps {
        let needs: Vec<StepId> = needs.iter().map(|n| id(n)).collect();
        let spec = (step != "approve").then(|| spec_using(uses));
        db.create_step_run(&run, &id(step), spec.as_ref(), &needs, Timestamp(0))
            .await
            .unwrap();
    }
    db.set_step_gate(&run, &id("approve"), "manual", None)
        .await
        .unwrap();
    journal_start(&db, &run).await;
    for (step, _, status, _) in steps {
        if status != Pending {
            db.record_step_transition(&run, &id(step), Pending, status)
                .await
                .unwrap();
        }
    }
    db.create_run_service(None, &run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    db.seed_run(&run, RunStatus::Running);
    let status_of = |rows: Vec<scarab_engine::StepRun>| {
        ["approve", "build", "test", "other"]
            .map(|s| rows.iter().find(|r| r.step.0 == s).unwrap().status)
    };

    // A pass between the Rerun's reads and its commit Skips the gate: the
    // Run has a failure and every Step the gate holds has finished.
    let (d, c, e, r) = (db.clone(), clock.clone(), exec.clone(), run.clone());
    db.interleave_before_next(
        "commit_intervention",
        Box::new(move || Box::pin(async move { tick(&d, &c, &e, &r).await })),
    );
    rerun_step_widened(&*db, &*clock, None, &run, &id("test"), None, None)
        .await
        .unwrap();
    assert!(!db.interleave_armed(), "the pass ran inside the Rerun");
    assert!(
        db.events(&run).await.unwrap().iter().any(|e| matches!(
            &e.kind,
            EventPayload::StepSkipped { step, reason }
                if step.0 == "approve" && reason == GATE_NO_LONGER_NEEDED
        )),
        "the pass Skipped the gate as no longer needed before the Rerun's commit"
    );
    let after = status_of(db.steps_of_run(&run).await.unwrap());
    assert_eq!(after, [Pending, Pending, Pending, Pending], "{after:?}");

    tick(&db, &clock, &exec, &run).await;
    let waiting = status_of(db.steps_of_run(&run).await.unwrap());
    assert_eq!(
        waiting,
        [Pending, Pending, Pending, Pending],
        "the gate waits again and `test` waits for it"
    );
    release_gate(&*db, &*clock, &run, &id("approve"), None)
        .await
        .unwrap();
    for take in 1..=3 {
        exec.mark_service_ready(&FakeExecutor::service_handle("run-1", take, "db"));
    }
    for _ in 0..3 {
        exec.script_outcome(ExecState::Succeeded);
    }
    tick_to_end(&db, &clock, &exec, &run, 20).await;
    assert_eq!(
        status_of(db.steps_of_run(&run).await.unwrap()),
        [Succeeded, Succeeded, Succeeded, Succeeded]
    );
    assert_eq!(attempts(&db, &run, "test").await, 1, "test ran");
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
}

/// A Retry of `test` in a Run that just settled, its `db` not yet torn down:
/// the Retry's check passes, and the teardown lands before its re-arm. `test`
/// fails, its service gone, and the Run ends `Failed` instead of waiting for
/// `db` for good.
/// Kills: a Step held Pending for a torn-down service of its Take (ee1ac2c).
#[tokio::test]
async fn a_retry_racing_the_teardown_fails_the_step_instead_of_waiting() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = Arc::new(FakeExecutor::new());
    let run = RunId("run-1".into());
    db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
    db.store_run_ir(
        &run,
        &json!({
            "ir_version": 2,
            "services": [{ "name": "db", "image": "postgres:16" }],
            "steps": [
                { "id": "build", "image": "busybox" },
                { "id": "test", "image": "busybox", "needs": ["build"], "uses": ["db"] }
            ],
        }),
    )
    .await
    .unwrap();
    db.create_step_run(&run, &id("build"), Some(&spec()), &[], Timestamp(0))
        .await
        .unwrap();
    db.create_step_run(
        &run,
        &id("test"),
        Some(&spec_using(&["db"])),
        &[id("build")],
        Timestamp(0),
    )
    .await
    .unwrap();
    journal_start(&db, &run).await;
    db.record_step_transition(&run, &id("build"), Pending, Succeeded)
        .await
        .unwrap();
    db.record_step_transition(&run, &id("test"), Pending, Failed)
        .await
        .unwrap();
    db.create_run_service(None, &run, 1, "db", Timestamp(0))
        .await
        .unwrap();
    let handle = FakeExecutor::service_handle("run-1", 1, "db").0;
    db.set_run_service(
        None,
        &run,
        1,
        "db",
        scarab_engine::ServiceStatus::Running,
        Some(&handle),
    )
    .await
    .unwrap();
    db.seed_run(&run, RunStatus::Failed);

    // The settled Run's teardown pass runs between the Retry's check and
    // its commit.
    let (d, c, e, r) = (db.clone(), clock.clone(), exec.clone(), run.clone());
    db.interleave_before_next(
        "commit_intervention",
        Box::new(move || Box::pin(async move { tick(&d, &c, &e, &r).await })),
    );
    retry_step_widened(&*db, &*clock, None, &run, &id("test"), None, None)
        .await
        .expect("db was up when the Retry checked");
    assert!(!db.interleave_armed(), "the teardown ran inside the Retry");
    assert!(
        db.run_services(&run)
            .await
            .unwrap()
            .iter()
            .all(|s| s.status == scarab_engine::ServiceStatus::TornDown),
        "db torn down"
    );

    tick_to_end(&db, &clock, &exec, &run, 20).await;
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
    let test = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "test")
        .unwrap();
    assert_eq!(test.status, Failed);
}
