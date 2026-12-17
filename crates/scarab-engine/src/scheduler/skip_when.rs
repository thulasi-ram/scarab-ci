//! A Step's `skip_when` (ADR-0094), decided once when the Step is reached:
//! before a gate's `approve_when` and wait, and before a container Step's
//! shared-service check and skip-if-unchanged.
//!
//! - True: the Step is **Skipped by condition**. The decision
//!   ([`StepSkippedByCondition`]) and the move to `Skipped` commit together
//!   ([`StepStore::decide_skip_when`]), fenced on the Run's interventions, and
//!   the cascade skips the Steps after it as for any Skipped Step.
//! - Not true: the decision ([`SkipWhenNotSkipped`]) is journaled alone, so
//!   no pass decides it again for this reach. A gate is then decided as
//!   without the key; a container Step runs, or, when the condition had no
//!   value, fails with failure class `config` when it launches.
//!
//! A reach starts at the Step's latest re-arm ([`is_skip_when_rearm`]): a
//! Rerun or Retry that re-arms it decides again. **Ask anyway**
//! ([`SkipWhenAskedAnyway`]) re-arms a gate with the reach decided as not
//! skipped.
//!
//! [`StepStore::decide_skip_when`]: crate::stores::StepStore::decide_skip_when

use super::gate_wait::{gate_reached, open_gate_attempt};
use super::*;
use crate::{SkipWhenAskedAnyway, SkipWhenNotSkipped, StepSkippedByCondition};

/// How a Step's `skip_when` decided its current reach ([`skip_when_reach`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipWhenReach {
    /// True: the Step is Skipped by condition.
    Skipped { condition: GateCondition },
    /// Not true. `error`: the condition had no value (`reason` says why),
    /// rather than being `false`.
    NotSkipped {
        condition: GateCondition,
        reason: String,
        error: bool,
    },
    /// **Ask anyway**: a person re-armed the gate without its condition.
    AskedAnyway { by: Option<String> },
}

/// Is `kind` a **re-arm** of Step `step` for its `skip_when`, the start of
/// a new reach? A Rerun or Retry that names it, its move back to `Pending`
/// out of a terminal status, or its open Attempt superseded. A Step that
/// waits for the Data Depot goes back to `Pending` from `Running`, and an
/// auto-retry re-arms it to `Ready`: neither is a new reach.
fn is_skip_when_rearm(kind: &EventPayload, step: &StepId) -> bool {
    match kind {
        EventPayload::StepTransitioned {
            step: s,
            from,
            to: StepStatus::Pending,
        } => s == step && from.is_terminal(),
        EventPayload::AttemptSuperseded { step: s, .. } => s == step,
        EventPayload::RunRerunRequested { invalidated, .. }
        | EventPayload::StepRetryRequested { invalidated, .. } => invalidated.contains(step),
        _ => false,
    }
}

/// How Step `step`'s `skip_when` decided its reach since its latest re-arm,
/// by event position: `None` before it is reached again, and for a Step
/// with no `skip_when`. `events` are its Run's, in append order.
pub fn skip_when_reach(events: &[EventKind], step: &StepId) -> Option<SkipWhenReach> {
    let from = events
        .iter()
        .rposition(|e| is_skip_when_rearm(&e.kind, step))
        .map_or(0, |i| i + 1);
    events[from..].iter().rev().find_map(|e| {
        if let Some(r) = StepSkippedByCondition::from_payload(&e.kind) {
            return (&r.step == step).then_some(SkipWhenReach::Skipped {
                condition: r.condition,
            });
        }
        if let Some(r) = SkipWhenNotSkipped::from_payload(&e.kind) {
            return (&r.step == step).then_some(SkipWhenReach::NotSkipped {
                condition: r.condition,
                reason: r.reason,
                error: r.error,
            });
        }
        SkipWhenAskedAnyway::from_payload(&e.kind)
            .filter(|r| &r.step == step)
            .map(|r| SkipWhenReach::AskedAnyway { by: r.by })
    })
}

/// The Steps of `steps` that are **Skipped by condition** now: `Skipped`,
/// with their current reach decided true. `events` are the Run's.
pub fn skipped_by_condition(
    events: &[EventKind],
    steps: &[StepRun],
) -> std::collections::HashSet<StepId> {
    steps
        .iter()
        .filter(|s| s.status == StepStatus::Skipped)
        .filter(|s| {
            matches!(
                skip_when_reach(events, &s.step),
                Some(SkipWhenReach::Skipped { .. })
            )
        })
        .map(|s| s.step.clone())
        .collect()
}

/// Why container Step `step`, whose `skip_when` is `expr`, may not launch:
/// its condition had no value when it was reached (a `config` failure,
/// ADR-0094 §4), or its reach was never decided (no launch path may run a
/// Step with a `skip_when` it did not decide). `None` when it was decided
/// and did not skip it.
pub(crate) fn skip_when_refusal(events: &[EventKind], step: &StepId, expr: &str) -> Option<String> {
    match skip_when_reach(events, step) {
        Some(SkipWhenReach::NotSkipped { error: false, .. })
        | Some(SkipWhenReach::AskedAnyway { .. }) => None,
        Some(SkipWhenReach::NotSkipped {
            reason,
            error: true,
            ..
        }) => Some(format!("its `skip_when` `{expr}` has no value: {reason}")),
        Some(SkipWhenReach::Skipped { .. }) => Some(format!(
            "its `skip_when` `{expr}` skipped it; it does not launch"
        )),
        None => Some(format!(
            "its `skip_when` `{expr}` was not decided before it launched"
        )),
    }
}

/// What a pass does with a reached Step that has a `skip_when`
/// ([`Scheduler::reach_skip_when`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SkipWhenStep {
    /// Go on as without the key: a gate to its `approve_when` and wait, a
    /// container Step to admission.
    Proceeds,
    /// A container Step whose condition had no value: it is admitted
    /// without the shared-service check or skip-if-unchanged, and its
    /// launch fails it with failure class `config`.
    Fails,
    /// Leave it this pass: it was Skipped by condition, or nothing was
    /// written (the Step moved, or an intervention landed since the reads),
    /// and the next pass looks again.
    Leaves,
}

impl Scheduler<'_> {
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
        let not_skipped = |error: bool| match (error, me.is_gate()) {
            (true, false) => SkipWhenStep::Fails,
            _ => SkipWhenStep::Proceeds,
        };
        match skip_when_reach(&self.db.events(run).await?, step) {
            Some(SkipWhenReach::NotSkipped { error, .. }) => return Ok(not_skipped(error)),
            Some(SkipWhenReach::AskedAnyway { .. }) => return Ok(SkipWhenStep::Proceeds),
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
                not_skipped(false),
                vec![SkipWhenNotSkipped {
                    step: step.clone(),
                    condition,
                    reason,
                    error: false,
                }
                .payload()],
            ),
            scarab_pipeline::SkipDecision::Error { reason, .. } => (
                StepStatus::Pending,
                not_skipped(true),
                vec![SkipWhenNotSkipped {
                    step: step.clone(),
                    condition,
                    reason,
                    error: true,
                }
                .payload()],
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventPayload) -> EventKind {
        event(&RunId("r".into()), kind, Timestamp(0))
    }

    fn condition() -> GateCondition {
        GateCondition {
            expression: "outputs.plan.changes == 0".into(),
            values: Default::default(),
        }
    }

    /// A Rerun that names the Step starts a new reach; a Step that goes
    /// back to `Pending` from `Running` (a Data Depot wait) does not.
    #[test]
    fn a_reach_ends_at_a_rerun_and_not_at_a_depot_wait() {
        let step = StepId("apply".into());
        let mut events = vec![
            ev(SkipWhenNotSkipped {
                step: step.clone(),
                condition: condition(),
                reason: "`skip_when` is false".into(),
                error: false,
            }
            .payload()),
            ev(EventPayload::StepTransitioned {
                step: step.clone(),
                from: StepStatus::Running,
                to: StepStatus::Pending,
            }),
        ];
        assert!(matches!(
            skip_when_reach(&events, &step),
            Some(SkipWhenReach::NotSkipped { error: false, .. })
        ));
        events.push(ev(EventPayload::RunRerunRequested {
            target: StepId("plan".into()),
            invalidated: vec![StepId("plan".into()), step.clone()],
            by: None,
            widened: vec![],
            via: None,
        }));
        assert_eq!(skip_when_reach(&events, &step), None);
        events.push(ev(StepSkippedByCondition {
            step: step.clone(),
            condition: condition(),
        }
        .payload()));
        assert_eq!(
            skip_when_reach(&events, &step),
            Some(SkipWhenReach::Skipped {
                condition: condition()
            })
        );
        assert_eq!(skip_when_reach(&events, &StepId("plan".into())), None);
    }
}
