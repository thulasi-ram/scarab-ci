//! Where a gate's current wait stands, read from its step row and the Run's
//! journal: the one answer the Run page, the run list, the gates inbox and
//! a Plugin's frame all show.
//!
//! The **current wait** is everything since the gate's latest re-arm
//! ([`is_gate_rearm`]), by event position. A Retry or a Rerun re-arms a
//! resolved gate: its old verdict and its old Attempt belong to the wait
//! before, so a re-armed gate is `not_reached` again until the engine opens
//! a new wait.
//!
//! The facts every reader of a wait and every writer of one starts from
//! live here, below the code that acts on gates: whether a gate is reached,
//! its open wait, what re-arms it, and when its wait clock starts.

use std::collections::HashMap;

use crate::{
    Attempt, AttemptId, AttemptOutcome, EventKind, EventPayload, RunStatus, StepId, StepRun,
    StepStatus, Timestamp,
};

/// Where a gate's current wait stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateWaitState {
    /// No wait is open: a need has not finished, or the gate was re-armed
    /// and the engine has not opened its new wait yet.
    NotReached,
    /// The wait is open: every need finished and its Attempt runs.
    Open,
    /// Released: the gate step `Succeeded`.
    Passed,
    /// Failed: rejected, or failed by its releaser.
    Failed,
    /// Failed because its `gate.expires_after` deadline passed.
    Expired,
    /// The Run was cancelled (or dead-lettered) before the wait resolved.
    Cancelled,
    /// The gate will not run in this Run: a need failed.
    Skipped,
}

impl GateWaitState {
    /// The wire name: `not_reached`, `open`, `passed`, `failed`, `expired`,
    /// `cancelled` or `skipped`.
    pub fn as_str(self) -> &'static str {
        match self {
            GateWaitState::NotReached => "not_reached",
            GateWaitState::Open => "open",
            GateWaitState::Passed => "passed",
            GateWaitState::Failed => "failed",
            GateWaitState::Expired => "expired",
            GateWaitState::Cancelled => "cancelled",
            GateWaitState::Skipped => "skipped",
        }
    }
}

/// A gate's current wait ([`current_gate_wait`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentGateWait {
    pub state: GateWaitState,
    /// The Attempt of the current wait, once it was reached: the open one,
    /// or the one its verdict or a cancel closed. `None` before the wait is
    /// reached, so nothing of an earlier wait (its inputs) is read for it.
    pub attempt: Option<AttemptId>,
    /// When the current wait ended: its verdict, or the cancel. `None`
    /// while it is open or was never reached.
    pub resolved_at: Option<Timestamp>,
}

/// Is `gate` a **waiting gate**: `Pending`, every need met
/// ([`StepRun::meets_needs`]: `Succeeded` or an allowed failure), and its
/// latest Attempt still `Running`? `steps` are its Run's steps.
pub fn is_waiting_gate(gate: &StepRun, steps: &[StepRun]) -> bool {
    gate.status == StepStatus::Pending
        && gate_reached(gate, steps)
        && open_gate_attempt(gate).is_some()
}

/// The waiting gates of a Run's `steps` ([`is_waiting_gate`]), in step
/// order.
pub fn waiting_gates(steps: &[StepRun]) -> Vec<&StepRun> {
    steps.iter().filter(|s| is_waiting_gate(s, steps)).collect()
}

/// Where gate `gate`'s current wait stands. `steps` are its Run's steps and
/// `events` its Run's journal, in append order. The verdict is the one the
/// journal recorded (`GateResolved`), never re-derived; the step's status
/// says whether the current wait has one.
pub fn current_gate_wait(
    gate: &StepRun,
    steps: &[StepRun],
    events: &[EventKind],
) -> CurrentGateWait {
    let from = events
        .iter()
        .rposition(|e| is_gate_rearm(&e.kind, &gate.step))
        .map_or(0, |i| i + 1);
    let current = &events[from..];
    let ended_at = |to: StepStatus| {
        current.iter().rev().find_map(|e| match &e.kind {
            EventPayload::StepTransitioned { step, to: t, .. }
                if step == &gate.step && *t == to =>
            {
                Some(e.at)
            }
            _ => None,
        })
    };
    let latest = gate.attempts.last();
    let started_in_current = |id: &AttemptId| {
        current.iter().any(|e| {
            matches!(&e.kind, EventPayload::AttemptStarted { step, attempt }
                if step == &gate.step && attempt == id)
        })
    };
    let state = match gate.status {
        StepStatus::Succeeded => GateWaitState::Passed,
        StepStatus::Failed => {
            let expired = current.iter().any(
                |e| matches!(&e.kind, EventPayload::GateExpired { step } if step == &gate.step),
            );
            if expired {
                GateWaitState::Expired
            } else {
                GateWaitState::Failed
            }
        }
        StepStatus::Cancelled => {
            return CurrentGateWait {
                state: GateWaitState::Cancelled,
                attempt: latest
                    .filter(|a| a.outcome == AttemptOutcome::Cancelled && started_in_current(&a.id))
                    .map(|a| a.id.clone()),
                resolved_at: ended_at(StepStatus::Cancelled),
            }
        }
        StepStatus::Skipped => GateWaitState::Skipped,
        _ if is_waiting_gate(gate, steps) => {
            return CurrentGateWait {
                state: GateWaitState::Open,
                attempt: latest.map(|a| a.id.clone()),
                resolved_at: None,
            }
        }
        _ => GateWaitState::NotReached,
    };
    if !matches!(
        state,
        GateWaitState::Passed | GateWaitState::Failed | GateWaitState::Expired
    ) {
        return CurrentGateWait {
            state,
            attempt: None,
            resolved_at: None,
        };
    }
    // A verdict: its `GateResolved`, or, in a journal from before verdicts
    // were recorded, the step's own transition and its latest Attempt if
    // that Attempt started in the current wait.
    let verdict = current.iter().rev().find_map(|e| match &e.kind {
        EventPayload::GateResolved { step, attempt, .. } if step == &gate.step => {
            Some((attempt.clone(), e.at))
        }
        _ => None,
    });
    let (attempt, resolved_at) = match verdict {
        Some((attempt, at)) => (Some(attempt), Some(at)),
        None => (
            latest
                .filter(|a| started_in_current(&a.id))
                .map(|a| a.id.clone()),
            ended_at(gate.status),
        ),
    };
    CurrentGateWait {
        state,
        attempt,
        resolved_at,
    }
}

/// Is gate `gate` **reached** — has every one of its needs Succeeded, or
/// ended an allowed failure?
pub(super) fn gate_reached(gate: &StepRun, steps: &[StepRun]) -> bool {
    gate.needs
        .iter()
        .all(|n| steps.iter().any(|s| &s.step == n && s.meets_needs()))
}

/// The gate's open wait: its last Attempt while that Attempt is still
/// `Running`. A gate's step status stays `Pending` while it waits, so the open
/// Attempt — not the status — is what distinguishes "waiting" from "not yet
/// reached". `None` for a non-gate step.
pub(super) fn open_gate_attempt(step: &StepRun) -> Option<&Attempt> {
    if !step.is_gate() {
        return None;
    }
    step.attempts
        .last()
        .filter(|a| a.outcome == AttemptOutcome::Running)
}

/// Is `kind` a **re-arm** of gate `step` — the boundary between two wait
/// episodes? The gate itself went back to `Pending` (a Retry/Rerun of a
/// resolved gate), its still-open Attempt was superseded (a Rerun of an
/// upstream, or of the gate, while it waited), or a Rerun named it in its
/// invalidation set — which also covers a gate that was reached but had no
/// Attempt yet, so neither of the other two was written for it.
pub(super) fn is_gate_rearm(kind: &EventPayload, step: &StepId) -> bool {
    match kind {
        EventPayload::StepTransitioned {
            step: s,
            to: StepStatus::Pending,
            ..
        } => s == step,
        EventPayload::AttemptSuperseded { step: s, .. } => s == step,
        EventPayload::RunRerunRequested { invalidated, .. } => invalidated.contains(step),
        _ => false,
    }
}

/// When gate `gate`'s current wait began — the per-gate clock start (slice b,
/// criterion 3), never later than `now`: the later of
///
/// - its needs' finishes, taken **per need**: each need's latest finish
///   (`StepTransitioned → Succeeded`, `GateReleased`, or
///   `GateResolved { passed: true }`) since that need's own latest re-arm to
///   `Pending`. A need with no such finish in the log — it is Succeeded in
///   the rows, but its finish event was never written (a crash between a CAS
///   and its journal) — counts as `now`, so the clock can only ever start
///   late, never early: a wait is never shortened;
/// - the latest **re-arm** of the gate itself (see [`is_gate_rearm`]), so a
///   Retry/Rerun starts a fresh clock;
/// - for a gate with **no** needs only, the run's first `→ Running`.
///
/// A pure function of the event log, computed once when the gate's Attempt
/// is minted and then frozen on `Attempt::started_at` — so it survives a
/// crash and is identical on every re-tick. `now` when the log holds none of
/// these (a hand-seeded run).
pub fn wait_began_at(events: &[EventKind], gate: &StepRun, now: Timestamp) -> Timestamp {
    let mut first_running: Option<i64> = None;
    let mut rearmed: Option<i64> = None;
    let mut finished: HashMap<&StepId, Option<i64>> =
        gate.needs.iter().map(|n| (n, None)).collect();
    for e in events {
        let at = e.at.0;
        match &e.kind {
            EventPayload::RunTransitioned {
                to: RunStatus::Running,
                ..
            } => {
                first_running.get_or_insert(at);
            }
            EventPayload::StepTransitioned {
                step,
                to: StepStatus::Succeeded,
                ..
            }
            | EventPayload::GateReleased { step }
            | EventPayload::GateResolved {
                step, passed: true, ..
            } => {
                if let Some(f) = finished.get_mut(step) {
                    *f = Some(f.map_or(at, |l| l.max(at)));
                }
            }
            // A need re-armed: its earlier finish belongs to an earlier episode.
            EventPayload::StepTransitioned {
                step,
                to: StepStatus::Pending,
                ..
            } => {
                if let Some(f) = finished.get_mut(step) {
                    *f = None;
                }
            }
            _ => {}
        }
        if is_gate_rearm(&e.kind, &gate.step) {
            rearmed = Some(rearmed.map_or(at, |l| l.max(at)));
        }
    }
    let needs_finished = if gate.needs.is_empty() {
        first_running
    } else if finished.values().any(Option::is_none) {
        Some(now.0)
    } else {
        finished.values().flatten().copied().max()
    };
    let start = match (needs_finished, rearmed) {
        (Some(f), Some(r)) => f.max(r),
        (Some(t), None) | (None, Some(t)) => t,
        (None, None) => now.0,
    };
    Timestamp(start.min(now.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attempt, FailureKind, RunId, StepId};

    fn step(id: &str, status: StepStatus, needs: &[&str]) -> StepRun {
        StepRun {
            run: RunId("r1".into()),
            step: StepId(id.into()),
            status,
            attempts: Vec::new(),
            needs: needs.iter().map(|n| StepId((*n).into())).collect(),
            gate_kind: None,
            check_lane: None,
            key: None,
        }
    }

    fn attempt(id: &str, outcome: AttemptOutcome) -> Attempt {
        Attempt {
            id: AttemptId(id.into()),
            started_at: Timestamp(1),
            failure: None,
            failure_detail: None,
            outcome,
            exit_code: None,
            allowed_failure: false,
        }
    }

    fn gate(status: StepStatus, attempts: &[(&str, AttemptOutcome)]) -> StepRun {
        let mut g = step("approve", status, &["build"]);
        g.gate_kind = Some("plugin".into());
        g.attempts = attempts.iter().map(|(id, o)| attempt(id, *o)).collect();
        g
    }

    fn built() -> StepRun {
        let mut b = step("build", StepStatus::Succeeded, &[]);
        b.attempts.push(attempt("a1", AttemptOutcome::Succeeded));
        b
    }

    fn at(ms: i64, kind: EventPayload) -> EventKind {
        EventKind {
            version: 1,
            run: RunId("r1".into()),
            kind,
            at: Timestamp(ms),
        }
    }

    fn approve() -> StepId {
        StepId("approve".into())
    }

    fn started(id: &str) -> EventPayload {
        EventPayload::AttemptStarted {
            step: approve(),
            attempt: AttemptId(id.into()),
        }
    }

    fn resolved(id: &str, passed: bool) -> EventPayload {
        EventPayload::GateResolved {
            step: approve(),
            attempt: AttemptId(id.into()),
            passed,
            reason: None,
            deployment: None,
            by: None,
            via: None,
            condition: None,
        }
    }

    fn to(status: StepStatus, from: StepStatus) -> EventPayload {
        EventPayload::StepTransitioned {
            step: approve(),
            from,
            to: status,
        }
    }

    /// `lint` (an allowed failure) -> `approve` (a manual gate): the engine
    /// opens the wait, so the runs list and the gates inbox list it too.
    #[test]
    fn a_gate_behind_an_allowed_failure_is_a_waiting_gate() {
        let mut lint = step("lint", StepStatus::Failed, &[]);
        lint.attempts.push(Attempt {
            failure: Some(FailureKind::Step),
            exit_code: Some(1),
            allowed_failure: true,
            ..attempt("a1", AttemptOutcome::Failed)
        });
        let mut hard = step("hard", StepStatus::Failed, &[]);
        hard.attempts.push(Attempt {
            failure: Some(FailureKind::Step),
            exit_code: Some(1),
            ..attempt("a1", AttemptOutcome::Failed)
        });
        let gate = |id: &str, need: &str| {
            let mut g = step(id, StepStatus::Pending, &[need]);
            g.gate_kind = Some("manual".into());
            g.attempts.push(attempt("a1", AttemptOutcome::Running)); // the open wait
            g
        };
        let steps = vec![
            lint,
            hard,
            gate("approve", "lint"),
            gate("after-hard", "hard"),
        ];
        let waiting: Vec<&str> = waiting_gates(&steps)
            .into_iter()
            .map(|s| s.step.0.as_str())
            .collect();
        assert_eq!(waiting, vec!["approve"]);
    }

    /// Each state of one gate, read from its row and the journal.
    #[test]
    fn every_state_of_a_gate_wait() {
        let read = |g: StepRun, events: &[EventKind]| {
            let steps = vec![built(), g];
            current_gate_wait(&steps[1], &steps, events)
        };
        // Not reached: no wait yet.
        let w = read(gate(StepStatus::Pending, &[]), &[]);
        assert_eq!(w.state, GateWaitState::NotReached);
        assert_eq!(w.attempt, None);

        // Open.
        let open = [at(10, started("a1"))];
        let w = read(
            gate(StepStatus::Pending, &[("a1", AttemptOutcome::Running)]),
            &open,
        );
        assert_eq!(w.state, GateWaitState::Open);
        assert_eq!(w.attempt, Some(AttemptId("a1".into())));
        assert_eq!(w.resolved_at, None);

        // Passed and failed, with the verdict's time.
        let passed = [
            at(10, started("a1")),
            at(20, to(StepStatus::Succeeded, StepStatus::Pending)),
            at(20, resolved("a1", true)),
        ];
        let w = read(
            gate(StepStatus::Succeeded, &[("a1", AttemptOutcome::Succeeded)]),
            &passed,
        );
        assert_eq!(w.state, GateWaitState::Passed);
        assert_eq!(w.resolved_at, Some(Timestamp(20)));
        let failed = [
            at(10, started("a1")),
            at(30, to(StepStatus::Failed, StepStatus::Pending)),
            at(30, resolved("a1", false)),
        ];
        let w = read(
            gate(StepStatus::Failed, &[("a1", AttemptOutcome::Failed)]),
            &failed,
        );
        assert_eq!(w.state, GateWaitState::Failed);
        assert_eq!(w.attempt, Some(AttemptId("a1".into())));

        // Expired.
        let expired = [
            at(10, started("a1")),
            at(40, EventPayload::GateExpired { step: approve() }),
            at(40, to(StepStatus::Failed, StepStatus::Pending)),
            at(40, resolved("a1", false)),
        ];
        let w = read(
            gate(StepStatus::Failed, &[("a1", AttemptOutcome::Failed)]),
            &expired,
        );
        assert_eq!(w.state, GateWaitState::Expired);
        assert_eq!(w.resolved_at, Some(Timestamp(40)));

        // Cancelled while it waited: the closed wait's Attempt and when.
        let cancelled = [
            at(10, started("a1")),
            at(50, to(StepStatus::Cancelled, StepStatus::Pending)),
        ];
        let w = read(
            gate(StepStatus::Cancelled, &[("a1", AttemptOutcome::Cancelled)]),
            &cancelled,
        );
        assert_eq!(w.state, GateWaitState::Cancelled);
        assert_eq!(w.attempt, Some(AttemptId("a1".into())));
        assert_eq!(w.resolved_at, Some(Timestamp(50)));
        // Cancelled before it was reached.
        let w = read(
            gate(StepStatus::Cancelled, &[]),
            &[at(50, to(StepStatus::Cancelled, StepStatus::Pending))],
        );
        assert_eq!(w.state, GateWaitState::Cancelled);
        assert_eq!(w.attempt, None);

        // Skipped.
        let w = read(gate(StepStatus::Skipped, &[]), &[]);
        assert_eq!(w.state, GateWaitState::Skipped);
    }

    /// In a journal from before verdicts were recorded, a verdict names the
    /// latest Attempt only when it started in the current wait: one from
    /// the wait before a re-arm is not this wait's.
    #[test]
    fn a_verdict_without_gate_resolved_names_only_an_attempt_of_the_current_wait() {
        let g = gate(StepStatus::Failed, &[("a1", AttemptOutcome::Failed)]);
        let steps = vec![built(), g];
        let before_rearm = [
            at(10, started("a1")),
            at(20, to(StepStatus::Pending, StepStatus::Failed)),
            at(30, to(StepStatus::Failed, StepStatus::Pending)),
        ];
        let w = current_gate_wait(&steps[1], &steps, &before_rearm);
        assert_eq!(w.state, GateWaitState::Failed);
        assert_eq!(w.attempt, None);
        assert_eq!(w.resolved_at, Some(Timestamp(30)));

        let after_rearm = [
            at(20, to(StepStatus::Pending, StepStatus::Failed)),
            at(25, started("a1")),
            at(30, to(StepStatus::Failed, StepStatus::Pending)),
        ];
        let w = current_gate_wait(&steps[1], &steps, &after_rearm);
        assert_eq!(w.attempt, Some(AttemptId("a1".into())));
        assert_eq!(w.resolved_at, Some(Timestamp(30)));
    }

    /// A rerun re-arms a passed gate: its old verdict and Attempt are of the
    /// wait before, so it reads `not_reached` until the new wait opens, then
    /// `open` with the new Attempt.
    #[test]
    fn a_rerun_gate_is_not_reached_until_its_new_wait_opens() {
        let mut events = vec![
            at(10, started("a1")),
            at(20, to(StepStatus::Succeeded, StepStatus::Pending)),
            at(20, resolved("a1", true)),
            at(30, to(StepStatus::Pending, StepStatus::Succeeded)),
        ];
        let rearmed = gate(StepStatus::Pending, &[("a1", AttemptOutcome::Succeeded)]);
        let steps = vec![built(), rearmed];
        let w = current_gate_wait(&steps[1], &steps, &events);
        assert_eq!(
            w,
            CurrentGateWait {
                state: GateWaitState::NotReached,
                attempt: None,
                resolved_at: None
            }
        );

        events.push(at(40, started("a2")));
        let reopened = gate(
            StepStatus::Pending,
            &[
                ("a1", AttemptOutcome::Succeeded),
                ("a2", AttemptOutcome::Running),
            ],
        );
        let steps = vec![built(), reopened];
        let w = current_gate_wait(&steps[1], &steps, &events);
        assert_eq!(w.state, GateWaitState::Open);
        assert_eq!(w.attempt, Some(AttemptId("a2".into())));
    }
}
