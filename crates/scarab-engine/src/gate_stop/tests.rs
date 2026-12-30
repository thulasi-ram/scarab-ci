use super::*;
use crate::{Attempt, AttemptId, AttemptOutcome, FailureKind, RunId, Timestamp};

fn attempt(id: &str, outcome: AttemptOutcome) -> Attempt {
    Attempt {
        id: AttemptId(id.into()),
        started_at: Timestamp(1),
        failure: (outcome == AttemptOutcome::Failed).then_some(FailureKind::Step),
        failure_detail: None,
        outcome,
        exit_code: None,
        allowed_failure: false,
    }
}

fn step(id: &str, status: StepStatus, gate: Option<&str>, attempts: &[&str]) -> StepRun {
    let outcome = match status {
        StepStatus::Failed => AttemptOutcome::Failed,
        StepStatus::Succeeded => AttemptOutcome::Succeeded,
        _ => AttemptOutcome::Running,
    };
    StepRun {
        run: RunId("r1".into()),
        step: StepId(id.into()),
        status,
        attempts: attempts.iter().map(|a| attempt(a, outcome)).collect(),
        needs: Vec::new(),
        gate_kind: gate.map(str::to_string),
        check_lane: None,
        key: None,
    }
}

fn failed_gate(id: &str, attempts: &[&str]) -> StepRun {
    step(id, StepStatus::Failed, Some("manual"), attempts)
}

fn at(ms: i64, kind: EventPayload) -> EventKind {
    EventKind {
        version: 1,
        run: RunId("r1".into()),
        kind,
        at: Timestamp(ms),
    }
}

fn verdict(ms: i64, step: &str, attempt: &str, by: Option<&str>) -> EventKind {
    at(
        ms,
        EventPayload::GateResolved {
            step: StepId(step.into()),
            attempt: AttemptId(attempt.into()),
            passed: false,
            reason: Some("not today".into()),
            deployment: None,
            by: by.map(str::to_string),
            via: None,
            condition: None,
        },
    )
}

fn expiry(ms: i64, step: &str, attempt: &str) -> Vec<EventKind> {
    vec![
        at(
            ms,
            EventPayload::GateExpired {
                step: StepId(step.into()),
            },
        ),
        at(
            ms,
            EventPayload::GateResolved {
                step: StepId(step.into()),
                attempt: AttemptId(attempt.into()),
                passed: false,
                reason: Some("not released within 1800s of its needs finishing".into()),
                deployment: None,
                by: None,
                via: None,
                condition: None,
            },
        ),
    ]
}

fn id(s: &str) -> StepId {
    StepId(s.into())
}

#[test]
fn a_gate_a_person_rejected_stops_the_run_as_rejected() {
    let trail = DelegationTrail {
        token_id: "tok-1".into(),
        token_name: None,
        token_kind: "oauth".into(),
        oauth_client: None,
        plugin_installation: Some("inst-1".into()),
    };
    let mut e = verdict(5, "approve", "a1", Some("amy"));
    if let EventPayload::GateResolved { via, .. } = &mut e.kind {
        *via = Some(trail.clone());
    }
    let steps = [
        step("build", StepStatus::Succeeded, None, &["a1"]),
        failed_gate("approve", &["a1"]),
    ];
    let stop = gate_stop_of(&steps, &[e]).expect("a gate stopped the run");
    assert_eq!(stop.outcome, GateStopOutcome::Rejected);
    assert_eq!(stop.verdict.by.as_deref(), Some("amy"));
    assert_eq!(stop.verdict.via, Some(trail));
    assert!(stop.rejected_run());
}

#[test]
fn an_external_gates_no_is_a_rejection_and_a_plugins_own_fail_is_not() {
    let steps = [failed_gate("live", &["a1"])];
    let external = gate_stop_of(&steps, &[verdict(5, "live", "a1", Some("external:live"))]);
    assert_eq!(external.map(|s| s.outcome), Some(GateStopOutcome::Rejected));
    assert_eq!(
        gate_stop_of(&steps, &[verdict(5, "live", "a1", Some("plugin:inst-1"))]),
        None
    );
    // A gate that failed with nobody named (its inputs did not render).
    assert_eq!(
        gate_stop_of(&steps, &[verdict(5, "live", "a1", None)]),
        None
    );
}

#[test]
fn an_expired_wait_stops_the_run_as_expired() {
    let steps = [failed_gate("approve", &["a1"])];
    let stop = gate_stop_of(&steps, &expiry(9, "approve", "a1")).expect("expired");
    assert_eq!(stop.outcome, GateStopOutcome::Expired);
    assert!(!stop.rejected_run());
}

#[test]
fn another_failed_step_keeps_the_run_failed() {
    let steps = [
        step("build", StepStatus::Failed, None, &["a1"]),
        failed_gate("approve", &["a1"]),
    ];
    let stop = gate_stop_of(&steps, &[verdict(5, "approve", "a1", Some("amy"))]).unwrap();
    assert_eq!(stop.outcome, GateStopOutcome::Rejected);
    assert_eq!(stop.other_failed_step, Some(id("build")));
    assert!(!stop.rejected_run());
}

#[test]
fn two_rejected_gates_read_rejected_and_a_rejection_wins_over_an_expiry() {
    let both = [failed_gate("qa", &["a1"]), failed_gate("approve", &["a1"])];
    let stop = gate_stop_of(
        &both,
        &[
            verdict(5, "qa", "a1", Some("bob")),
            verdict(6, "approve", "a1", Some("amy")),
        ],
    )
    .unwrap();
    assert_eq!(stop.verdict.step, id("qa"));
    assert!(stop.rejected_run());

    let mut events = expiry(5, "qa", "a1");
    events.push(verdict(6, "approve", "a1", Some("amy")));
    let stop = gate_stop_of(&both, &events).unwrap();
    assert_eq!(stop.outcome, GateStopOutcome::Rejected);
    assert_eq!(stop.verdict.step, id("approve"));
    assert_eq!(stop.other_failed_step, Some(id("qa")));
}

#[test]
fn two_rejected_gates_name_the_one_that_failed_first() {
    // `qa` is first in step order but `approve` failed first.
    let both = [failed_gate("qa", &["a1"]), failed_gate("approve", &["a1"])];
    let failed = |ms, step: &str| {
        at(
            ms,
            EventPayload::StepTransitioned {
                step: id(step),
                from: StepStatus::Running,
                to: StepStatus::Failed,
            },
        )
    };
    let events = [
        failed(4, "approve"),
        verdict(4, "approve", "a1", Some("amy")),
        failed(5, "qa"),
        verdict(5, "qa", "a1", Some("bob")),
    ];
    let stop = gate_stop_of(&both, &events).unwrap();
    assert_eq!(stop.verdict.step, id("approve"));
    assert_eq!(stop.verdict.by.as_deref(), Some("amy"));
}

#[test]
fn a_verdict_from_before_a_rearm_does_not_count() {
    // Rejected on a1; retried, the new wait a2 failed with no verdict of its
    // own (a shared service it uses never became ready).
    let steps = [failed_gate("approve", &["a1", "a2"])];
    assert_eq!(
        gate_stop_of(&steps, &[verdict(5, "approve", "a1", Some("amy"))]),
        None
    );
}

#[test]
fn the_latest_verdict_names_who_rejected() {
    let steps = [failed_gate("approve", &["a1", "a2"])];
    let stop = gate_stop_of(
        &steps,
        &[
            verdict(5, "approve", "a1", Some("bob")),
            verdict(9, "approve", "a2", Some("carol")),
        ],
    )
    .unwrap();
    assert_eq!(stop.verdict.by.as_deref(), Some("carol"));
}

#[test]
fn an_expiry_journalled_at_another_time_is_not_this_verdicts() {
    let steps = [failed_gate("approve", &["a1"])];
    let mut events = vec![at(
        3,
        EventPayload::GateExpired {
            step: StepId("approve".into()),
        },
    )];
    events.push(verdict(9, "approve", "a1", None));
    assert_eq!(gate_stop_of(&steps, &events), None);
}
