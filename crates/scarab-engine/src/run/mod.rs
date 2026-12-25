//! The rules of a Run over its steps: which step fails it, the verdict of each
//! [Check lane](CheckLane), and the state machine that moves the Run and its
//! steps. The data they read, [`StepRun`] and its parts, is in the crate root.

mod check_lane;
mod state_machine;

pub use check_lane::{
    check_lane_messages, check_lanes, CheckLane, CheckLaneChanged, LaneVerdict, CHECK_LANE_CHANGED,
};

use crate::{StepId, StepRun, StepStatus};

impl StepRun {
    /// Whether the step is an allowed failure (ADR-0088): `Failed`, and
    /// either it counts toward a Check lane other than the default one, or
    /// its latest Attempt failed with an exit code its author allowed. Its
    /// dependents run and the Run does not fail on it.
    pub fn is_allowed_failure(&self) -> bool {
        self.status == StepStatus::Failed && (self.check_lane.is_some() || self.is_allowed_code())
    }

    /// Whether the step failed with an exit code its `allow_failure` names.
    /// Such a failure fails no lane, the step's own included.
    pub fn is_allowed_code(&self) -> bool {
        self.status == StepStatus::Failed && self.attempts.last().is_some_and(|a| a.allowed_failure)
    }

    /// Whether the steps that need this one may start: it `Succeeded`, or
    /// it is an allowed failure.
    pub fn meets_needs(&self) -> bool {
        self.status == StepStatus::Succeeded || self.is_allowed_failure()
    }

    /// Whether this step fails its Run: `Cancelled`, or `Failed` and not
    /// allowed.
    pub fn fails_run(&self) -> bool {
        match self.status {
            StepStatus::Cancelled => true,
            StepStatus::Failed => !self.is_allowed_failure(),
            _ => false,
        }
    }
}

/// The ids of the allowed failures among `steps`, in their order.
pub fn allowed_failures(steps: &[StepRun]) -> Vec<StepId> {
    steps
        .iter()
        .filter(|s| s.is_allowed_failure())
        .map(|s| s.step.clone())
        .collect()
}
