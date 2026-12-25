//! **Check lanes**: the verdicts of a Run beside its status, each posted to
//! the forge as its own commit status.
//!
//! A step names its lane with `check_lane:`. The lane's verdict is derived
//! from the Run's steps and never stored: a Rerun or a Retry that re-arms a
//! step reopens its lane by that alone. The default lane has no entry here;
//! its verdict is the Run's status.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::{OutboxId, OutboxMessage, RunGuard, RunId, RunStatus, StepId, StepRun, StepStatus};

/// Outbox `kind` for "a Check lane has this verdict": the forge-status
/// drainer posts it. The payload is a [`CheckLaneChanged`].
pub const CHECK_LANE_CHANGED: &str = "check_lane_changed";

/// The verdict of one Check lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneVerdict {
    /// A step of the lane has not finished.
    Pending,
    /// Every step of the lane finished, and none of the other verdicts holds.
    Succeeded,
    /// A step of the lane failed, or did not run because a step before it
    /// failed the Run.
    Failed,
    /// A step of the lane was cancelled, or the Run ended without it.
    Cancelled,
}

impl LaneVerdict {
    /// The word the API, the `on: upstream` event and an outbox key hold.
    pub fn as_str(self) -> &'static str {
        match self {
            LaneVerdict::Pending => "pending",
            LaneVerdict::Succeeded => "succeeded",
            LaneVerdict::Failed => "failed",
            LaneVerdict::Cancelled => "cancelled",
        }
    }
}

/// One Check lane of a Run, as its steps stand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckLane {
    pub name: String,
    pub verdict: LaneVerdict,
    /// The lane's steps that fail it, in the order of the steps given.
    pub failed: Vec<StepId>,
    /// The lane's steps that were skipped because a step before them failed
    /// the Run, in the same order. They fail the lane.
    pub not_run: Vec<StepId>,
    /// The lane's steps that failed with an exit code their `allow_failure`
    /// names. They do not fail the lane.
    pub allowed_failures: Vec<StepId>,
}

/// The Check lanes `steps` name, by name, with each verdict in a Run of
/// status `run`. Empty for a Run whose steps all count toward the default
/// lane.
///
/// A lane whose steps were all skipped by their conditions succeeds, as a
/// Run whose steps were all skipped does.
pub fn check_lanes(steps: &[StepRun], run: RunStatus) -> Vec<CheckLane> {
    let mut lanes: BTreeMap<&str, Vec<&StepRun>> = BTreeMap::new();
    for step in steps {
        if let Some(name) = &step.check_lane {
            lanes.entry(name).or_default().push(step);
        }
    }
    if lanes.is_empty() {
        return Vec::new();
    }
    let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
    lanes
        .into_iter()
        .map(|(name, members)| lane(name, &members, &by_id, run))
        .collect()
}

fn lane(
    name: &str,
    members: &[&StepRun],
    by_id: &HashMap<&StepId, &StepRun>,
    run: RunStatus,
) -> CheckLane {
    let ids = |which: &dyn Fn(&StepRun) -> bool| -> Vec<StepId> {
        members
            .iter()
            .filter(|s| which(s))
            .map(|s| s.step.clone())
            .collect()
    };
    let failed = ids(&|s| s.status == StepStatus::Failed && !s.is_allowed_code());
    let not_run =
        ids(&|s| s.status == StepStatus::Skipped && skipped_behind(s, by_id, StepStatus::Failed));
    let allowed_failures = ids(&StepRun::is_allowed_code);
    let unfinished = members.iter().any(|s| !s.status.is_terminal());
    let cancelled = members.iter().any(|s| {
        s.status == StepStatus::Cancelled
            || (s.status == StepStatus::Skipped && skipped_behind(s, by_id, StepStatus::Cancelled))
    });
    let verdict = if unfinished && !run.is_terminal() {
        LaneVerdict::Pending
    } else if !failed.is_empty() || !not_run.is_empty() {
        LaneVerdict::Failed
    } else if cancelled || unfinished {
        LaneVerdict::Cancelled
    } else {
        LaneVerdict::Succeeded
    };
    CheckLane {
        name: name.to_string(),
        verdict,
        failed,
        not_run,
        allowed_failures,
    }
}

/// Whether `step`, itself skipped, is behind a step that fails the Run with
/// status `by`: one it needs, directly or through other skipped steps.
fn skipped_behind(step: &StepRun, by_id: &HashMap<&StepId, &StepRun>, by: StepStatus) -> bool {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut next: Vec<&StepId> = step.needs.iter().collect();
    while let Some(id) = next.pop() {
        let Some(need) = by_id.get(id) else { continue };
        if need.fails_run() && need.status == by {
            return true;
        }
        if need.status == StepStatus::Skipped && seen.insert(&id.0) {
            next.extend(need.needs.iter());
        }
    }
    false
}

/// The payload of a [`CHECK_LANE_CHANGED`] message: the verdict of `lane` in
/// one round of the Run. A round is a pair of the Run's reopen generation
/// and its intervention count, so a Rerun, a Retry or a cancel starts the
/// next one, and a message of an earlier round is out of date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckLaneChanged {
    pub lane: String,
    pub to: LaneVerdict,
    pub generation: u64,
    pub rearm_seq: u64,
}

impl CheckLaneChanged {
    /// Whether the Run of `guard` is in a later round than this message.
    pub fn is_before(&self, guard: &RunGuard) -> bool {
        (self.generation, self.rearm_seq) < (guard.generation, guard.rearm_seq)
    }
}

/// The messages that tell the forge the verdict of each of `lanes` in the
/// round of `guard`. The caller reads `guard` before the steps the lanes
/// come from: a Rerun committed in between then leaves messages of an
/// earlier round, which are dropped, and never an old verdict under the new
/// round. The key is unique per (round, lane, verdict), so writing them
/// again adds nothing.
pub fn check_lane_messages(
    run: &RunId,
    guard: &RunGuard,
    lanes: &[CheckLane],
    at: crate::Timestamp,
) -> Vec<OutboxMessage> {
    lanes
        .iter()
        .map(|lane| {
            let changed = CheckLaneChanged {
                lane: lane.name.clone(),
                to: lane.verdict,
                generation: guard.generation,
                rearm_seq: guard.rearm_seq,
            };
            OutboxMessage {
                id: OutboxId(0),
                run: run.clone(),
                kind: CHECK_LANE_CHANGED.to_string(),
                idempotency_key: format!(
                    "lane:{}:g{}:i{}:{}:{}",
                    run.0,
                    guard.generation,
                    guard.rearm_seq,
                    lane.name,
                    lane.verdict.as_str()
                ),
                payload: serde_json::json!(changed),
                at,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Attempt, AttemptId, AttemptOutcome, Timestamp};

    fn step(id: &str, lane: Option<&str>, status: StepStatus, needs: &[&str]) -> StepRun {
        let mut s = StepRun::new(RunId("r".into()), StepId(id.into()));
        s.status = status;
        s.check_lane = lane.map(str::to_string);
        s.needs = needs.iter().map(|n| StepId((*n).into())).collect();
        s
    }

    fn allowed_code(mut s: StepRun) -> StepRun {
        s.attempts.push(Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Failed,
            exit_code: Some(1),
            allowed_failure: true,
        });
        s
    }

    fn verdict(steps: &[StepRun], run: RunStatus) -> LaneVerdict {
        let lanes = check_lanes(steps, run);
        assert_eq!(lanes.len(), 1, "{lanes:?}");
        lanes[0].verdict
    }

    const LANE: Option<&str> = Some("advisory");

    #[test]
    fn a_failure_in_a_lane_fails_that_lane_and_not_the_run() {
        use StepStatus::*;
        let steps = [
            step("build", None, Succeeded, &[]),
            step("scan", Some("security"), Failed, &[]),
            step("lint", LANE, Succeeded, &[]),
        ];
        assert!(steps.iter().all(|s| !s.fails_run()));
        assert!(steps[1].meets_needs(), "its dependents run");
        let lanes = check_lanes(&steps, RunStatus::Running);
        let got: Vec<_> = lanes.iter().map(|l| (l.name.as_str(), l.verdict)).collect();
        assert_eq!(
            got,
            [
                ("advisory", LaneVerdict::Succeeded),
                ("security", LaneVerdict::Failed)
            ]
        );
        assert_eq!(lanes[1].failed, [StepId("scan".into())]);
        // A cancelled step fails the Run in any lane.
        assert!(step("scan", LANE, Cancelled, &[]).fails_run());
    }

    #[test]
    fn an_allowed_exit_code_does_not_fail_its_lane() {
        let steps = [allowed_code(step("lint", LANE, StepStatus::Failed, &[]))];
        let lanes = check_lanes(&steps, RunStatus::Succeeded);
        assert_eq!(lanes[0].verdict, LaneVerdict::Succeeded);
        assert_eq!(lanes[0].allowed_failures, [StepId("lint".into())]);
    }

    /// A lane that never ran because the build failed is not green; one its
    /// conditions left out is, as a Run is.
    #[test]
    fn a_skipped_lane_is_judged_by_why_it_was_skipped() {
        use StepStatus::*;
        let behind = |status| {
            [
                step("build", None, status, &[]),
                step("pack", None, Skipped, &["build"]),
                step("scan", LANE, Skipped, &["pack"]),
            ]
        };
        assert_eq!(
            verdict(&behind(Failed), RunStatus::Failed),
            LaneVerdict::Failed
        );
        assert_eq!(
            verdict(&behind(Cancelled), RunStatus::Cancelled),
            LaneVerdict::Cancelled
        );
        assert_eq!(
            verdict(&behind(Succeeded), RunStatus::Succeeded),
            LaneVerdict::Succeeded
        );
    }

    #[test]
    fn a_lane_settles_before_the_run_and_ends_with_it() {
        use StepStatus::*;
        let done = [
            step("deploy", None, Running, &[]),
            step("lint", LANE, Succeeded, &[]),
        ];
        assert_eq!(verdict(&done, RunStatus::Running), LaneVerdict::Succeeded);
        let one_failed = [step("a", LANE, Failed, &[]), step("b", LANE, Running, &[])];
        assert_eq!(
            verdict(&one_failed, RunStatus::Running),
            LaneVerdict::Pending
        );
        assert_eq!(
            verdict(&one_failed, RunStatus::Cancelled),
            LaneVerdict::Failed
        );
        let unfinished = [step("b", LANE, Pending, &[])];
        assert_eq!(
            verdict(&unfinished, RunStatus::DeadLettered),
            LaneVerdict::Cancelled
        );
    }
}
