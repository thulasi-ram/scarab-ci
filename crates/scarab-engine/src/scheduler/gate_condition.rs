//! A `manual` gate's `approve_when` (ADR-0091 §2), decided once when the
//! gate is reached, before its wait opens: **approved by condition**, the
//! gate passes and no wait ever shows; otherwise the wait opens as for any
//! `manual` gate, with the reason recorded beside it.
//!
//! The decision and what it wrote commit together
//! ([`GateStore::decide_gate_reach`]): the approval's `GateResolved`, or the
//! wait's `AttemptStarted` followed by `GateConditionNotApproved`, and the
//! `gate.resolve` Policies' decision when they were asked. A pass
//! that finds the wait open does not decide again, so a crash or a new
//! leader never evaluates it twice for one reach. A Rerun or Retry that
//! re-arms the gate starts a new reach, decided from the new Results.
//!
//! [`GateStore::decide_gate_reach`]: crate::stores::GateStore::decide_gate_reach

use super::gate_wait::{gate_reached, is_gate_rearm, open_gate_attempt, wait_began_at};
use super::*;

/// The reason a true condition gives on the gate it approves.
pub const APPROVED_BY_CONDITION: &str = "approved by its condition";

impl Scheduler<'_> {
    /// Decide reached `manual` gate `gate`'s condition `expr` and write it.
    /// The wait's open Attempt when the gate waits for a person; `None` when
    /// it passed, or when nothing was written (the gate moved, a wait is
    /// open, or an intervention landed since): the next pass looks again.
    /// `environment_approval`: the gate may be an Environment approval
    /// gate, which a condition never approves (Run creation refuses one
    /// with a condition; a Run stored otherwise still waits for people).
    pub(super) async fn decide_gate_condition(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        expr: &str,
        environment_approval: bool,
    ) -> Result<Option<Attempt>, SchedulerError> {
        // The guard before the decision's reads: a Rerun, Retry or cancel
        // committed after them wins, and the next pass decides again.
        let Some(guard) = self.db.run_guard(run).await? else {
            return Ok(None);
        };
        let steps = self.db.steps_of_run(run).await?;
        let Some(gate) = steps.iter().find(|s| &s.step == step) else {
            return Ok(None);
        };
        if gate.status != StepStatus::Pending || !gate_reached(gate, &steps) {
            return Ok(None);
        }
        if let Some(open) = open_gate_attempt(gate) {
            return Ok(Some(open.clone()));
        }
        let decided = if environment_approval {
            scarab_pipeline::ConditionDecision {
                approved: false,
                values: Default::default(),
                reason: Some(
                    "an Environment approval gate is approved by the Environment's approvers, \
                     never by a condition"
                        .to_string(),
                ),
            }
        } else {
            crate::render::decide_gate_condition(self.db, run, gate, expr, &steps).await?
        };
        let condition = GateCondition {
            expression: expr.to_string(),
            values: decided.values,
        };
        // A true condition is an approval: the executor's refusal of any
        // pass (a yanked library), then the `gate.resolve` Policies. Their
        // decision is written with the reach below, or not at all.
        let mut policy_decision = None;
        let refused = if decided.approved {
            match self.executor.gate_refusal(gate).await? {
                Some(r) => Some(Some(r)),
                None => {
                    let check = self.executor.check_condition(gate, &condition).await?;
                    policy_decision = check.decision;
                    check.refusal.map(Some)
                }
            }
        } else {
            Some(decided.reason)
        };
        let now = self.clock.now().await;
        let started = wait_began_at(&self.db.events(run).await?, gate, now);
        let reach = match refused {
            None => GateReach::Approved(GateResolution {
                passed: true,
                reason: APPROVED_BY_CONDITION.to_string(),
                expired: false,
                by: None,
                via: None,
                fence: None,
                legacy_started_at: started,
                at: now,
                outputs: None,
                condition: Some(condition),
            }),
            Some(reason) => GateReach::Waits(
                crate::GateConditionNotApproved {
                    step: step.clone(),
                    condition,
                    reason,
                }
                .payload(),
            ),
        };
        let attempt = self
            .db
            .decide_gate_reach(
                leader,
                run,
                step,
                guard.rearm_seq,
                started,
                now,
                &reach,
                policy_decision.as_ref(),
            )
            .await?;
        Ok(attempt.filter(|a| a.outcome == AttemptOutcome::Running))
    }
}

/// How a gate's `approve_when` decided its current reach
/// ([`gate_condition_decided`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConditionDecided {
    /// The condition and the values it read.
    pub condition: GateCondition,
    /// `true`: it approved the gate. `false`: the gate waited for a person.
    pub approved: bool,
    /// Why it did not approve, when that was not a plain `false`.
    pub reason: Option<String>,
}

/// How gate `step`'s `approve_when` decided its reach since its latest
/// re-arm, by event position like [`gate_approvers`](super::gate_approvers):
/// the approval's `GateResolved`, or the `GateConditionNotApproved` its wait
/// opened with. `None` before the gate is reached again, and for a gate
/// with no condition.
pub fn gate_condition_decided(events: &[EventKind], step: &StepId) -> Option<ConditionDecided> {
    let from = events
        .iter()
        .rposition(|e| is_gate_rearm(&e.kind, step))
        .map_or(0, |i| i + 1);
    events[from..].iter().rev().find_map(|e| match &e.kind {
        EventPayload::GateResolved {
            step: s,
            condition: Some(condition),
            ..
        } if s == step => Some(ConditionDecided {
            condition: condition.clone(),
            approved: true,
            reason: None,
        }),
        other => crate::GateConditionNotApproved::from_payload(other)
            .filter(|d| &d.step == step)
            .map(|d| ConditionDecided {
                condition: d.condition,
                approved: false,
                reason: d.reason,
            }),
    })
}
