//! What stopped a failed Run at a gate: the gate verdict the runs list, the
//! Run page and the forge check name for a Run a person stopped.
//!
//! A gate whose wait failed is `Failed` like any other step, and so is the
//! Run. Read with its verdict, the failure says more: a person (or an agent
//! acting for one, or an external gate's token) said no, or nobody answered
//! before the gate's `gate.expires_after`. [`gate_stop`] decides it from a
//! Run's failed steps and their failed gate verdicts; the store reads those
//! for a page of Runs in one statement, and [`failed_gate_verdicts`] reads
//! them from one Run's steps and journal.

use serde::{Deserialize, Serialize};

use crate::{DelegationTrail, EventKind, EventPayload, StepId, StepRun, StepStatus};

/// A failed `GateResolved` that closed a failed gate step's latest Attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedGateVerdict {
    pub step: StepId,
    pub reason: Option<String>,
    /// Who decided, as stored: a person's reference, `external:<step>` for
    /// an external gate's token, `plugin:<installation>` for a plugin's own
    /// verdict. `None` for an expiry and for a gate that could not release.
    pub by: Option<String>,
    /// How the decision arrived when a token or a plugin acted for `by`.
    pub via: Option<DelegationTrail>,
    /// The wait outlived its `gate.expires_after`: a `GateExpired` for the
    /// step was journalled with the verdict.
    pub expired: bool,
}

impl FailedGateVerdict {
    /// Someone said no: a person, an agent acting for one, or an external
    /// gate's token. Not a plugin's own verdict, not an expiry, and not a
    /// gate that failed with nobody named (its inputs did not render).
    pub fn is_rejection(&self) -> bool {
        !self.expired
            && self
                .by
                .as_deref()
                .is_some_and(|b| !b.starts_with("plugin:"))
    }
}

/// How a gate stopped a Run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateStopOutcome {
    /// See [`FailedGateVerdict::is_rejection`].
    Rejected,
    /// Nobody answered within the gate's `gate.expires_after`.
    Expired,
}

/// The gate verdict that stopped a failed Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateStop {
    pub verdict: FailedGateVerdict,
    pub outcome: GateStopOutcome,
    /// The first of the Run's failed steps, in the order given, that is
    /// neither a rejected gate nor `verdict.step`. `None` with
    /// [`GateStopOutcome::Rejected`]: every failed step is a rejected gate.
    pub other_failed_step: Option<StepId>,
}

impl GateStop {
    /// Every failed step of the Run is a gate someone rejected: the Run
    /// reads Rejected rather than Failed.
    pub fn rejected_run(&self) -> bool {
        self.outcome == GateStopOutcome::Rejected && self.other_failed_step.is_none()
    }
}

/// What stopped a failed Run at a gate, or `None` when no gate did.
///
/// `failed` is the Run's failed steps that are not allowed failures, in
/// failure order; `verdicts` the failed gate verdicts of those steps. The
/// first rejection wins, else the first expiry. The caller asks only for a
/// `Failed` Run: a dead-lettered or cancelled one has no gate stop.
pub fn gate_stop(failed: &[StepId], verdicts: &[FailedGateVerdict]) -> Option<GateStop> {
    let in_order = || {
        failed
            .iter()
            .filter_map(|s| verdicts.iter().find(|v| &v.step == s))
    };
    let (verdict, outcome) = match in_order().find(|v| v.is_rejection()) {
        Some(v) => (v, GateStopOutcome::Rejected),
        None => (in_order().find(|v| v.expired)?, GateStopOutcome::Expired),
    };
    let rejected = |s: &StepId| verdicts.iter().any(|v| &v.step == s && v.is_rejection());
    let other_failed_step = failed
        .iter()
        .find(|s| **s != verdict.step && !rejected(s))
        .cloned();
    Some(GateStop {
        verdict: verdict.clone(),
        outcome,
        other_failed_step,
    })
}

/// The failed gate verdicts of a Run's failed gate steps, from its steps
/// and journal, in step order: for each `Failed` gate step that is not an
/// allowed failure, its latest `GateResolved` when that verdict failed and
/// closed the step's latest Attempt. A verdict from before a re-arm (a
/// retry or a rerun) does not count.
pub fn failed_gate_verdicts(steps: &[StepRun], events: &[EventKind]) -> Vec<FailedGateVerdict> {
    steps
        .iter()
        .filter(|s| s.status == StepStatus::Failed && s.is_gate() && !s.is_allowed_failure())
        .filter_map(|s| {
            let latest = s.attempts.last()?;
            let (i, e) = events.iter().enumerate().rev().find(|(_, e)| {
                matches!(&e.kind, EventPayload::GateResolved { step, .. } if *step == s.step)
            })?;
            let EventPayload::GateResolved {
                attempt,
                passed: false,
                reason,
                by,
                via,
                ..
            } = &e.kind
            else {
                return None;
            };
            if *attempt != latest.id {
                return None;
            }
            // The engine journals an expiry's GateExpired just before its
            // verdict, at the same time, in the wait the verdict closes: an
            // expiry before the step's latest AttemptStarted belongs to an
            // older wait.
            let opener = events[..i]
                .iter()
                .rposition(|x| matches!(&x.kind, EventPayload::AttemptStarted { step, .. } if *step == s.step))
                .map_or(0, |o| o + 1);
            let expired = by.is_none()
                && events[opener..i].iter().rev().find_map(|x| match &x.kind {
                    EventPayload::GateExpired { step } if *step == s.step => Some(x.at == e.at),
                    _ => None,
                }) == Some(true);
            Some(FailedGateVerdict {
                step: s.step.clone(),
                reason: reason.clone(),
                by: by.clone(),
                via: via.clone(),
                expired,
            })
        })
        .collect()
}

/// [`gate_stop`] for one Run from its steps and journal, the failed steps
/// in failure order: the position of each step's latest transition to
/// `Failed` in the journal, as the stores order a page of Runs. A step with
/// no such event (a Run from before step transitions were journalled) goes
/// last, in step order. The caller asks only for a `Failed` Run.
pub fn gate_stop_of(steps: &[StepRun], events: &[EventKind]) -> Option<GateStop> {
    let failed_at = |step: &StepId| {
        events.iter().rposition(|e| {
            matches!(&e.kind, EventPayload::StepTransitioned { step: s, to: StepStatus::Failed, .. } if s == step)
        })
    };
    let mut failed: Vec<(Option<usize>, StepId)> = steps
        .iter()
        .filter(|s| s.status == StepStatus::Failed && !s.is_allowed_failure())
        .map(|s| (failed_at(&s.step), s.step.clone()))
        .collect();
    failed.sort_by_key(|(pos, _)| pos.map_or(usize::MAX, |p| p));
    let failed: Vec<StepId> = failed.into_iter().map(|(_, s)| s).collect();
    gate_stop(&failed, &failed_gate_verdicts(steps, events))
}

#[cfg(test)]
mod tests;
