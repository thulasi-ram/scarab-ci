//! The Check lanes of a Run, as the Run's page shows them.

use serde::Serialize;
use utoipa::ToSchema;

use scarab_engine::{LaneVerdict, RunStatus, StepRun};

/// A Check lane of the Run beside the default one, whose verdict is the
/// Run's `status`. The forge shows it as the commit status
/// `scarab/<pipeline>/<name>`.
#[derive(Debug, Serialize, ToSchema)]
pub struct CheckLaneDto {
    pub name: String,
    pub verdict: CheckLaneVerdict,
    /// The ids of the lane's steps that failed it. Omitted when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// The ids of the lane's steps that did not run because a step before
    /// them failed the Run. They fail the lane too. Omitted when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_run: Vec<String>,
}

/// The verdict of a Check lane: `pending` until each of its steps finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckLaneVerdict {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
}

impl From<LaneVerdict> for CheckLaneVerdict {
    fn from(v: LaneVerdict) -> Self {
        match v {
            LaneVerdict::Pending => Self::Pending,
            LaneVerdict::Succeeded => Self::Succeeded,
            LaneVerdict::Failed => Self::Failed,
            LaneVerdict::Cancelled => Self::Cancelled,
        }
    }
}

pub(super) fn check_lane_dtos(steps: &[StepRun], run: RunStatus) -> Vec<CheckLaneDto> {
    let ids = |steps: Vec<scarab_engine::StepId>| -> Vec<String> {
        steps.into_iter().map(|s| s.0).collect()
    };
    scarab_engine::check_lanes(steps, run)
        .into_iter()
        .map(|lane| CheckLaneDto {
            verdict: lane.verdict.into(),
            failed: ids(lane.failed),
            not_run: ids(lane.not_run),
            name: lane.name,
        })
        .collect()
}
