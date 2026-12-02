//! Settling a Run: advancing it once its steps are terminal, holding it to its
//! budget, and dead-lettering it.

use super::cancel::cancel_request_stands;
use super::run_status::commit_run_transition_after;
use super::*;

impl<'a> Scheduler<'a> {
    /// Settle the run once every step is terminal, mapping the cause to the
    /// ADR-0047 terminal semantics:
    ///
    /// - **`Failed`** — code produced a failing *verdict*: a `Step` failure
    ///   (incl. an exhausted opt-in retry), a `Timeout`, or a cancelled step.
    ///   The developer signal.
    /// - **`Cancelled`** — a step is cancelled and the Run's latest operator
    ///   cancel request still stands (no rerun or retry since): a cancel
    ///   whose own Run commit never landed (git-bug 0962583).
    /// - **`DeadLettered`** — the system could not obtain a verdict: infra
    ///   retries exhausted or a lost execution. The operator signal, with
    ///   diagnostics on the event log.
    pub async fn advance(&self, run: &RunId) -> Result<(), SchedulerError> {
        let steps = self.db.steps_of_run(run).await?;
        if steps.is_empty() || !steps.iter().all(|s| s.status.is_terminal()) {
            return Ok(());
        }
        // A run fails only if a step actually failed or was cancelled; a Skipped
        // step (a `when:`-guarded-off step or a transitively-skipped descendant,
        // ADR-0033) is not a failure — the run still succeeds.
        let failed = steps
            .iter()
            .any(|s| matches!(s.status, StepStatus::Failed | StepStatus::Cancelled));
        // Verdict-less failures (ADR-0047): a failed step whose last attempt
        // ended in infra (never/post-start) or Lost — no code verdict exists.
        let dead: Vec<String> = steps
            .iter()
            .filter(|s| s.status == StepStatus::Failed)
            .filter_map(|s| {
                let last = s.attempts.last()?;
                let failure = last.failure?;
                matches!(failure, FailureKind::Infra { .. } | FailureKind::Lost).then(|| {
                    // Name WHAT happened, not just which policy applied. The
                    // class alone renders as a Rust debug string — `Infra {
                    // never_started: true }` — which tells an operator nothing
                    // they can act on, and it was the entire dead-letter
                    // diagnosis before ADR-0068. The executor's detail (the
                    // Pod's own "0/3 nodes are available: 3 Insufficient cpu")
                    // is already on the attempt; this reads it rather than
                    // making the operator go find it.
                    match last.failure_detail.as_deref() {
                        Some(detail) => format!(
                            "step `{}`: {detail} ({failure:?} — retries exhausted \
                             without a verdict)",
                            s.step.0
                        ),
                        None => format!(
                            "step `{}`: {failure:?} — retries exhausted without a verdict",
                            s.step.0
                        ),
                    }
                })
            })
            .collect();
        let outcome = if !dead.is_empty() {
            RunStatus::DeadLettered
        } else if failed {
            // An operator cancel writes its request first, then each Step,
            // then the Run (`cancel_run_request`). A Cancelled Step under a
            // request no rerun or retry has answered since is that cancel,
            // interrupted before its Run commit: finish it (git-bug 0962583).
            let cancelled = steps.iter().any(|s| s.status == StepStatus::Cancelled);
            if cancelled && cancel_request_stands(&self.db.events(run).await?) {
                RunStatus::Cancelled
            } else {
                RunStatus::Failed
            }
        } else {
            RunStatus::Succeeded
        };
        if let Some(current) = self.db.run_status(run).await? {
            if !current.is_terminal() {
                if outcome == RunStatus::DeadLettered {
                    // Operator diagnostics travel on the event log.
                    let now = self.clock.now().await;
                    self.append(
                        run,
                        EventPayload::RunDeadLettered {
                            reason: dead.join("; "),
                        },
                        now,
                    )
                    .await?;
                }
                self.transition_run(run, current, outcome).await?;
                // Tear down any shared services (ADR-0058) as the run settles —
                // namespace-per-run teardown, at the terminal moment (the run
                // leaves the active set, so no later tick would do it).
                self.teardown_services(run).await?;
                // Free the concurrency slot so a queued run can start.
                if let Some((group, _)) = self.db.run_concurrency(run).await? {
                    self.db.release_slot(&group, run).await?;
                }
            }
        }
        Ok(())
    }

    /// Enforce the run's opt-in active-time `budget:` (ADR-0047). Returns
    /// `true` when the budget is exhausted and the run was failed (admission
    /// must stop). Active time = the wall time the run has spent in `Running`
    /// **within the current Take** (ADR-0056), summed over its `Running`
    /// intervals; there is deliberately **no default**.
    ///
    /// Summing `Running` intervals — rather than the older "wall time since
    /// creation minus gate-suspended intervals" — is what makes the budget an
    /// *active*-time ceiling. The old form billed two spans that are not active
    /// compute: time the run sat `Pending` in the admission queue before it ever
    /// ran, and time it sat `Failed` awaiting a human Rerun. Because
    /// `created_at` never moves, both grew without bound, so any run older than
    /// its budget re-failed on the first tick after a Rerun. Gate-suspended
    /// waits, queue time, and post-failure idle now all fall outside the summed
    /// `Running` intervals, so none of them bill.
    ///
    /// The budget is **per-Take**: a Rerun (`RunRerunRequested`) opens a new
    /// Take, and active time from prior Takes does not carry over. Auto-retries
    /// *within* a Take still accumulate (bounding total active time is the whole
    /// point), but a human Rerun grants a fresh ceiling — otherwise a run that
    /// legitimately spent its budget could never be rerun, recreating the very
    /// "rerun always re-exhausts" failure this ceiling is not meant to cause.
    pub(super) async fn enforce_run_budget(&self, run: &RunId) -> Result<bool, SchedulerError> {
        if self.db.run_status(run).await? != Some(RunStatus::Running) {
            return Ok(false);
        }
        let Some(budget_secs) = self.run_budget_secs(run).await? else {
            return Ok(false);
        };
        let events = self.db.events(run).await?;
        // Sum the `Running` intervals of the current Take. Every entry into
        // `Running` opens an interval; the next transition out of it closes it.
        // A `RunRerunRequested` (Take boundary) resets the accumulator, so
        // only the latest Take's active time is billed. The run is `Running`
        // now, so the final interval is still open — close it at `now`.
        let now = self.clock.now().await;
        let mut active_ms: i64 = 0;
        let mut entered_running: Option<i64> = None;
        for e in &events {
            match &e.kind {
                EventPayload::RunRerunRequested { .. } => {
                    active_ms = 0;
                    entered_running = None;
                }
                EventPayload::RunTransitioned { to, .. } => match to {
                    RunStatus::Running => {
                        if entered_running.is_none() {
                            entered_running = Some(e.at.0);
                        }
                    }
                    _ => {
                        if let Some(start) = entered_running.take() {
                            active_ms += e.at.0 - start;
                        }
                    }
                },
                _ => {}
            }
        }
        if let Some(start) = entered_running.take() {
            active_ms += now.0 - start;
        }
        let budget_ms = budget_secs.saturating_mul(1000);
        if active_ms < budget_ms {
            return Ok(false);
        }

        // Exhausted: tear down in-flight work (best-effort), cancel the steps,
        // and fail the run with diagnostics. Failed — a liveness verdict — not
        // DeadLettered (the operator did nothing wrong; the budget did its job).
        self.cancel_live_steps(run, now).await?;
        // The verdict and its reason are one commit: appended on its own, a
        // deposed leader's late `RunBudgetExhausted` journalled a second
        // exhaustion next to its successor's.
        let reason = vec![event(
            run,
            EventPayload::RunBudgetExhausted {
                active_ms,
                budget_ms,
            },
            now,
        )];
        let Some(guard) = self.db.run_guard(run).await? else {
            return Ok(true);
        };
        match commit_run_transition_after(
            self.db,
            self.leader.as_ref(),
            run,
            &guard,
            RunStatus::Failed,
            now,
            true,
            &[],
            reason,
        )
        .await
        {
            Ok(()) | Err(DbError::Conflict) => {}
            Err(e) => return Err(e.into()),
        }
        if let Some((group, _)) = self.db.run_concurrency(run).await? {
            self.db.release_slot(&group, run).await?;
        }
        Ok(true)
    }

    /// The run's opt-in `budget:` (seconds) from its stored IR, if any.
    async fn run_budget_secs(&self, run: &RunId) -> Result<Option<i64>, SchedulerError> {
        Ok(self
            .db
            .run_ir(run)
            .await?
            .and_then(|ir| ir.get("budget").and_then(|b| b.as_u64()))
            .map(|b| b as i64))
    }

    /// Dead-letter a run outright (ADR-0047, e.g. a poison outbox message):
    /// cancel its non-terminal steps, record diagnostics on the event log, and
    /// transition it to `DeadLettered` — the operator signal.
    pub(super) async fn dead_letter_run(
        &self,
        run: &RunId,
        mut reason: String,
    ) -> Result<(), SchedulerError> {
        let Some(current) = self.db.run_status(run).await? else {
            return Ok(());
        };
        if current.is_terminal() {
            return Ok(());
        }
        // Tidying the run's steps is best-effort ON PURPOSE (ADR-0059). A run
        // dead-lettered *because its own reads keep failing* would otherwise be
        // undead-letterable: the very fault being escaped blocks the escape, the
        // bound never fires, and the hot-loop returns. An explicit terminal
        // verdict the operator can see beats a tidy but unreachable one, so a
        // failure here is recorded in the diagnostic and the dead-letter
        // proceeds. Leftover non-terminal step rows are harmless — the run is
        // terminal, so nothing launches from them, and fencing keeps any
        // still-live backend unit from mutating durable state (ADR-0021).
        let now = self.clock.now().await;
        let cleanup = async {
            self.cancel_live_steps(run, now).await?;
            // Shared services (ADR-0058) are NOT steps, so the loop above never
            // reaches them — and this is the LAST moment anything will: the run
            // is about to go terminal and leave the active set, after which no
            // tick visits it again. Left behind, a service Pod runs forever
            // holding its CPU request, and on a small node a few of them
            // saturate it: every later step Pod is then Unschedulable, which the
            // executor reports as `Infra { never_started }`, which dead-letters
            // THAT run — leaking its services in turn. The leak is self-feeding,
            // which is how a demo box wedged with three orphaned Postgres
            // services and every run red.
            //
            // `settle_run` (the natural terminal) and `cancel_run` both tear
            // down here; this bound was the third path and the only one that
            // did not.
            self.teardown_services(run).await?;
            Ok::<(), SchedulerError>(())
        }
        .await;
        if let Err(e) = cleanup {
            // Best-effort ON PURPOSE (ADR-0059, as for the step rows above): a
            // run dead-lettered *because its own reads keep failing* must still
            // reach a terminal verdict, or the very fault being escaped blocks
            // the escape. A failed teardown is recorded in the diagnostic — the
            // operator signal that a Pod may be orphaned — never a reason to
            // abandon the dead-letter.
            reason.push_str(&format!(
                " (cleanup also failed, step rows may be left non-terminal and \
                 shared-service Pods may be orphaned: {e})"
            ));
        }
        self.append(run, EventPayload::RunDeadLettered { reason }, now)
            .await?;
        self.transition_run(run, current, RunStatus::DeadLettered)
            .await?;
        if let Some((group, _)) = self.db.run_concurrency(run).await? {
            self.db.release_slot(&group, run).await?;
        }
        Ok(())
    }
}
