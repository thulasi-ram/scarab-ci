//! The guarded-off Steps of a Run (ADR 0093), read back from the records
//! of Run creation in its journal. A Rerun, the Run read and the list of
//! Steps a `skip_when` skipped all read them here.

use super::{
    EventKind, EventPayload, GateAskedAgain, SkipWhenAskedAnyway, SkipWhenNotSkipped,
    StepGuardedOff, StepSkippedByCondition,
};
use crate::{StepId, StepStatus};

/// The guarded-off Steps of a Run (ADR 0093): those Run creation skipped
/// for their `when:` (ADR-0033), read from the Run's `events`. The statuses
/// cannot tell: a Step skipped for a need that did not succeed looks the
/// same as one its `when:` skipped. `when:` is never evaluated again.
///
/// Run creation journals a [`StepGuardedOff`](StepGuardedOff) record
/// with each such skip, and every Step one names is guarded off. A Run
/// created before that record existed has none, so the skips are also read
/// by position: Run creation journals only `RunCreated`, notes (`Raw`) and
/// these skips, all before the Run is admitted, so the `Pending → Skipped`
/// transitions of the journal's first stretch made of those events alone
/// are guarded off. That stretch ends at the Run's first `RunTransitioned`,
/// or at any other event (a launch, a failure), whichever comes first. A
/// Step the scheduler skips because a need failed or was cancelled comes
/// after that need's own events, so after that stretch, even in a Run whose
/// admission was not journalled. A `skip_when` decision (ADR-0094) is the
/// scheduler's, never Run creation's, so it ends the stretch too: a Step
/// with no needs Skipped by condition on the first pass journals its
/// [`StepSkippedByCondition`](StepSkippedByCondition) right before
/// its transition, and is never read as guarded off. The result is the
/// union of the two.
pub fn guarded_off_steps(events: &[EventKind]) -> std::collections::HashSet<StepId> {
    let marked = events
        .iter()
        .filter_map(|e| StepGuardedOff::from_payload(&e.kind).map(|m| m.step));
    let decided_at_reach = |kind: &EventPayload| {
        StepSkippedByCondition::from_payload(kind).is_some()
            || SkipWhenNotSkipped::from_payload(kind).is_some()
            || SkipWhenAskedAnyway::from_payload(kind).is_some()
            || GateAskedAgain::from_payload(kind).is_some()
    };
    let by_position = events
        .iter()
        .map_while(|e| match &e.kind {
            EventPayload::StepTransitioned {
                step,
                from: StepStatus::Pending,
                to: StepStatus::Skipped,
            } => Some(Some(step.clone())),
            kind @ EventPayload::Raw(_) if decided_at_reach(kind) => None,
            EventPayload::RunCreated | EventPayload::Raw(_) => Some(None),
            _ => None,
        })
        .flatten();
    marked.chain(by_position).collect()
}
