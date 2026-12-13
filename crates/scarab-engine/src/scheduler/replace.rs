//! A newer Run of a `replace-waiting` concurrency group replacing older Runs
//! of it that have not reached their commit point (ADR-0092).

use super::gate_wait::open_gate_attempt;
use super::*;
use crate::ReplacedWhile;

impl<'a> Scheduler<'a> {
    /// Cancel `run` because `by`, a newer Run of its `replace-waiting`
    /// group, was admitted, unless `run` has reached its commit point
    /// (ADR-0092 §2). A Run stored without a commit point is never replaced.
    ///
    /// The commit point is checked on the read the cancel is planned from,
    /// and the cancel commits only while every Step it moves still has the
    /// status and latest Attempt that read saw (§4): a gate released or a
    /// commit-point Step claimed in between makes the commit miss, and the
    /// next plan reads the Run past its commit point and leaves it alone.
    ///
    /// Like [`supersede`](Self::supersede), the Run is marked replaced by
    /// `by`, with where it was stopped, before the commit; the mark is
    /// removed again when this call does not end it.
    pub(super) async fn replace(&self, run: &RunId, by: &RunId) -> Result<(), SchedulerError> {
        let Some(points) = self.db.run_commit_points(run).await? else {
            return Ok(());
        };
        let mut marked = false;
        for _ in 0..REPLAN_LIMIT {
            let Some(guard) = self.db.run_guard(run).await? else {
                break;
            };
            if guard.status.is_terminal() {
                break;
            }
            let steps = self.db.steps_of_run(run).await?;
            let Some(stage) = replaceable_stage(guard.status, &steps, &points) else {
                break;
            };
            if !marked {
                self.db.set_run_superseded_by(run, by).await?;
                marked = true;
            }
            self.db.set_run_replaced_while(run, by, stage).await?;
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
                    stage = stage.as_str(),
                    "replaced by a newer Run of its `replace-waiting` concurrency group"
                );
                return Ok(());
            }
        }
        if marked {
            self.db.clear_run_superseded_by(run, by).await?;
        }
        Ok(())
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
