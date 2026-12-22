//! The recorded state the checker judges: [`gather()`](super::gather()) reads it,
//! [`evaluate()`](super::evaluate()) is a pure function of it.

use std::collections::{BTreeSet, HashSet};

use crate::fault::Fault;
use crate::pods::PodRecord;
use crate::rows::{AttemptRow, EventRow, LiveObject, PackRow, RunRow, SnapshotCheck, StepRow};
use crate::scenario::Kind;

#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub runs: Vec<RunRow>,
    pub events: Vec<EventRow>,
    pub attempts: Vec<AttemptRow>,
    pub steps: Vec<StepRow>,
    pub snapshots: Vec<SnapshotCheck>,
    pub packs: Vec<PackRow>,
    /// The files the scenario's Runs took for their file inputs
    /// (`run_file_inputs`): each a Run-level fence and tree root, checked
    /// by I4 and I10 as an Attempt's are.
    pub run_files: Vec<RunFileRow>,
    /// Fences with a `depot_drain_records` row.
    pub recorded_fences: HashSet<String>,
    pub pod_records: Vec<PodRecord>,
    pub live: Vec<LiveObject>,
    /// Pod names that still exist (any run), for the per-Pod Secret check.
    pub live_pod_names: HashSet<String>,
    pub quiesce_deadline_ms: i64,
    pub now_ms: i64,
    /// The scenario's kind; `gather` always sets it. `None` evaluates the
    /// invariants alone, with no "exercised" check (the unit tests of one
    /// invariant).
    pub kind: Option<Kind>,
    /// The faults as fired (scenario.json).
    pub faults: Vec<Fault>,
    /// How many Runs the workload submits (`workload.runs`).
    pub expected_runs: usize,
    /// Distinct `outbox.claimed_by` of the scenario's launch intents: the
    /// replicas that drove a step to its end (`two-replicas`).
    pub launch_claimers: BTreeSet<String>,
    /// `release-log.txt` (`nemesis::RELEASE_LOG`): the server and Depot log
    /// lines that name a scenario Pod, each prefixed with its Pod. `None`
    /// when the file was not written. D1 reads it.
    pub release_log: Option<String>,
    /// `depot-authz.json`: the Depot's blob authorization counters over the
    /// scenario (`crate::probes::depot_authz`). B1 reads it; `None` when the file was
    /// not written.
    pub depot_authz: Option<crate::probes::depot_authz::Record>,
    /// The Cache probe as recorded (scenario.json). C1 reads it; `None`
    /// skips C1.
    pub cache: Option<crate::probes::cache::CacheProbe>,
    /// `kill-tailer`: the stored logs of the scenario's Runs
    /// (`crate::probes::logs`). LG1 to LG3 read it; `None` skips them.
    pub logs: Option<crate::probes::logs::LogFacts>,
}

/// One `run_file_inputs` row: the tree root a Run's creation drained a file
/// input to, under the fence `(run, run_file_fence_step(param, path), "")`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFileRow {
    pub run: String,
    pub param: String,
    pub path: String,
    pub root: String,
}

impl RunFileRow {
    /// The fence's step: `param:<param>@<path>`.
    pub fn fence_step(&self) -> String {
        scarab_workspace_client::run_file_fence_step(&self.param, &self.path)
    }
}
