//! Settling a Run: advancing it once its steps are terminal, holding it to its
//! budget, and dead-lettering it.

use super::cancel::cancel_request_stands;
use super::run_status::commit_run_transition_after;
use super::services::{cancel_services_intent, current_service_take};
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
    ///
    /// The guard is read before the Steps, and the settle commits only while
    /// the Run is still as that read it (git-bug 05a9dc5): a Rerun, Retry or
    /// cancel that commits in between makes the settle lose, and this pass
    /// leaves the Run to the next one.
    pub async fn advance(&self, run: &RunId) -> Result<(), SchedulerError> {
        let Some(guard) = self.db.run_guard(run).await? else {
            return Ok(());
        };
        if guard.status.is_terminal() {
            return Ok(());
        }
        let steps = self.db.steps_of_run(run).await?;
        self.tell_check_lanes(run, &guard, &steps).await?;
        if steps.is_empty() || !steps.iter().all(|s| s.status.is_terminal()) {
            return Ok(());
        }
        // A run fails only if a step actually failed or was cancelled; a Skipped
        // step (a `when:`-guarded-off step or a transitively-skipped descendant,
        // ADR-0033) is not a failure — the run still succeeds. Nor is an
        // allowed failure.
        let failed = steps.iter().any(StepRun::fails_run);
        // Verdict-less failures (ADR-0047): a failed step whose last attempt
        // ended in infra (never/post-start) or Lost — no code verdict exists.
        // An allowed failure is never one: its exit code is a verdict, or its
        // Check lane answers for it.
        let dead: Vec<String> = steps
            .iter()
            .filter(|s| s.status == StepStatus::Failed && s.fails_run())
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
        // Operator diagnostics travel on the event log, in the settle's own
        // commit: journalled before it, a settle that then lost left a
        // `RunDeadLettered` on a Run that went on.
        let journal = if outcome == RunStatus::DeadLettered {
            let now = self.clock.now().await;
            vec![event(
                run,
                EventPayload::RunDeadLettered {
                    reason: dead.join("; "),
                },
                now,
            )]
        } else {
            Vec::new()
        };
        self.settle_run(run, &guard, outcome, journal).await?;
        Ok(())
    }

    /// Write what the forge is told of each Check lane of `run`
    /// ([`check_lane_messages`](crate::check_lane_messages)), from `steps`
    /// read after `guard`. Every pass compares them with what this process
    /// wrote last ([`TickHealth`]) and writes them when they differ, so a lane
    /// that settles, or that a Rerun reopens while the Run goes on, is told by
    /// the next pass whatever crashed before it; a message already written
    /// adds nothing. A Run that has not started is told of when it does.
    async fn tell_check_lanes(
        &self,
        run: &RunId,
        guard: &RunGuard,
        steps: &[StepRun],
    ) -> Result<(), SchedulerError> {
        if guard.status == RunStatus::Pending {
            return Ok(());
        }
        let lanes = crate::check_lanes(steps, guard.status);
        if lanes.is_empty() {
            return Ok(());
        }
        let told = LanesTold {
            generation: guard.generation,
            rearm_seq: guard.rearm_seq,
            verdicts: lanes.iter().map(|l| (l.name.clone(), l.verdict)).collect(),
        };
        if self.health.told_lanes(run, &told) {
            return Ok(());
        }
        let now = self.clock.now().await;
        for msg in crate::check_lane_messages(run, guard, &lanes, now) {
            self.db.enqueue_outbox(&msg).await?;
        }
        // Only now: after a failed write the next pass writes them all again.
        self.health.record_lanes(run, told);
        Ok(())
    }

    /// Settle `run` in `to` against `guard`, with `journal` ahead of its
    /// `RunTransitioned`, as ONE commit that also marks its shared services
    /// torn down and writes their [`CANCEL_SERVICES`] intent. `true` when
    /// this call settled it. Only then are the services' units torn down
    /// (namespace-per-run teardown, at the terminal moment: the run leaves
    /// the active set, so no later tick would) and the concurrency slot
    /// freed, so a queued run can start; a lost settle tears down nothing.
    async fn settle_run(
        &self,
        run: &RunId,
        guard: &RunGuard,
        to: RunStatus,
        journal: Vec<EventKind>,
    ) -> Result<bool, SchedulerError> {
        let now = self.clock.now().await;
        let services = self.db.run_services(run).await?;
        let through = (!services.is_empty()).then(|| current_service_take(&services));
        let intents: Vec<OutboxMessage> = through
            .map(|t| cancel_services_intent(run, t, now))
            .into_iter()
            .collect();
        let settled = won(commit_run_transition_after(
            self.db,
            self.leader.as_ref(),
            run,
            guard,
            to,
            now,
            true,
            &intents,
            journal,
        )
        .await)?;
        if settled {
            self.after_run_ended(run, to, through).await?;
        }
        Ok(settled)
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
    ///
    /// Exhaustion cancels the Steps and fails the Run in ONE commit against
    /// the guard read first (git-bug 05a9dc5): a Rerun that commits in
    /// between opens a new Take, so this reads the Run again and bills that
    /// Take instead of failing the Run over it.
    pub(super) async fn enforce_run_budget(&self, run: &RunId) -> Result<bool, SchedulerError> {
        for _ in 0..REPLAN_LIMIT {
            let Some(guard) = self.db.run_guard(run).await? else {
                return Ok(false);
            };
            if guard.status != RunStatus::Running {
                return Ok(false);
            }
            let Some(budget_secs) = self.run_budget_secs(run).await? else {
                return Ok(false);
            };
            let events = self.db.events(run).await?;
            let now = self.clock.now().await;
            let active_ms = current_take_active_ms(&events, now);
            let budget_ms = budget_secs.saturating_mul(1000);
            if active_ms < budget_ms {
                return Ok(false);
            }
            // Exhausted: cancel the steps and fail the run with diagnostics.
            // Failed — a liveness verdict — not DeadLettered (the operator did
            // nothing wrong; the budget did its job). The verdict and its
            // reason are one commit: appended on its own, a deposed leader's
            // late `RunBudgetExhausted` journalled a second exhaustion next to
            // its successor's.
            let steps = self.db.steps_of_run(run).await?;
            let services = self.db.run_services(run).await?;
            let reason = vec![event(
                run,
                EventPayload::RunBudgetExhausted {
                    active_ms,
                    budget_ms,
                },
                now,
            )];
            if self
                .end_run_with_steps(
                    run,
                    &guard,
                    &steps,
                    Some(&services),
                    RunStatus::Failed,
                    reason,
                    now,
                )
                .await?
            {
                return Ok(true);
            }
        }
        Ok(false)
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
    ///
    /// Everyone who can view the Run reads `reason`: no text of a store, a
    /// forge or the backend, which goes to the server's log.
    ///
    /// The Steps' cancels, the reason and the Run's `→ DeadLettered` are ONE
    /// commit against the guard read first (git-bug 05a9dc5); the
    /// services' units are torn down only after it won.
    pub(super) async fn dead_letter_run(
        &self,
        run: &RunId,
        reason: String,
    ) -> Result<(), SchedulerError> {
        for _ in 0..REPLAN_LIMIT {
            let Some(guard) = self.db.run_guard(run).await? else {
                return Ok(());
            };
            if guard.status.is_terminal() {
                return Ok(());
            }
            let now = self.clock.now().await;
            // Tidying the run's steps is best-effort ON PURPOSE (ADR-0059). A run
            // dead-lettered *because its own reads keep failing* would otherwise be
            // undead-letterable: the very fault being escaped blocks the escape, the
            // bound never fires, and the hot-loop returns. An explicit terminal
            // verdict the operator can see beats a tidy but unreachable one, so a
            // failure here is recorded in the diagnostic and the dead-letter
            // proceeds without the Steps. Leftover non-terminal step rows are
            // harmless — the run is terminal, so nothing launches from them, and
            // fencing keeps any still-live backend unit from mutating durable state
            // (ADR-0021).
            //
            // Shared services (ADR-0058) are NOT steps: the commit marks them torn
            // down and writes their teardown intent, and this is the LAST moment
            // anything will — the run leaves the active set. Left behind, a service
            // Pod runs forever holding its CPU request, and on a small node a few of
            // them saturate it: every later step Pod is then Unschedulable, which the
            // executor reports as `Infra { never_started }`, which dead-letters THAT
            // run — leaking its services in turn. The leak is self-feeding, which is
            // how a demo box wedged with three orphaned Postgres services and every
            // run red. So an unread services list still writes a teardown intent
            // ([`unread_services_intent`]), which the drain retries until it can
            // read them, and the reason says so.
            let mut reason = reason.clone();
            let steps = match self.db.steps_of_run(run).await {
                Ok(steps) => steps,
                Err(e) => {
                    tracing::error!(run = %run.0, error = %e,
                        "the steps of a Run being dead-lettered could not be read");
                    reason.push_str(
                        " (the Steps could not be read, so their rows may stay non-terminal \
                         and their Pods may keep running)",
                    );
                    Vec::new()
                }
            };
            let services = match self.db.run_services(run).await {
                Ok(rows) => Some(rows),
                Err(e) => {
                    tracing::error!(run = %run.0, error = %e,
                        "the shared services of a Run being dead-lettered could not be read");
                    reason.push_str(
                        " (the shared services could not be read; their teardown is retried \
                         until they can be)",
                    );
                    None
                }
            };
            let journal = vec![event(run, EventPayload::RunDeadLettered { reason }, now)];
            if self
                .end_run_with_steps(
                    run,
                    &guard,
                    &steps,
                    services.as_deref(),
                    RunStatus::DeadLettered,
                    journal,
                    now,
                )
                .await?
            {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// The wall time `events` show the run `Running` within its current Take,
/// summed over its `Running` intervals, the open one closed at `now`. Every
/// entry into `Running` opens an interval; the next transition out of it
/// closes it. A `RunRerunRequested` (Take boundary) resets the sum, so only
/// the latest Take's active time is billed.
fn current_take_active_ms(events: &[EventKind], now: Timestamp) -> i64 {
    let mut active_ms: i64 = 0;
    let mut entered_running: Option<i64> = None;
    for e in events {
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
    active_ms
}
