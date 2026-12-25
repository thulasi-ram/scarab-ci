//! Cancelling a Run and its steps: the operator's request, the teardown intents a
//! cancel owes, the scheduler's own cancel, and the one commit every Run
//! ending with its Steps cancelled makes.

use super::gate_wait::open_gate_attempt;
use super::rerun::in_flight_attempt;
use super::run_status::run_transition_writes;
use super::services::{cancel_services_intent, current_service_take, unread_services_intent};
use super::*;

/// Cancel a run from the API (ADR-0054): drive its non-terminal steps and
/// the run itself to `Cancelled` durably, release its concurrency slot
/// (unless it keeps it until its step Pods are gone), and leave the driver
/// an attempt-scoped [`CANCEL_ATTEMPT`] per in-flight unit
/// (SIGTERM + grace — the executor's `cancel`) and a [`CANCEL_SERVICES`] for the
/// Run's shared services. Returns `Ok(false)` when the run is unknown or
/// already terminal (nothing to do).
///
/// The request, every Step's `→ Cancelled`, the Run's `→ Cancelled` and
/// every teardown intent are ONE commit ([`RunStore::commit_intervention`],
/// git-bug 05a9dc5), against the Run as this read it: a Rerun or a settle
/// that commits in between makes it plan again on the Run as it is now.
/// Each intent names exactly what its transition stops (red team R2-E1):
/// each Step's `→ Cancelled` carries the [`CANCEL_ATTEMPT`] of the in-flight
/// Attempt it stamps `Cancelled`, the Run's the [`CANCEL_SERVICES`] of its
/// shared services through the newest Take this read saw. No Step goes
/// `Cancelled` without its intent (review MED1), and no intent exists
/// without its transition. The request (ADR-0054 attribution) carries the
/// acting principal and tells an operator cancel apart from the system's
/// concurrency auto-cancel ([`Scheduler::cancel_run`]), which journals none.
///
/// [`RunStore::commit_intervention`]: crate::stores::RunStore::commit_intervention
pub async fn cancel_run_request(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<bool, SchedulerError> {
    for _ in 0..REPLAN_LIMIT {
        let Some(guard) = db.run_guard(run).await? else {
            return Ok(false);
        };
        if guard.status.is_terminal() {
            return Ok(false);
        }
        let now = clock.now().await;
        let steps = db.steps_of_run(run).await?;
        let through = current_service_take(&db.run_services(run).await?);
        let request = EventPayload::RunCancelRequested {
            by: by.clone(),
            via: via.clone(),
        };
        let mut writes = vec![InterventionWrite::Journal(event(run, request, now))];
        writes.extend(steps.iter().flat_map(|s| cancel_step_writes(run, s, now)));
        writes.push(end_run_write(
            run,
            &guard,
            RunStatus::Cancelled,
            now,
            Vec::new(),
            Some(cancel_services_intent(run, through, now)),
        ));
        let intervention = RunIntervention {
            run: run.clone(),
            guard,
            at: now,
            writes,
        };
        if won(db.commit_intervention(None, &intervention).await)? {
            if let Some((group, _)) = db.run_concurrency(run).await? {
                db.release_slot(&group, run).await?;
            }
            return Ok(true);
        }
    }
    Err(SchedulerError::Contended(run.clone()))
}

/// The writes that cancel `step` in a Run being ended, as it was read
/// (git-bug 586187a): its `→ Cancelled` on the Attempt it was read on
/// ([`AttemptFrontier`] at run grain, red team R2-E3: status alone is
/// ABA-blind), its in-flight Attempt stamped `Cancelled` with that
/// Attempt's [`CANCEL_ATTEMPT`], and a gate's open wait closed `Cancelled`,
/// so a gate cancelled while waiting never shows a forever-`running`
/// Attempt. None for a Step already terminal.
///
/// Only a `Running` step has a live Pod; cancelling tears that Pod down, and
/// the backend then reports the dying Pod `Lost`. Without a recorded
/// terminal outcome that self-inflicted `Lost` would settle onto the attempt
/// row as `failed`/`lost` and render an intentionally-cancelled attempt as a
/// failure. No extra event: the `StepTransitioned`→Cancelled and the Run's
/// `RunTransitioned` record the boundary in the immutable log.
fn cancel_step_writes(run: &RunId, step: &StepRun, now: Timestamp) -> Vec<InterventionWrite> {
    if step.status.is_terminal() {
        return Vec::new();
    }
    let live = in_flight_attempt(step).filter(|_| step.status == StepStatus::Running);
    let change = StepChange {
        step: step.step.clone(),
        from: step.status,
        to: StepStatus::Cancelled,
        frontier: step.attempts.last().map(|a| a.id.clone()),
        stamp: live.map(|a| {
            (
                a.id.clone(),
                AttemptStamp::Outcome(AttemptOutcome::Cancelled),
            )
        }),
        events: vec![event(
            run,
            EventPayload::StepTransitioned {
                step: step.step.clone(),
                from: step.status,
                to: StepStatus::Cancelled,
            },
            now,
        )],
        outbox: live
            .map(|a| cancel_attempt_intent(run, &step.step, &a.id, now))
            .into_iter()
            .collect(),
    };
    let mut writes = vec![InterventionWrite::Step(change)];
    if let Some(wait) = open_gate_attempt(step).filter(|_| step.status == StepStatus::Pending) {
        writes.push(InterventionWrite::CloseWait {
            step: step.step.clone(),
            attempt: wait.id.clone(),
            outcome: AttemptOutcome::Cancelled,
            event: None,
        });
    }
    writes
}

/// The Run's own write in an intervention that ends it: `guard.status →
/// to`, with `journal` ahead of its `RunTransitioned`, the status post, and
/// `services`, the [`CANCEL_SERVICES`] of its shared services.
fn end_run_write(
    run: &RunId,
    guard: &RunGuard,
    to: RunStatus,
    now: Timestamp,
    journal: Vec<EventKind>,
    services: Option<OutboxMessage>,
) -> InterventionWrite {
    let intents: Vec<OutboxMessage> = services.into_iter().collect();
    let (events, outbox) = run_transition_writes(run, guard, to, now, true, &intents, journal);
    InterventionWrite::Run { to, events, outbox }
}

/// Whether the Run's latest operator cancel request still stands: no rerun
/// or retry was requested after it (git-bug 0962583).
pub(super) fn cancel_request_stands(events: &[EventKind]) -> bool {
    let mut stands = false;
    for e in events {
        match &e.kind {
            EventPayload::RunCancelRequested { .. } => stands = true,
            EventPayload::RunRerunRequested { .. } | EventPayload::StepRetryRequested { .. } => {
                stands = false
            }
            _ => {}
        }
    }
    stands
}

/// The [`CANCEL_ATTEMPT`] intent for one attempt of `step` whose unit must
/// go: the driver tears down exactly that attempt's unit, until it is gone.
///
/// Keyed by the attempt: an attempt is stopped at most once, by a cancel or by
/// [`stop_attempt`](Scheduler::stop_attempt) (its step then leaves `Running`,
/// and a rerun mints a new attempt), so no two cancels share a key — not the
/// several commits of one cancel (red team R2-E2b: one shared key retired by a
/// drain between them made a later step's insert a no-op), not a cancel after
/// a rerun (R2-E1/E3), not a cancel by a binary that never bumped the reopen
/// generation (R2-E8).
pub(super) fn cancel_attempt_intent(
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    now: Timestamp,
) -> OutboxMessage {
    OutboxMessage {
        id: crate::OutboxId(0),
        run: run.clone(),
        kind: CANCEL_ATTEMPT.to_string(),
        payload: serde_json::to_value(AttemptTeardown {
            attempts: vec![TeardownAttempt {
                step: step.0.clone(),
                attempt: attempt.0.clone(),
            }],
        })
        .unwrap_or(serde_json::Value::Null),
        idempotency_key: format!("cancel:{}:{}/{}", run.0, step.0, attempt.0),
        at: now,
    }
}

impl<'a> Scheduler<'a> {
    /// End `run` in `to` with every one of `steps` that is not terminal
    /// cancelled, as ONE commit against `guard`, the Run as the caller read
    /// it before deciding (git-bug 05a9dc5): `journal` (the reason) rides the
    /// Run's `→ to`, and the commit marks the Run's services torn down. `true`
    /// when this call ended the Run; `false` when the Run changed since
    /// `guard` was read, nothing written, and the caller decides again.
    ///
    /// Only after a win does it ask each cancelled unit to stop and tear
    /// down the services ([`after_run_ended`](Self::after_run_ended)); the
    /// intents in the commit retry both until each unit is gone. Shared by
    /// every path that ends a Run with its Steps: the concurrency cancel,
    /// budget exhaustion and dead-lettering (git-bug e25c3b5).
    ///
    /// `services` is the Run's shared services read after `guard`, or
    /// `None` when a dead-letter could not read them: its intent then names
    /// the ending by the Run's intervention count
    /// ([`unread_services_intent`]), nothing is torn down inline, and the
    /// drain retries until it can read them.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn end_run_with_steps(
        &self,
        run: &RunId,
        guard: &RunGuard,
        steps: &[StepRun],
        services: Option<&[crate::RunService]>,
        to: RunStatus,
        journal: Vec<EventKind>,
        now: Timestamp,
    ) -> Result<bool, SchedulerError> {
        // A cancel always writes its services intent, as it always has; an
        // ending of a Run with no services writes none.
        let through = services
            .filter(|rows| to == RunStatus::Cancelled || !rows.is_empty())
            .map(current_service_take);
        let intent = match services {
            Some(_) => through.map(|t| cancel_services_intent(run, t, now)),
            None => Some(unread_services_intent(run, guard.rearm_seq + 1, now)),
        };
        let mut writes: Vec<InterventionWrite> = steps
            .iter()
            .flat_map(|s| cancel_step_writes(run, s, now))
            .collect();
        writes.push(end_run_write(run, guard, to, now, journal, intent));
        let intervention = RunIntervention {
            run: run.clone(),
            guard: *guard,
            at: now,
            writes,
        };
        if !won(self
            .db
            .commit_intervention(self.leader.as_ref(), &intervention)
            .await)?
        {
            return Ok(false);
        }
        for step in steps.iter().filter(|s| s.status == StepStatus::Running) {
            if let Some(attempt) = in_flight_attempt(step) {
                if let Ok(Some(h)) = self.db.attempt_handle(run, &step.step, &attempt.id).await {
                    self.stop_unit(&ExecHandle(h)).await;
                }
            }
        }
        self.after_run_ended(run, to, through).await?;
        Ok(true)
    }

    /// Stop the unit of an Attempt the scheduler is about to settle, although
    /// the unit may still run. The teardown is written first, so a Run that
    /// ends with this Attempt has one pending from the moment it ends: that
    /// is what keeps its concurrency slot until the unit is gone, and what
    /// tries the stop again when this one fails. Written again after a crash
    /// it adds nothing, since its key names the Attempt.
    pub(super) async fn stop_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &ExecHandle,
    ) -> Result<(), SchedulerError> {
        let now = self.clock.now().await;
        self.db
            .enqueue_outbox(&cancel_attempt_intent(run, step, attempt, now))
            .await?;
        self.stop_unit(handle).await;
        Ok(())
    }

    /// Ask the backend to stop a unit whose Attempt has ended or is about to.
    /// An error is logged and changes nothing: a teardown or the sweep of the
    /// Run's Pods removes the unit later.
    pub(super) async fn stop_unit(&self, handle: &ExecHandle) {
        if let Err(e) = self.executor.cancel(handle).await {
            tracing::warn!(unit = %handle.0, error = %e, "a step's unit could not be stopped");
        }
    }

    /// Cancel `run` because `by` started (newest-wins, or a
    /// `cancel-in-progress` group), marking it superseded by `by` first. When
    /// this cancel does not end `run` — it had ended, or a person cancelled
    /// it first — the mark is removed again, so the runs list never names a
    /// replacing Run for a run that was not replaced.
    pub(super) async fn supersede(&self, run: &RunId, by: &RunId) -> Result<(), SchedulerError> {
        self.db.set_run_superseded_by(run, by).await?;
        if !self.cancel_run(run).await? {
            self.db.clear_run_superseded_by(run, by).await?;
        }
        Ok(())
    }

    /// Cancel a run: drive its non-terminal steps and the run itself to
    /// `Cancelled` durably (no half-cancelled limbo, ADR-0020) and release its
    /// concurrency slot, unless it keeps it until its step Pods are gone.
    /// Terminating the underlying Pods (SIGTERM + grace →
    /// kill) is the executor's job on the k8s-live path; the durable terminal
    /// state recorded here is the guarantee the control plane owns.
    ///
    /// The same commit an operator cancel makes (review fit-F3), without
    /// its request event, and never a supersession: a cancel is not a
    /// Superseded attempt (CONTEXT.md). `true` when this call moved the run
    /// to `Cancelled`; `false` when it had already ended, or kept changing
    /// under each plan. Nothing is torn down unless this call ended it.
    pub async fn cancel_run(&self, run: &RunId) -> Result<bool, SchedulerError> {
        for _ in 0..REPLAN_LIMIT {
            let Some(guard) = self.db.run_guard(run).await? else {
                break;
            };
            if guard.status.is_terminal() {
                break;
            }
            let now = self.clock.now().await;
            let steps = self.db.steps_of_run(run).await?;
            let services = self.db.run_services(run).await?;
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
                return Ok(true);
            }
        }
        // Another writer may have ended the run. `release_slot` frees the
        // slot only of an ended run whose step Pods no longer keep it.
        if let Some((group, _)) = self.db.run_concurrency(run).await? {
            self.db.release_slot(&group, run).await?;
        }
        Ok(false)
    }
}
