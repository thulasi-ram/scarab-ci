//! The conditions written on a Step, decided once when the Step is reached:
//! its `skip_when` first, then a gate's `approve_when`.
//!
//! **`skip_when`** (ADR-0094) is decided before a gate's `approve_when` and
//! wait, and before a container Step's shared-service check and
//! skip-if-unchanged.
//!
//! - True: the Step is **Skipped by condition**. The decision
//!   ([`StepSkippedByCondition`]) and the move to `Skipped` commit together
//!   ([`StepStore::decide_skip_when`]), fenced on the Run's interventions, and
//!   the cascade skips the Steps after it as for any Skipped Step.
//! - Not true: the decision ([`SkipWhenNotSkipped`]) is journaled alone, so
//!   no pass decides it again for this reach. A gate is then decided as
//!   without the key; a container Step runs, or, when the condition had no
//!   value, moves to `Failed` with the decision, with no Attempt (a
//!   `config` failure that is never retried).
//!
//! How a reach was decided is read from the journal by
//! [`skip_when_reach`](crate::skip_when_reach).
//!
//! **`approve_when`** (ADR-0091 §2) on a `manual` gate is decided before its
//! wait opens: **approved by condition**, the gate passes and no wait ever
//! shows; otherwise the wait opens as for any `manual` gate, with the reason
//! recorded beside it.
//!
//! The decision and what it wrote commit together
//! ([`GateStore::decide_gate_reach`]): the approval's `GateResolved`, or the
//! wait's `AttemptStarted` followed by `GateConditionNotApproved`, and the
//! `gate.resolve` Policies' decision when they were asked. A pass
//! that finds the wait open does not decide again, so a crash or a new
//! leader never evaluates it twice for one reach. A Rerun or Retry that
//! re-arms the gate starts a new reach, decided from the new Results.
//!
//! **A person's rejection holds for the rest of the Run.** Before either
//! condition, a `manual` gate a person rejected earlier in its Run
//! ([`person_rejection`](crate::person_rejection)) waits for a person:
//! neither condition is decided for any later reach of it in that Run,
//! whatever re-armed it. The reach journals
//! [`GateAskedAgain`](crate::GateAskedAgain), once, like a `skip_when`
//! decision ([`Scheduler::reach_after_rejection`]).
//!
//! [`StepStore::decide_skip_when`]: crate::stores::StepStore::decide_skip_when
//! [`GateStore::decide_gate_reach`]: crate::stores::GateStore::decide_gate_reach

use super::gate_wait::{gate_reached, is_gate_rearm, open_gate_attempt, wait_began_at};
use super::*;
use crate::{skip_when_reach, SkipWhenNotSkipped, SkipWhenReach, StepSkippedByCondition};

/// What a pass does with a reached Step that has a `skip_when`
/// ([`Scheduler::reach_skip_when`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SkipWhenStep {
    /// Go on as without the key: a gate to its `approve_when` and wait, a
    /// container Step to admission.
    Proceeds,
    /// A gate someone asked anyway (ADR-0094 §7), or one a person rejected
    /// earlier in the Run: it waits for a person. Its `approve_when` is
    /// not decided for this reach, so no condition can release the gate in
    /// place of the person who was asked for.
    AsksAPerson,
    /// Leave it this pass: it was Skipped by condition, a container Step
    /// failed on a condition with no value, or nothing was written (the
    /// Step moved, or an intervention landed since the reads), and the next
    /// pass looks again.
    Leaves,
}

impl Scheduler<'_> {
    /// Reached `manual` gate `step`, before its conditions: when a person
    /// rejected it earlier in the Run, its reach waits for a person, and
    /// [`GateAskedAgain`](crate::GateAskedAgain) is written once for the
    /// reach, fenced as a `skip_when` decision is. `Proceeds` when no person
    /// rejected it, or its reach was already decided another way.
    pub(super) async fn reach_after_rejection(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
    ) -> Result<SkipWhenStep, SchedulerError> {
        let Some(guard) = self.db.run_guard(run).await? else {
            return Ok(SkipWhenStep::Leaves);
        };
        let steps = self.db.steps_of_run(run).await?;
        let Some(me) = steps.iter().find(|s| &s.step == step) else {
            return Ok(SkipWhenStep::Leaves);
        };
        if me.status != StepStatus::Pending || !gate_reached(me, &steps) {
            return Ok(SkipWhenStep::Leaves);
        }
        if open_gate_attempt(me).is_some() {
            return Ok(SkipWhenStep::Proceeds);
        }
        let events = self.db.events(run).await?;
        match skip_when_reach(&events, step) {
            Some(SkipWhenReach::AskedAnyway { .. } | SkipWhenReach::AskedAgain { .. }) => {
                return Ok(SkipWhenStep::AsksAPerson)
            }
            Some(_) => return Ok(SkipWhenStep::Proceeds),
            None => {}
        }
        let Some((rejected_by, rejected_at)) = crate::person_rejection(&events, step) else {
            return Ok(SkipWhenStep::Proceeds);
        };
        let record = crate::GateAskedAgain {
            step: step.clone(),
            rejected_by,
            rejected_at,
        };
        let now = self.clock.now().await;
        let frontier = me.attempts.last().map(|a| &a.id);
        let wrote = self
            .db
            .decide_skip_when(
                leader,
                run,
                step,
                guard.rearm_seq,
                frontier,
                StepStatus::Pending,
                &[event(run, record.payload(), now)],
            )
            .await?;
        Ok(if wrote {
            SkipWhenStep::AsksAPerson
        } else {
            SkipWhenStep::Leaves
        })
    }

    /// Decide reached Step `step`'s `skip_when` `expr`, once per reach, and
    /// write it. A reach already decided is read, not decided again.
    pub(super) async fn reach_skip_when(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        expr: &str,
    ) -> Result<SkipWhenStep, SchedulerError> {
        // The guard before the decision's reads: a Rerun, Retry or cancel
        // committed after them wins, and the next pass decides again.
        let Some(guard) = self.db.run_guard(run).await? else {
            return Ok(SkipWhenStep::Leaves);
        };
        let steps = self.db.steps_of_run(run).await?;
        let Some(me) = steps.iter().find(|s| &s.step == step) else {
            return Ok(SkipWhenStep::Leaves);
        };
        if me.status != StepStatus::Pending || !gate_reached(me, &steps) {
            return Ok(SkipWhenStep::Leaves);
        }
        // A gate's open wait: its reach was decided, as not skipped.
        if open_gate_attempt(me).is_some() {
            return Ok(SkipWhenStep::Proceeds);
        }
        match skip_when_reach(&self.db.events(run).await?, step) {
            // A container Step's error moved it to `Failed` with the
            // decision, so a `Pending` one here is a gate's, or `false`.
            Some(SkipWhenReach::NotSkipped { .. }) => return Ok(SkipWhenStep::Proceeds),
            Some(SkipWhenReach::AskedAnyway { .. } | SkipWhenReach::AskedAgain { .. }) => {
                return Ok(SkipWhenStep::AsksAPerson)
            }
            Some(SkipWhenReach::Skipped { .. }) => return Ok(SkipWhenStep::Leaves),
            None => {}
        }
        let decided = crate::render::decide_skip_when(self.db, run, me, expr, &steps).await?;
        let condition = GateCondition {
            expression: expr.to_string(),
            values: decided.values().clone(),
        };
        let (to, outcome, records) = match decided {
            scarab_pipeline::SkipDecision::Skip { .. } => (
                StepStatus::Skipped,
                SkipWhenStep::Leaves,
                vec![
                    StepSkippedByCondition {
                        step: step.clone(),
                        condition,
                    }
                    .payload(),
                    EventPayload::StepTransitioned {
                        step: step.clone(),
                        from: StepStatus::Pending,
                        to: StepStatus::Skipped,
                    },
                ],
            ),
            scarab_pipeline::SkipDecision::NoSkip { reason, .. } => (
                StepStatus::Pending,
                SkipWhenStep::Proceeds,
                vec![SkipWhenNotSkipped {
                    step: step.clone(),
                    condition,
                    reason,
                    error: false,
                }
                .payload()],
            ),
            // A gate is decided as without the key.
            scarab_pipeline::SkipDecision::Error { reason, .. } if me.is_gate() => (
                StepStatus::Pending,
                SkipWhenStep::Proceeds,
                vec![SkipWhenNotSkipped {
                    step: step.clone(),
                    condition,
                    reason,
                    error: true,
                }
                .payload()],
            ),
            // A container Step fails now, with the decision, as a Step whose
            // shared service failed does: no Attempt is minted, so nothing
            // is claimed or launched, no auto-retry runs, and a deploy Step
            // does not reach its Run's commit point (ADR-0092). The record
            // names the expression and why it had no value: a `config`
            // failure.
            scarab_pipeline::SkipDecision::Error { reason, .. } => (
                StepStatus::Failed,
                SkipWhenStep::Leaves,
                vec![
                    SkipWhenNotSkipped {
                        step: step.clone(),
                        condition,
                        reason,
                        error: true,
                    }
                    .payload(),
                    EventPayload::StepTransitioned {
                        step: step.clone(),
                        from: StepStatus::Pending,
                        to: StepStatus::Failed,
                    },
                ],
            ),
        };
        let now = self.clock.now().await;
        let events: Vec<EventKind> = records.into_iter().map(|k| event(run, k, now)).collect();
        let frontier = me.attempts.last().map(|a| &a.id);
        let wrote = self
            .db
            .decide_skip_when(leader, run, step, guard.rearm_seq, frontier, to, &events)
            .await?;
        Ok(if wrote { outcome } else { SkipWhenStep::Leaves })
    }
}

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
