//! How a Step's `skip_when` (ADR-0094) decided its current reach, read
//! back from the records of it in the Run's journal. The render path,
//! Rerun planning, the scheduler and the server all read it here.
//!
//! A reach starts at the Step's latest re-arm ([`is_skip_when_rearm`]): a
//! Rerun or Retry that re-arms it decides again. Within a reach the latest
//! of [`StepSkippedByCondition`], [`SkipWhenNotSkipped`],
//! [`SkipWhenAskedAnyway`] (**Ask anyway**, a gate re-armed with the reach
//! decided as not skipped) and [`GateAskedAgain`] (a gate reached again in
//! a Run in which it was rejected) says how it was decided.

use super::{
    EventKind, EventPayload, GateAskedAgain, GateCondition, SkipWhenAskedAnyway,
    SkipWhenNotSkipped, StepSkippedByCondition, GATE_NO_LONGER_NEEDED,
};
use crate::{StepId, StepRun, StepStatus};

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
    /// A `manual` gate reached again in a Run in which a person,
    /// `rejected_by`, rejected it: it waits for a person, its conditions not
    /// decided ([`GateAskedAgain`]). Also read for a gate with no
    /// `skip_when`, whose `approve_when` it keeps from being decided.
    AskedAgain { rejected_by: String },
}

/// Is the event at `i` of `events` a **re-arm** of Step `step` for its
/// `skip_when`, the start of a new reach? A Rerun or Retry that names it,
/// its move back to `Pending` out of a terminal status, or its open Attempt
/// superseded. A Step that waits for the Data Depot goes back to `Pending`
/// from `Running`, and an auto-retry re-arms it to `Ready`: neither is a new
/// reach. Nor is the scheduler moving a gate back to `Pending` out of its
/// "no longer needed" skip ([`is_unneeded_unskip`]): the Results it read are
/// the same, so its reach's decision stands, an Ask anyway included.
fn is_skip_when_rearm(events: &[EventKind], i: usize, step: &StepId) -> bool {
    match &events[i].kind {
        EventPayload::StepTransitioned {
            step: s,
            from,
            to: StepStatus::Pending,
        } => s == step && from.is_terminal() && !is_unneeded_unskip(&events[..i], step),
        EventPayload::AttemptSuperseded { step: s, .. } => s == step,
        EventPayload::RunRerunRequested { invalidated, .. }
        | EventPayload::StepRetryRequested { invalidated, .. } => invalidated.contains(step),
        _ => false,
    }
}

/// Is gate `step` Skipped as no longer needed at the end of `before`, the
/// events before its move back to `Pending`? Its latest move is to
/// `Skipped`, right after a `StepSkipped` with [`GATE_NO_LONGER_NEEDED`].
/// Only the scheduler moves it back from there without a Rerun or Retry,
/// and one that does re-arm it is read at its own request.
fn is_unneeded_unskip(before: &[EventKind], step: &StepId) -> bool {
    let mut mine = before.iter().rev().filter_map(|e| match &e.kind {
        EventPayload::StepTransitioned { step: s, to, .. } if s == step => Some(Ok(*to)),
        EventPayload::StepSkipped { step: s, reason } if s == step => Some(Err(reason)),
        _ => None,
    });
    matches!(
        (mine.next(), mine.next()),
        (Some(Ok(StepStatus::Skipped)), Some(Err(reason))) if reason == GATE_NO_LONGER_NEEDED
    )
}

/// How Step `step`'s `skip_when` decided its reach since its latest re-arm,
/// by event position: `None` before it is reached again, and for a Step
/// with no `skip_when` (unless someone rejected the gate earlier in the
/// Run, [`SkipWhenReach::AskedAgain`]). `events` are its Run's, in append
/// order.
pub fn skip_when_reach(events: &[EventKind], step: &StepId) -> Option<SkipWhenReach> {
    let from = (0..events.len())
        .rev()
        .find(|&i| is_skip_when_rearm(events, i, step))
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
        if let Some(r) = GateAskedAgain::from_payload(&e.kind) {
            return (&r.step == step).then_some(SkipWhenReach::AskedAgain {
                rejected_by: r.rejected_by,
            });
        }
        SkipWhenAskedAnyway::from_payload(&e.kind)
            .filter(|r| &r.step == step)
            .map(|r| SkipWhenReach::AskedAnyway { by: r.by })
    })
}

/// Who last rejected gate `step` in its Run, and when: the latest
/// `GateResolved` that failed it naming a principal, anywhere in `events`.
/// An expired wait names none, and a cancel resolves no wait, so neither is
/// a rejection. A `manual` gate takes no plugin's answer, so for one the
/// principal is a person or an API token.
///
/// Any named principal counts, a token that acts for no person included:
/// it is not narrowed to people, because the rule only ever adds a person
/// (no condition overturns a rejection), and a narrower test would let a
/// condition overturn a token's rejection.
pub fn gate_rejection(events: &[EventKind], step: &StepId) -> Option<(String, crate::Timestamp)> {
    events.iter().rev().find_map(|e| match &e.kind {
        EventPayload::GateResolved {
            step: s,
            passed: false,
            by: Some(by),
            ..
        } if s == step => Some((by.clone(), e.at)),
        _ => None,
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

/// The Steps of `steps` that a `skip_when` skipped, with the cascade: first
/// each Step **Skipped by condition** ([`skipped_by_condition`]), then each
/// `Skipped` Step skipped behind one (a need of it is one of these, directly
/// or through other Steps skipped so), each part sorted by id. A Step its
/// `when:` left out of the Run (guarded off) is not listed. The `on:
/// upstream` event and the commit status read it, so a follower that tests
/// for its deploy Step sees it when the gate in front of it was skipped.
pub fn skipped_by_condition_cascade(events: &[EventKind], steps: &[StepRun]) -> Vec<StepId> {
    let carriers = skipped_by_condition(events, steps);
    if carriers.is_empty() {
        return Vec::new();
    }
    let guarded_off = super::guarded_off_steps(events);
    let mut listed: std::collections::HashSet<&StepId> = carriers.iter().collect();
    let mut behind: Vec<StepId> = Vec::new();
    loop {
        let more: Vec<&StepRun> = steps
            .iter()
            .filter(|s| s.status == StepStatus::Skipped)
            .filter(|s| !listed.contains(&s.step) && !guarded_off.contains(&s.step))
            .filter(|s| s.needs.iter().any(|n| listed.contains(n)))
            .collect();
        if more.is_empty() {
            break;
        }
        for s in more {
            listed.insert(&s.step);
            behind.push(s.step.clone());
        }
    }
    let mut out: Vec<StepId> = carriers.iter().cloned().collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    behind.sort_by(|a, b| a.0.cmp(&b.0));
    out.extend(behind);
    out
}

/// Why container Step `step`, whose `skip_when` is `expr`, may not launch:
/// its condition had no value when it was reached (a `config` failure,
/// ADR-0094 §4), or its reach was never decided (no launch path may run a
/// Step with a `skip_when` it did not decide). `None` when it was decided
/// and did not skip it.
pub(crate) fn skip_when_refusal(events: &[EventKind], step: &StepId, expr: &str) -> Option<String> {
    match skip_when_reach(events, step) {
        Some(SkipWhenReach::NotSkipped { error: false, .. })
        | Some(SkipWhenReach::AskedAnyway { .. })
        | Some(SkipWhenReach::AskedAgain { .. }) => None,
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{RunId, Timestamp, EVENT_VERSION};

    fn ev(kind: EventPayload) -> EventKind {
        EventKind {
            version: EVENT_VERSION,
            run: RunId("r".into()),
            kind,
            at: Timestamp(0),
        }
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
