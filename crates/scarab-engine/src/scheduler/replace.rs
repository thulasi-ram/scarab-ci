//! A newer Run of a `replace-waiting` concurrency group replacing older Runs
//! of it that have not reached their commit point (ADR-0092).

use super::gate_wait::open_gate_attempt;
use super::gates::environment_approval_met;
use super::*;
use crate::ReplacedWhile;

/// What a [`replace`](Scheduler::replace) leaves admission to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReplaceOutcome {
    /// Nothing more about this older Run: it was replaced, or it may not
    /// be (it ended, it has reached its commit point, it has none stored).
    Settled,
    /// The newer Run waits and tries again on a later pass: the older Run
    /// is still being created, or kept changing under each plan.
    Wait,
}

/// How one round of plans ended.
enum Planned {
    Ended,
    /// It had ended when read: a mark on it is left as it is (an earlier
    /// pass of the newer Run may have ended it).
    EndedBefore,
    NotReplaceable,
    Contended,
}

impl<'a> Scheduler<'a> {
    /// Cancel `run` because `by`, a newer Run of its `replace-waiting`
    /// group, was admitted, unless `run` has reached its commit point
    /// (ADR-0092 §2). A Run stored without a commit point is never replaced;
    /// one still being created is waited for (the creation sweep ends one
    /// that never finishes).
    ///
    /// The commit point is checked on the read the cancel is planned from,
    /// and the cancel commits only while every Step it moves still has the
    /// status and latest Attempt that read saw (§4): a gate released or a
    /// commit-point Step claimed in between makes the commit miss, and the
    /// next plan reads the Run past its commit point and leaves it alone.
    ///
    /// Like [`supersede`](Self::supersede), the Run is marked replaced by
    /// `by`, with where it was stopped, before the commit; a mark for `by`
    /// is removed again whenever this call does not end the Run, an error
    /// included, and so is one an earlier call left behind (a crash between
    /// the mark and the commit).
    pub(super) async fn replace(
        &self,
        run: &RunId,
        by: &RunId,
    ) -> Result<ReplaceOutcome, SchedulerError> {
        if self.db.run_creation_unfinished(run).await? {
            return Ok(ReplaceOutcome::Wait);
        }
        let Some(points) = self.db.run_commit_points(run).await? else {
            return Ok(ReplaceOutcome::Settled);
        };
        let planned = self.plan_replace(run, by, &points).await;
        if !matches!(planned, Ok(Planned::Ended | Planned::EndedBefore)) {
            let cleared = self.db.clear_run_superseded_by(run, by).await;
            if planned.is_ok() {
                cleared?;
            }
        }
        Ok(match planned? {
            Planned::Ended | Planned::EndedBefore | Planned::NotReplaceable => {
                ReplaceOutcome::Settled
            }
            Planned::Contended => ReplaceOutcome::Wait,
        })
    }

    async fn plan_replace(
        &self,
        run: &RunId,
        by: &RunId,
        points: &[StepId],
    ) -> Result<Planned, SchedulerError> {
        for _ in 0..REPLAN_LIMIT {
            let Some(guard) = self.db.run_guard(run).await? else {
                return Ok(Planned::NotReplaceable);
            };
            if guard.status.is_terminal() {
                return Ok(Planned::EndedBefore);
            }
            let steps = self.db.steps_of_run(run).await?;
            let Some(stage) = replaceable_stage(guard.status, &steps, points) else {
                return Ok(Planned::NotReplaceable);
            };
            if self.approval_met(run, &steps, points).await? {
                return Ok(Planned::NotReplaceable);
            }
            // A Run with no commit point deployed nothing to be stopped
            // before: it is replaced, but no stage is said.
            let said = (!points.is_empty()).then_some(stage);
            self.db.mark_run_replaced(run, by, said).await?;
            let services = self.db.run_services(run).await?;
            let now = self.clock.now().await;
            if self
                .end_run_with_steps(
                    run,
                    &guard,
                    &steps,
                    Some(&services),
                    RunStatus::Cancelled,
                    Vec::new(),
                    now,
                )
                .await?
            {
                tracing::info!(
                    run = %run.0,
                    by = %by.0,
                    stage = said.map_or("-", ReplacedWhile::as_str),
                    "replaced by a newer Run of its `replace-waiting` concurrency group"
                );
                return Ok(Planned::Ended);
            }
        }
        Ok(Planned::Contended)
    }

    /// Whether a waiting gate among `points` has its approvals met while an
    /// Environment's wait timer holds it (ADR-0092 §2): approved, so past
    /// the commit point, though the gate is not released yet. Read from the
    /// journal only when such a gate waits.
    async fn approval_met(
        &self,
        run: &RunId,
        steps: &[StepRun],
        points: &[StepId],
    ) -> Result<bool, SchedulerError> {
        let waiting: Vec<&StepId> = steps
            .iter()
            .filter(|s| {
                points.contains(&s.step)
                    && s.status == StepStatus::Pending
                    && open_gate_attempt(s).is_some()
            })
            .map(|s| &s.step)
            .collect();
        if waiting.is_empty() {
            return Ok(false);
        }
        let events = self.db.events(run).await?;
        Ok(waiting
            .iter()
            .any(|g| environment_approval_met(&events, g).is_some()))
    }
}

/// Where a Run in `status` with `steps` would be stopped if a newer Run
/// replaced it now, or `None` once it has reached its commit point: one of
/// `points` is a gate that was released, or a Step that has an Attempt or
/// has run (ADR-0092 §2).
pub(super) fn replaceable_stage(
    status: RunStatus,
    steps: &[StepRun],
    points: &[StepId],
) -> Option<ReplacedWhile> {
    let committed = steps
        .iter()
        .filter(|s| points.contains(&s.step))
        .any(|s| match s.gate_kind {
            Some(_) => s.status == StepStatus::Succeeded,
            None => {
                !s.attempts.is_empty()
                    || matches!(
                        s.status,
                        StepStatus::Running | StepStatus::Succeeded | StepStatus::Failed
                    )
            }
        });
    if committed {
        return None;
    }
    if status == RunStatus::Pending {
        return Some(ReplacedWhile::Queued);
    }
    let awaiting_approval = steps.iter().any(|s| {
        s.gate_kind.as_deref() == Some("manual")
            && s.status == StepStatus::Pending
            && open_gate_attempt(s).is_some()
    });
    Some(if awaiting_approval {
        ReplacedWhile::AwaitingApproval
    } else {
        ReplacedWhile::BeforeCommitPoint
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(id: &str, gate: Option<&str>, status: StepStatus, attempts: Vec<Attempt>) -> StepRun {
        StepRun {
            run: RunId("r".into()),
            step: StepId(id.into()),
            status,
            attempts,
            needs: Vec::new(),
            gate_kind: gate.map(str::to_string),
            check_lane: None,
            key: None,
        }
    }

    fn attempt(outcome: AttemptOutcome) -> Attempt {
        Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome,
            exit_code: None,
            allowed_failure: false,
        }
    }

    fn points() -> Vec<StepId> {
        vec![StepId("approve".into()), StepId("apply".into())]
    }

    #[test]
    fn a_queued_run_is_replaced_while_queued() {
        let steps = [
            step("plan", None, StepStatus::Pending, vec![]),
            step("approve", Some("manual"), StepStatus::Pending, vec![]),
            step("apply", None, StepStatus::Pending, vec![]),
        ];
        assert_eq!(
            replaceable_stage(RunStatus::Pending, &steps, &points()),
            Some(ReplacedWhile::Queued)
        );
    }

    #[test]
    fn a_run_at_its_gate_is_replaced_while_awaiting_approval() {
        let steps = [
            step(
                "plan",
                None,
                StepStatus::Succeeded,
                vec![attempt(AttemptOutcome::Succeeded)],
            ),
            step(
                "approve",
                Some("manual"),
                StepStatus::Pending,
                vec![attempt(AttemptOutcome::Running)],
            ),
            step("apply", None, StepStatus::Pending, vec![]),
        ];
        assert_eq!(
            replaceable_stage(RunStatus::Suspended, &steps, &points()),
            Some(ReplacedWhile::AwaitingApproval)
        );
    }

    #[test]
    fn a_run_planning_is_replaced_before_its_commit_point() {
        let steps = [
            step(
                "plan",
                None,
                StepStatus::Running,
                vec![attempt(AttemptOutcome::Running)],
            ),
            step("approve", Some("manual"), StepStatus::Pending, vec![]),
            step("apply", None, StepStatus::Pending, vec![]),
        ];
        assert_eq!(
            replaceable_stage(RunStatus::Running, &steps, &points()),
            Some(ReplacedWhile::BeforeCommitPoint)
        );
    }

    #[test]
    fn a_released_approval_is_the_commit_point() {
        let steps = [
            step(
                "approve",
                Some("manual"),
                StepStatus::Succeeded,
                vec![attempt(AttemptOutcome::Succeeded)],
            ),
            step("apply", None, StepStatus::Ready, vec![]),
        ];
        assert_eq!(
            replaceable_stage(RunStatus::Running, &steps, &points()),
            None
        );
    }

    #[test]
    fn a_claimed_deploy_step_is_the_commit_point() {
        let steps = [step(
            "apply",
            None,
            StepStatus::Running,
            vec![attempt(AttemptOutcome::Running)],
        )];
        assert_eq!(
            replaceable_stage(RunStatus::Running, &steps, &[StepId("apply".into())]),
            None
        );
    }
}
