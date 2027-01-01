//! What a list of pipelines says about their Runs: the newest few of each, and
//! the ones a person started by hand.

use crate::{RunId, RunStatus, Timestamp};

/// One of a pipeline's recent Runs ([`PipelineRecentRuns`]): what a bar for it
/// shows, and no more, so a page of every pipeline reads `runs` only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineRecentRun {
    pub run: RunId,
    pub run_number: Option<i64>,
    pub status: RunStatus,
    pub created_at: Timestamp,
    /// As [`crate::RunSummary::updated_at`].
    pub updated_at: Timestamp,
}

/// The newest Runs of one pipeline of a Project, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineRecentRuns {
    /// The name its Runs are stamped with ([`crate::RunSummary::pipeline`]).
    pub pipeline: String,
    pub runs: Vec<PipelineRecentRun>,
}

/// A Run a person started by hand ([`crate::RunSummary::actor`] of a `manual` Run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandStartedRun {
    pub run: RunId,
    pub pipeline: Option<String>,
    pub git_ref: Option<String>,
    pub created_at: Timestamp,
}
