//! Cancelling a Run and its steps: the operator's request, the teardown intents a
//! cancel owes, and the scheduler's own cancel.

use super::gates::cancel_open_gate_attempt;
use super::rerun::in_flight_attempt;
use super::run_status::commit_run_transition;
use super::services::current_service_take;
use super::*;

/// Cancel a run from the API (ADR-0054): drive its non-terminal steps and
/// the run itself to `Cancelled` durably, release its concurrency slot, and
/// leave the driver an attempt-scoped [`CANCEL_ATTEMPT`] per in-flight unit
/// (SIGTERM + grace — the executor's `cancel`) and a [`CANCEL_SERVICES`] for the
/// Run's shared services. Returns `Ok(false)` when the run is unknown or
/// already terminal (nothing to do).
pub async fn cancel_run_request(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<bool, SchedulerError> {
    let Some(current) = db.run_status(run).await? else {
        return Ok(false);
    };
    if current.is_terminal() {
        return Ok(false);
    }
    let now = clock.now().await;
    // Every teardown intent — processed by the driver, which owns the
    // executor — rides IN THE SAME COMMIT as the transition it guards (red
    // team A3), and names exactly what that transition stops (red team
    // R2-E1): each Step's `→ Cancelled` carries the [`CANCEL_ATTEMPT`] of the
    // in-flight Attempt it stamps `Cancelled` ([`cancel_step`]), the Run's
    // `→ Cancelled` the [`CANCEL_SERVICES`] of its shared services. An intent is
    // what gets a cancelled Step's unit torn down (git-bug f22056d), so no
    // Step may go `Cancelled` without its own (review MED1); nor may
    // one exist without its transition (a cancel that then failed must not
    // tear down a live attempt of a Run that was never cancelled).
    //
    // Attribution (ADR-0054): record the operator's cancel request FIRST, so an
    // operator cancel carries the acting principal and is distinguishable in the
    // durable log from the system's concurrency auto-cancel (which drives the
    // internal `Scheduler::cancel_run` and emits no request event).
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunCancelRequested { by, via },
        at: now,
    })
    .await?;
    for step in db.steps_of_run(run).await? {
        cancel_step(db, run, step, now).await?;
    }
    match commit_run_transition(
        db,
        None,
        run,
        current,
        RunStatus::Cancelled,
        now,
        true,
        &[cancel_services_intent(db, run, now).await?],
    )
    .await
    {
        Ok(()) | Err(DbError::Conflict) => {}
        Err(e) => return Err(e.into()),
    }
    if let Some((group, _)) = db.run_concurrency(run).await? {
        db.release_slot(&group, run).await?;
    }
    Ok(true)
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
/// Keyed by the attempt: an attempt is stamped `Cancelled` at most once (its
/// step leaves `Running` with that commit, and a rerun mints a new attempt),
/// so no two cancels share a key — not the several commits of one cancel
/// (red team R2-E2b: one shared key retired by a drain between them made a
/// later step's insert a no-op), not a cancel after a rerun (R2-E1/E3), not
/// a cancel by a binary that never bumped the reopen generation (R2-E8).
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

/// The [`CANCEL_SERVICES`] intent of a Run's `→ Cancelled` commit: tear down its
/// shared services (ADR-0058), which no Attempt names. It names no step
/// unit and the drain touches none.
///
/// It names the newest service Take the cancel stops (`through_take`, git-bug
/// 8335544), the services twin of an attempt-scoped intent: a cancel whose
/// services teardown is still pending when the Run is rerun must not tear
/// down the rerun's fresh Take — the drain spares every later Take while the
/// Run is live again.
///
/// Its key needs no determinism — it rides the Run's status CAS, which one
/// writer wins, so it lands exactly once per cancel — but it must be unique
/// per cancel: a deterministic per-run (or per-generation) key collided with
/// an earlier cancel's dispatched row and silently wrote nothing (red team
/// A1, R2-E8). A per-call random nonce never does.
async fn cancel_services_intent(
    db: &dyn Db,
    run: &RunId,
    now: Timestamp,
) -> Result<OutboxMessage, DbError> {
    let through_take = current_service_take(&db.run_services(run).await?);
    Ok(cancel_services_intent_through(run, through_take, now))
}

fn cancel_services_intent_through(run: &RunId, through_take: i64, now: Timestamp) -> OutboxMessage {
    use std::hash::{BuildHasher, Hasher};
    // `RandomState` is seeded randomly per process and advanced per
    // instance: a dependency-free nonce.
    let mut nonce = std::collections::hash_map::RandomState::new().build_hasher();
    nonce.write_i64(now.0);
    OutboxMessage {
        id: crate::OutboxId(0),
        run: run.clone(),
        kind: CANCEL_SERVICES.to_string(),
        payload: serde_json::json!({ "services": true, "through_take": through_take }),
        idempotency_key: format!("cancel:{}:services:{:016x}", run.0, nonce.finish()),
        at: now,
    }
}

/// Drive one step of a Run being cancelled to `Cancelled`, in ONE commit
/// with its in-flight attempt stamped `Cancelled` and that attempt's
/// [`CANCEL_ATTEMPT`] (git-bug 586187a). A step already terminal is left
/// alone.
///
/// Only a `Running` step has a live Pod / frontier attempt; cancelling tears
/// that Pod down, and the backend then reports the dying Pod `Lost`. Without
/// a recorded terminal outcome that self-inflicted `Lost` would settle onto
/// the attempt row as `failed`/`lost` and render an intentionally-cancelled
/// attempt as a failure. No extra event: the `StepTransitioned`→Cancelled and
/// the Run's `RunTransitioned`→Cancelled record the boundary in the immutable
/// log.
///
/// The CAS also requires the `Running` step still to be on the attempt this
/// read saw ([`AttemptFrontier`], red team R2-E3): status alone is ABA-blind
/// — a step cancelled, rerun and claimed again between the read and the
/// commit is `Running` once more, on a NEW attempt this cancel would leave
/// running, unstamped and owned by nothing.
///
/// A CAS that conflicts is re-read and retried from the step's LIVE status
/// and attempt until the step is terminal (red team A5): a step claimed
/// between the snapshot and the CAS (`Pending`/`Ready` → `Running`) was
/// skipped before, left `Running` inside a `Cancelled` Run — half-cancelled
/// limbo, its Pod alive and owned by nothing. Each
/// competing write moves the step forward toward a terminal sink, so this
/// converges in a couple of passes; the bound only guards a pathological
/// write storm.
async fn cancel_step(
    db: &dyn Db,
    run: &RunId,
    mut step: StepRun,
    now: Timestamp,
) -> Result<(), DbError> {
    for _ in 0..8 {
        if step.status.is_terminal() {
            return Ok(());
        }
        let cancelled = AttemptStamp::Outcome(AttemptOutcome::Cancelled);
        let (frontier, live) = match step.status {
            StepStatus::Running => (
                AttemptFrontier::Is(step.attempts.last().map(|a| &a.id)),
                in_flight_attempt(&step),
            ),
            _ => (AttemptFrontier::Any, None),
        };
        let intent: Vec<OutboxMessage> = live
            .map(|a| cancel_attempt_intent(run, &step.step, &a.id, now))
            .into_iter()
            .collect();
        let transitioned = event(
            run,
            EventPayload::StepTransitioned {
                step: step.step.clone(),
                from: step.status,
                to: StepStatus::Cancelled,
            },
            now,
        );
        match db
            .commit_step_transition(
                run,
                &step.step,
                step.status,
                StepStatus::Cancelled,
                frontier,
                live.map(|a| (&a.id, &cancelled)),
                std::slice::from_ref(&transitioned),
                &intent,
            )
            .await
        {
            Ok(()) => {
                // A gate cancelled mid-wait: its open Attempt is cancelled too.
                return cancel_open_gate_attempt(db, run, &step).await;
            }
            Err(DbError::Conflict) => {
                let live = db.steps_of_run(run).await?;
                match live.into_iter().find(|s| s.step == step.step) {
                    Some(s) => step = s,
                    None => return Ok(()),
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl<'a> Scheduler<'a> {
    /// Cancel every non-terminal step of `run`: ask its in-flight unit to
    /// stop (best-effort — SIGTERM + grace via the backend), then
    /// [`cancel_step`], whose one commit carries the step transition, the
    /// attempt's `Cancelled` stamp and its [`CANCEL_ATTEMPT`], and closes a
    /// gate's open Attempt. The intent re-cancels until the unit is gone, so
    /// an inline cancel that fails is retried there. Shared by every path
    /// that cancels a Run's steps: an operator or concurrency cancel, budget
    /// exhaustion, and dead-lettering (git-bug e25c3b5).
    pub(super) async fn cancel_live_steps(
        &self,
        run: &RunId,
        now: Timestamp,
    ) -> Result<(), SchedulerError> {
        for step in self.db.steps_of_run(run).await? {
            if step.status.is_terminal() {
                continue;
            }
            if let Some(attempt) = in_flight_attempt(&step) {
                if let Some(h) = self.db.attempt_handle(run, &step.step, &attempt.id).await? {
                    let _ = self.executor.cancel(&ExecHandle(h)).await;
                }
            }
            cancel_step(self.db, run, step, now).await?;
        }
        Ok(())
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
    /// concurrency slot. Terminating the underlying Pods (SIGTERM + grace →
    /// kill) is the executor's job on the k8s-live path; the durable terminal
    /// state recorded here is the guarantee the control plane owns.
    ///
    /// `true` when this call moved the run to `Cancelled`; `false` when it
    /// had already ended or a peer moved it first. The teardown runs either
    /// way.
    pub async fn cancel_run(&self, run: &RunId) -> Result<bool, SchedulerError> {
        // The same teardown an operator cancel leaves (review fit-F3), never
        // a supersession: a cancel is not a Superseded attempt (CONTEXT.md).
        // Each step's commit carries the [`CANCEL_ATTEMPT`] of the attempt it
        // stamps, the Run's the [`CANCEL_SERVICES`] of its shared services
        // ([`cancel_run_request`] says why). The best-effort cancel below
        // only ASKS each unit to stop; an intent re-cancels until its unit is
        // GONE (git-bug f22056d) — so an inline cancel that fails is retried
        // there (red team R2-E2b).
        let now = self.clock.now().await;
        self.cancel_live_steps(run, now).await?;
        let mut cancelled = false;
        if let Some(current) = self.db.run_status(run).await? {
            if !current.is_terminal() {
                match commit_run_transition(
                    self.db,
                    self.leader.as_ref(),
                    run,
                    current,
                    RunStatus::Cancelled,
                    now,
                    true,
                    &[cancel_services_intent(self.db, run, now).await?],
                )
                .await
                {
                    Ok(()) => cancelled = true,
                    Err(DbError::Conflict) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        // Tear down shared services (ADR-0058) on cancel too.
        self.teardown_services(run).await?;
        if let Some((group, _)) = self.db.run_concurrency(run).await? {
            self.db.release_slot(&group, run).await?;
        }
        Ok(cancelled)
    }
}
