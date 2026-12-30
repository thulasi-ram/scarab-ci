//! The runs list's gate stop (ticket dfafd96), the same in both stores: for
//! a `failed` Run, the gate verdict that stopped it, read from the verdict
//! that closed each failed gate's latest wait.

use super::*;
use scarab_engine::{DelegationTrail, GateResolution, GateStopOutcome};

/// A tenanted Run of `acme/web`, `Running`.
async fn running(db: &dyn Db, run: &RunId) {
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_tenant(run, "acme", "web").await.unwrap();
    db.record_transition(run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
}

/// A `manual` gate `step` of `run` with its wait `a1` open.
async fn waiting_gate(db: &dyn Db, run: &RunId, step: &str) -> StepId {
    let step = StepId(step.into());
    db.create_step_run(run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(run, &step, "manual", None).await.unwrap();
    db.record_attempt(run, &step, &attempt("a1", 10))
        .await
        .unwrap();
    step
}

/// End `step`'s open wait as failed: rejected by `by`, or, with no `by`,
/// expired.
async fn fail_wait(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    by: Option<&str>,
    via: Option<DelegationTrail>,
    at: i64,
) {
    let res = GateResolution {
        passed: false,
        reason: match by {
            Some(_) => "not today".into(),
            None => "not released within 60s of its needs finishing".into(),
        },
        expired: by.is_none(),
        by: by.map(str::to_string),
        via,
        fence: None,
        legacy_started_at: Timestamp(at),
        at: Timestamp(at),
        outputs: None,
        condition: None,
    };
    db.resolve_gate_wait(run, step, &res)
        .await
        .unwrap()
        .expect("the wait resolved");
}

/// A plain step `build` of `run` that failed on `a1`.
async fn failed_build(db: &dyn Db, run: &RunId) -> StepId {
    let build = StepId("build".into());
    db.create_step_run(run, &build, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.record_step_transition(run, &build, StepStatus::Pending, StepStatus::Running)
        .await
        .unwrap();
    db.record_attempt(run, &build, &attempt("a1", 5))
        .await
        .unwrap();
    fail_step(db, run, &build, &AttemptId("a1".into()), false).await;
    build
}

async fn end(db: &dyn Db, run: &RunId, to: RunStatus) {
    db.record_transition(run, RunStatus::Running, to)
        .await
        .unwrap();
}

async fn run_summaries_carry_the_gate_that_stopped_the_run(db: &dyn Db) {
    let run = |id: &str| RunId(id.into());

    // bob rejects; a plugin acting for amy rejects another.
    let rejected = run("r-rejected");
    running(db, &rejected).await;
    let gate = waiting_gate(db, &rejected, "approve").await;
    fail_wait(db, &rejected, &gate, Some("bob"), None, 20).await;
    end(db, &rejected, RunStatus::Failed).await;

    let trail = DelegationTrail {
        token_id: "tok-1".into(),
        token_name: None,
        token_kind: "oauth".into(),
        oauth_client: Some("claude.ai".into()),
        plugin_installation: Some("inst-1".into()),
    };
    let agent = run("r-agent");
    running(db, &agent).await;
    let gate = waiting_gate(db, &agent, "approve").await;
    fail_wait(db, &agent, &gate, Some("amy"), Some(trail.clone()), 20).await;
    end(db, &agent, RunStatus::Failed).await;

    // Rejected by bob on a1; retried, and rejected by carol on a2.
    let retried = run("r-retried");
    running(db, &retried).await;
    let gate = waiting_gate(db, &retried, "approve").await;
    fail_wait(db, &retried, &gate, Some("bob"), None, 20).await;
    move_step(db, &retried, &gate, StepStatus::Failed, StepStatus::Pending).await;
    db.record_attempt(&retried, &gate, &attempt("a2", 30))
        .await
        .unwrap();
    fail_wait(db, &retried, &gate, Some("carol"), None, 40).await;
    end(db, &retried, RunStatus::Failed).await;

    // A rejected gate and a build that failed too.
    let mixed = run("r-mixed");
    running(db, &mixed).await;
    failed_build(db, &mixed).await;
    let gate = waiting_gate(db, &mixed, "approve").await;
    fail_wait(db, &mixed, &gate, Some("bob"), None, 20).await;
    end(db, &mixed, RunStatus::Failed).await;

    // The same, the build retried to success before the Run ended.
    let recovered = run("r-recovered");
    running(db, &recovered).await;
    let build = failed_build(db, &recovered).await;
    move_step(
        db,
        &recovered,
        &build,
        StepStatus::Failed,
        StepStatus::Pending,
    )
    .await;
    db.record_attempt(&recovered, &build, &attempt("a2", 15))
        .await
        .unwrap();
    move_step(
        db,
        &recovered,
        &build,
        StepStatus::Pending,
        StepStatus::Running,
    )
    .await;
    move_step(
        db,
        &recovered,
        &build,
        StepStatus::Running,
        StepStatus::Succeeded,
    )
    .await;
    let gate = waiting_gate(db, &recovered, "approve").await;
    fail_wait(db, &recovered, &gate, Some("bob"), None, 20).await;
    end(db, &recovered, RunStatus::Failed).await;

    // Nobody answered.
    let expired = run("r-expired");
    running(db, &expired).await;
    let gate = waiting_gate(db, &expired, "approve").await;
    fail_wait(db, &expired, &gate, None, None, 70).await;
    end(db, &expired, RunStatus::Failed).await;

    // A rejected gate in a Run that did not end failed.
    let dead = run("r-dead");
    running(db, &dead).await;
    let gate = waiting_gate(db, &dead, "approve").await;
    fail_wait(db, &dead, &gate, Some("bob"), None, 20).await;
    end(db, &dead, RunStatus::DeadLettered).await;
    let cancelled = run("r-cancelled");
    running(db, &cancelled).await;
    let gate = waiting_gate(db, &cancelled, "approve").await;
    fail_wait(db, &cancelled, &gate, Some("bob"), None, 20).await;
    end(db, &cancelled, RunStatus::Cancelled).await;

    // A gate failed with no verdict in the log (a Run from before verdicts
    // were journalled).
    let legacy = run("r-legacy");
    running(db, &legacy).await;
    let gate = waiting_gate(db, &legacy, "approve").await;
    move_step(db, &legacy, &gate, StepStatus::Pending, StepStatus::Failed).await;
    end(db, &legacy, RunStatus::Failed).await;

    // Two rejected gates: the one that failed first is named, though `qa`
    // sorts before `approve`. Its long journal before the verdicts must not
    // change the answer.
    let two = run("r-two");
    running(db, &two).await;
    let qa = waiting_gate(db, &two, "qa").await;
    let approve = waiting_gate(db, &two, "approve").await;
    fail_wait(db, &two, &approve, Some("amy"), None, 20).await;
    fail_wait(db, &two, &qa, Some("bob"), None, 30).await;
    end(db, &two, RunStatus::Failed).await;

    // Gates that failed in the same millisecond keep their journal order:
    // `qa` failed first, though `approve` sorts before it by name.
    let tie = run("r-tie");
    running(db, &tie).await;
    let approve = waiting_gate(db, &tie, "approve").await;
    let qa = waiting_gate(db, &tie, "qa").await;
    fail_wait(db, &tie, &qa, Some("bob"), None, 20).await;
    fail_wait(db, &tie, &approve, Some("amy"), None, 20).await;
    end(db, &tie, RunStatus::Failed).await;

    // Waits opened with their `AttemptStarted`, as the engine journals them:
    // the verdict is read after the opener. A retried gate whose new wait
    // has no verdict of its own does not borrow the old wait's.
    let opened = |run: &RunId, step: &StepId, attempt: &str| scarab_engine::EventKind {
        version: 1,
        run: run.clone(),
        kind: scarab_engine::EventPayload::AttemptStarted {
            step: step.clone(),
            attempt: AttemptId(attempt.into()),
        },
        at: Timestamp(0),
    };
    let reopened = run("r-reopened");
    running(db, &reopened).await;
    let gate = waiting_gate(db, &reopened, "approve").await;
    db.append_event(&opened(&reopened, &gate, "a1"))
        .await
        .unwrap();
    fail_wait(db, &reopened, &gate, Some("bob"), None, 20).await;
    move_step(
        db,
        &reopened,
        &gate,
        StepStatus::Failed,
        StepStatus::Pending,
    )
    .await;
    db.record_attempt(&reopened, &gate, &attempt("a2", 30))
        .await
        .unwrap();
    db.append_event(&opened(&reopened, &gate, "a2"))
        .await
        .unwrap();
    move_step(
        db,
        &reopened,
        &gate,
        StepStatus::Pending,
        StepStatus::Failed,
    )
    .await;
    end(db, &reopened, RunStatus::Failed).await;
    // An expiry from an older wait, then a new wait that failed with nobody
    // named and no expiry of its own, in the same millisecond: not expired.
    let stale = run("r-stale-expiry");
    running(db, &stale).await;
    let gate = waiting_gate(db, &stale, "approve").await;
    db.append_event(&opened(&stale, &gate, "a1")).await.unwrap();
    fail_wait(db, &stale, &gate, None, None, 20).await;
    move_step(db, &stale, &gate, StepStatus::Failed, StepStatus::Pending).await;
    db.record_attempt(&stale, &gate, &attempt("a2", 30))
        .await
        .unwrap();
    db.append_event(&opened(&stale, &gate, "a2")).await.unwrap();
    move_step(db, &stale, &gate, StepStatus::Pending, StepStatus::Failed).await;
    db.append_event(&scarab_engine::EventKind {
        version: 1,
        run: stale.clone(),
        kind: scarab_engine::EventPayload::GateResolved {
            step: gate.clone(),
            attempt: AttemptId("a2".into()),
            passed: false,
            reason: Some("inputs did not render".into()),
            deployment: None,
            by: None,
            via: None,
            condition: None,
        },
        at: Timestamp(20),
    })
    .await
    .unwrap();
    end(db, &stale, RunStatus::Failed).await;
    // A failed gate with no verdict at all, its wait opened.
    let bare = run("r-bare");
    running(db, &bare).await;
    let gate = waiting_gate(db, &bare, "approve").await;
    db.append_event(&opened(&bare, &gate, "a1")).await.unwrap();
    move_step(db, &bare, &gate, StepStatus::Pending, StepStatus::Failed).await;
    end(db, &bare, RunStatus::Failed).await;
    // A verdict after its opener is found.
    let found = run("r-found");
    running(db, &found).await;
    let gate = waiting_gate(db, &found, "approve").await;
    db.append_event(&opened(&found, &gate, "a1")).await.unwrap();
    fail_wait(db, &found, &gate, Some("bob"), None, 20).await;
    end(db, &found, RunStatus::Failed).await;

    // A rejection followed by more than 2000 events of other steps still
    // reads Rejected: the verdict is found however far back it sits.
    let long = run("r-long");
    running(db, &long).await;
    let gate = waiting_gate(db, &long, "approve").await;
    fail_wait(db, &long, &gate, Some("bob"), None, 20).await;
    let noise: Vec<scarab_engine::EventKind> = (0..2500)
        .map(|i| scarab_engine::EventKind {
            version: 1,
            run: long.clone(),
            kind: scarab_engine::EventPayload::StepTransitioned {
                step: StepId(format!("fan-{i}")),
                from: StepStatus::Pending,
                to: StepStatus::Running,
            },
            at: Timestamp(30),
        })
        .collect();
    let guard = RunGuard {
        status: RunStatus::Running,
        generation: 0,
        rearm_seq: 0,
    };
    db.commit_run_transition(None, &long, &guard, RunStatus::Failed, &noise, &[])
        .await
        .unwrap();

    let rows = db
        .list_runs_for_tenant("acme", "web", &Default::default(), 20)
        .await
        .unwrap();
    let stop = |run: &RunId| {
        rows.iter()
            .find(|r| &r.run == run)
            .unwrap_or_else(|| panic!("{} listed", run.0))
            .gate_stop
            .clone()
    };

    let s = stop(&rejected).expect("bob's rejection");
    assert_eq!(s.outcome, GateStopOutcome::Rejected);
    assert_eq!(s.verdict.step, StepId("approve".into()));
    assert_eq!(s.verdict.by.as_deref(), Some("bob"));
    assert_eq!(s.verdict.reason.as_deref(), Some("not today"));
    assert_eq!(s.verdict.via, None);
    assert!(s.rejected_run());

    assert_eq!(stop(&agent).expect("amy's agent").verdict.via, Some(trail));
    assert_eq!(
        stop(&retried)
            .expect("the latest wait")
            .verdict
            .by
            .as_deref(),
        Some("carol")
    );

    let s = stop(&mixed).expect("a rejection beside a failure");
    assert_eq!(s.other_failed_step, Some(StepId("build".into())));
    assert!(!s.rejected_run());
    assert!(stop(&recovered)
        .expect("only the gate failed")
        .rejected_run());

    let s = stop(&expired).expect("an expiry");
    assert_eq!(s.outcome, GateStopOutcome::Expired);
    assert!(!s.rejected_run());

    let s = stop(&two).expect("two rejections");
    assert_eq!(s.verdict.step, StepId("approve".into()));
    assert_eq!(s.verdict.by.as_deref(), Some("amy"));
    assert!(s.rejected_run());

    assert_eq!(
        stop(&tie).expect("same millisecond").verdict.by.as_deref(),
        Some("bob")
    );
    assert_eq!(stop(&reopened), None);
    assert_eq!(stop(&stale), None);
    assert_eq!(stop(&bare), None);
    assert_eq!(
        stop(&found)
            .expect("after its opener")
            .verdict
            .by
            .as_deref(),
        Some("bob")
    );
    assert!(stop(&long).expect("far back").rejected_run());

    assert_eq!(stop(&dead), None);
    assert_eq!(stop(&cancelled), None);
    assert_eq!(stop(&legacy), None);
}

contract_test!(
    run_gate_stop_is_the_verdict_of_the_latest_wait,
    run_summaries_carry_the_gate_that_stopped_the_run
);
