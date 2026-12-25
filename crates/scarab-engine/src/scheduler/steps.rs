//! Settling one step: success, failure and retry, re-arming, skipping a step whose
//! inputs are unchanged, and the step's deadline.

use super::*;

/// A failed attempt's verdict as the scheduler records it: on the attempt
/// row, with its allowed mark, and on `AttemptFinished`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AttemptFailure {
    pub(super) kind: FailureKind,
    /// The executor's human-readable cause (ticket 4cf03d7).
    pub(super) cause: Option<String>,
    /// The process's non-zero exit code, when the backend reported one.
    pub(super) exit_code: Option<i32>,
    /// The step's author allowed this failure; decided once the retry
    /// budget is spent.
    pub(super) allowed: bool,
    /// The step's inputs were not fetched because the Data Depot was
    /// unavailable (GH 298): the step waits for it instead of using an
    /// attempt ([`depot_wait`](crate::scheduler::depot_wait)). `kind` is never-started infra.
    pub(super) depot_unavailable: bool,
}

impl AttemptFailure {
    /// A failure with no exit code, never allowed.
    pub(super) fn new(kind: FailureKind, cause: Option<String>) -> Self {
        AttemptFailure {
            kind,
            cause,
            exit_code: None,
            allowed: false,
            depot_unavailable: false,
        }
    }
}

impl<'a> Scheduler<'a> {
    /// Skip a re-armed step whose inputs are unchanged (ADR-0027): mark it
    /// `Succeeded` (its prior output stays recorded and flows to dependents) and
    /// surface the skip on the event log, minting no attempt. `signature` is
    /// the stored input signature admission compared: the skip lands only
    /// while it is still stored, so a Rerun that named the step since (and
    /// cleared it) makes the skip a `Conflict` and the step runs
    /// (git-bug 05a9dc5). So does any other Rerun or Retry committed since
    /// the count `rearm_seq` was read. A lost skip is benign: the next pass decides again.
    pub(super) async fn skip_unchanged(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
    ) -> Result<(), SchedulerError> {
        // The CAS and its events are one commit (git-bug 586187a): a failure
        // leaves the step re-armed (`Pending`) for the next pass to skip.
        let now = self.clock.now().await;
        let events = [
            EventPayload::StepSkipped {
                step: step.clone(),
                reason: "inputs unchanged".to_string(),
            },
            EventPayload::StepTransitioned {
                step: step.clone(),
                from: StepStatus::Pending,
                to: StepStatus::Succeeded,
            },
        ]
        .map(|kind| event(run, kind, now));
        won(self
            .db
            .skip_unchanged_step(leader, run, step, rearm_seq, signature, &events)
            .await)
        .map(|_| ())
    }

    /// Settle a classified attempt failure per ADR-0047 retry policy:
    ///
    /// - **Never-started infra** — the process never ran, no side effect is
    ///   possible: auto-retry within [`NEVER_STARTED_AUTO_ATTEMPTS`], no author
    ///   assertion needed.
    /// - **Post-start infra / Step / Timeout / Lost** — a side effect may
    ///   exist: retry only when the author configured `retry:` (their
    ///   idempotency assertion). `Lost` explicitly counts against the budget.
    ///
    /// Every retry consumes the attempt budget. A retry re-arms the step to
    /// `Ready`; the next admission claims it and mints a **new Attempt with a
    /// new monotonic fence** — the zombie-fencing mechanism.
    /// `cause` is the executor's human-readable diagnosis when it reported one
    /// (ticket 4cf03d7); it rides the attempt row (`failure_detail`) and the
    /// `AttemptFinished` event, never the retry decision — `kind` alone owns
    /// policy. The exit code is recorded on the attempt, and decides only
    /// whether a spent budget ends in an allowed failure.
    ///
    /// - **Data Depot unavailable** (GH 298) — never-started infra whose
    ///   cause is one service expected back: the step goes back to `Pending`
    ///   with a not-before time and a growing delay, and uses no attempt,
    ///   until it has waited the server's limit since its first such
    ///   failure; the next one then fails it, naming the Depot. Attempts
    ///   deferred this way are not counted against the budget of the others.
    pub(super) async fn settle_failed_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: AttemptFailure,
    ) -> Result<(), SchedulerError> {
        let kind = failure.kind;
        // Stale-/self-inflicted-observation guard — evaluated BEFORE any write so
        // a doomed observation never touches the attempt row. Two conditions
        // disqualify it, and either one skips the write entirely (no attempt-row
        // clobber, no re-arm, no finalize, no event):
        //   * it names an attempt that is no longer the step's frontier — a
        //     redelivered intent for an older generation whose successor already
        //     runs under a higher fence (the original stale-delivery guard), or
        //   * that attempt already carries a terminal-by-intent outcome
        //     (`Superseded` from a rerun, or `Cancelled` from a run cancel): its
        //     still-`Running` step had its Pod SIGTERMed on purpose, which the
        //     backend now reports `Lost`. That `Lost` is self-inflicted and
        //     fenced, not a verdict; recording it would downgrade the terminal
        //     outcome to `failed`/`lost` and render the torn-down attempt as a
        //     failure. (A cancel keeps the same frontier attempt — no successor is
        //     minted — so only the outcome check catches it.)
        let attempts = self.db.attempts_of_step(run, step).await?;
        let is_frontier = attempts.last().map(|a| &a.id) == Some(attempt);
        let torn_down = attempts.iter().find(|a| &a.id == attempt).is_some_and(|a| {
            matches!(
                a.outcome,
                AttemptOutcome::Superseded | AttemptOutcome::Cancelled
            )
        });
        if !is_frontier || torn_down {
            return Ok(());
        }
        let events = self.db.events(run).await?;

        // A failure on an unavailable Data Depot (GH 298): wait for it, or,
        // past the limit, fail naming it. Decided before the attempt row is
        // written, so the row carries the cause the step ends with.
        let mut failure = failure;
        let depot_wait = crate::DepotWait::of_step(&events, step);
        let mut deferral = None;
        if failure.depot_unavailable && self.cfg.depot_outage_wait_ms > 0 {
            let now = self.clock.now().await;
            match depot_wait.next(now, self.cfg.depot_outage_wait_ms) {
                crate::DepotRetry::Defer { not_before } => {
                    failure.cause = Some(format!(
                        "{}; launched again in {}s, without using an attempt",
                        failure.cause.as_deref().unwrap_or(
                            "workspace service (Data Depot) unreachable or failing; the \
                             step's inputs were not fetched (transient)"
                        ),
                        (not_before.0 - now.0) / 1000
                    ));
                    deferral = Some(not_before);
                }
                crate::DepotRetry::GiveUp { waited_ms } => {
                    failure.cause = Some(depot_gave_up(
                        failure.cause.as_deref(),
                        waited_ms,
                        self.cfg.depot_outage_wait_ms,
                    ));
                }
            }
        }

        // Record the classified failure on the (frontier) attempt row (idempotent).
        self.db
            .set_attempt_failure(
                run,
                step,
                attempt,
                kind,
                failure.cause.as_deref(),
                failure.exit_code,
            )
            .await?;

        if let Some(not_before) = deferral {
            return self
                .rearm_step(run, step, attempt, failure, Some(not_before))
                .await;
        }
        if failure.depot_unavailable && self.cfg.depot_outage_wait_ms > 0 {
            // Past the limit: the step fails as never-started infra does
            // once its attempts are spent.
            return self
                .finalize_step(run, step, attempt, StepStatus::Failed, Some(failure))
                .await;
        }

        // The author `retry:` budget is per-Take (ADR-0056): a Rerun opens a new
        // Take and re-arms this step with a fresh attempt, so its retries reset.
        // Count only the CURRENT Take's attempts by replaying the event log in
        // order (clock-independent, mirroring the FE's `deriveTakes`): each
        // `RunRerunRequested` that re-armed this step resets the count, and each of
        // this step's `AttemptStarted` increments it. Without this the budget is
        // billed against the flat cross-Take history, so a step that exhausted its
        // retries in an earlier Take would never retry again after a Rerun. (A
        // `StepRetryRequested` is NOT a Take boundary — manual in-Take retries
        // still consume the budget.)
        let mut used = 0u32;
        for e in &events {
            match &e.kind {
                EventPayload::RunRerunRequested { invalidated, .. }
                    if invalidated.contains(step) =>
                {
                    used = 0;
                }
                EventPayload::AttemptStarted { step: s, .. } if s == step => {
                    used += 1;
                }
                _ => {}
            }
        }
        // Attempts that waited for the Data Depot used no budget (GH 298).
        // Same Take boundary as above: only a Rerun resets either count.
        let used = used.saturating_sub(depot_wait.deferred_in_take());

        let configured = self.step_retry(run, step).await?.map(|r| 1 + r.max);
        let allowed = match kind {
            FailureKind::Infra {
                never_started: true,
            } => configured.unwrap_or(0).max(NEVER_STARTED_AUTO_ATTEMPTS),
            // A permanent config/admission rejection can never succeed on a
            // re-run of the identical spec — fail fast on the first attempt,
            // ignoring any author `retry:` (ADR-0047). Same for inputs gone
            // from every tier (ticket e140121): re-launching the identical
            // spec cannot re-create evicted content; the recovery is a
            // Rerun/Retry, whose planner widens to the producing steps
            // (ADR-0061 s5) — burning 3 attempts first was the bug.
            // A gate verdict is final for its wait; a new wait is a human
            // Retry (gates never route here today — belt and braces).
            FailureKind::Config | FailureKind::MissingInputs | FailureKind::Gate => 1,
            _ => configured.unwrap_or(1),
        };

        if used < allowed {
            self.rearm_step(run, step, attempt, failure, None).await
        } else {
            // ADR-0088: only once the budget is spent, and only the step's
            // own non-zero exit with a code its author listed. A timeout,
            // infra, config or missing-input failure is never allowed.
            let allowed = match (kind, failure.exit_code) {
                (FailureKind::Step, Some(code)) => self
                    .db
                    .step_spec(run, step)
                    .await?
                    .and_then(|s| s.allow_failure)
                    .is_some_and(|a| a.allows(code)),
                _ => false,
            };
            let failure = AttemptFailure { allowed, ..failure };
            self.finalize_step(run, step, attempt, StepStatus::Failed, Some(failure))
                .await
        }
    }

    /// Re-arm a failed step for retry: `Running → Ready`. The next admission
    /// pass claims it and mints a new Attempt — and therefore a new monotonic
    /// fence, so a zombie of the failed attempt presents a stale fence and a
    /// cooperating sink rejects it (ADR-0047). Re-adoption (same fence, no
    /// budget) is the stored-handle path in [`reconcile`](Self::reconcile),
    /// never this one.
    ///
    /// With `not_before` (a wait for the Data Depot, GH 298) the step goes
    /// `Running → Pending` instead, and the [`StepRetryDeferred`] record
    /// lands in the same commit: admission promotes it from that time, so
    /// the claim, which takes any `Ready` step, never sees it early.
    ///
    /// [`StepRetryDeferred`]: crate::StepRetryDeferred
    async fn rearm_step(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: AttemptFailure,
        not_before: Option<Timestamp>,
    ) -> Result<(), SchedulerError> {
        // The CAS and its events are one commit (git-bug 586187a).
        let now = self.clock.now().await;
        let to = match not_before {
            Some(_) => StepStatus::Pending,
            None => StepStatus::Ready,
        };
        let mut kinds = vec![EventPayload::AttemptFinished {
            step: step.clone(),
            attempt: attempt.clone(),
            failure: Some(failure.kind),
            cause: failure.cause,
            exit_code: failure.exit_code,
            allowed_failure: false,
        }];
        if let Some(not_before) = not_before {
            kinds.push(
                crate::StepRetryDeferred {
                    step: step.clone(),
                    attempt: attempt.clone(),
                    not_before,
                }
                .payload(),
            );
        }
        kinds.push(EventPayload::StepTransitioned {
            step: step.clone(),
            from: StepStatus::Running,
            to,
        });
        let events: Vec<EventKind> = kinds.into_iter().map(|k| event(run, k, now)).collect();
        match self
            .db
            .commit_step_transition(
                run,
                step,
                StepStatus::Running,
                to,
                // Only while `attempt` is still the latest (git-bug 7f0744c):
                // a status-only CAS would match a rerun's newer Running
                // attempt and re-arm it on this attempt's stale failure.
                AttemptFrontier::Is(Some(attempt)),
                None,
                None,
                &events,
                &[],
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(DbError::Conflict) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The step's effective deadline in ms (ADR-0047): its authored `timeout:`
    /// (seconds, from the run's stored IR) or the configured global default.
    pub(super) async fn step_timeout_ms(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<i64, SchedulerError> {
        let authored = match self.db.run_ir(run).await? {
            Some(ir) => ir
                .get("steps")
                .and_then(|s| s.as_array())
                .into_iter()
                .flatten()
                .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(step.0.as_str()))
                .and_then(|s| s.get("timeout"))
                .and_then(|t| t.as_u64()),
            None => None,
        };
        Ok(authored
            .map(|secs| (secs as i64).saturating_mul(1000))
            .unwrap_or(self.cfg.default_step_timeout_ms))
    }

    /// The step's authored `retry:` policy, read from the run's stored IR (the
    /// run is self-describing, ADR-0022). Tolerant navigation — an absent IR,
    /// step, or field (or an unknown shape) means no assertion.
    async fn step_retry(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<scarab_pipeline::Retry>, SchedulerError> {
        let Some(ir) = self.db.run_ir(run).await? else {
            return Ok(None);
        };
        Ok(ir
            .get("steps")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(step.0.as_str()))
            .and_then(|s| s.get("retry"))
            .and_then(|r| serde_json::from_value(r.clone()).ok()))
    }

    /// Finalize a step whose execution exited 0: [`finalize_step`](Self::finalize_step)`(Succeeded)`,
    /// with the usual `AttemptFinished` + `StepTransitioned` events in the
    /// same commit (git-bug 586187a) — unless the exit 0 is a stale
    /// observation (see below), which writes nothing.
    pub(super) async fn succeed_step(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<(), SchedulerError> {
        // The same stale-/torn-down-observation guard as
        // `settle_failed_attempt`: an exit 0 observed for an attempt that is
        // no longer the step's frontier (a successor runs under a higher
        // fence) or that carries a terminal-by-intent outcome (`Superseded`,
        // `Cancelled`) is not this step's verdict. It writes nothing and
        // returns `Ok`, so the caller still retires the outbox message. The
        // Db call re-checks "latest attempt" inside its commit (the window
        // between this read and that commit).
        let attempts = self.db.attempts_of_step(run, step).await?;
        let is_frontier = attempts.last().map(|a| &a.id) == Some(attempt);
        let torn_down = attempts.iter().find(|a| &a.id == attempt).is_some_and(|a| {
            matches!(
                a.outcome,
                AttemptOutcome::Superseded | AttemptOutcome::Cancelled
            )
        });
        if !is_frontier || torn_down {
            return Ok(());
        }
        self.finalize_step(run, step, attempt, StepStatus::Succeeded, None)
            .await
    }

    pub(super) async fn finalize_step(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        to: StepStatus,
        failure: Option<AttemptFailure>,
    ) -> Result<(), SchedulerError> {
        // Optimistic guard: if a peer already finalized this step, our UPDATE
        // matches zero rows (Conflict) — we write no duplicate events but still
        // let the caller retire the outbox message. Exactly-once step terminus.
        //
        // The CAS, the attempt's terminal stamp and the events are ONE commit
        // (git-bug 586187a): a crash can no longer leave a terminal step with
        // no journal entry (which no re-drive could ever write — its CAS would
        // conflict). A failure leaves the step `Running` for the re-drive.
        //
        // Stamp the attempt's terminal outcome (ADR-0056 amendment) so it never
        // renders as a green `failed:false` attempt. `Succeeded` here; on the
        // Failed terminus record the classified failure — which also stamps
        // `Failed` — covering the direct-finalize paths (e.g. a launch-time
        // interpolation failure) that never routed through
        // `settle_failed_attempt`. Idempotent when they did.
        // An allowed failure is marked on its attempt by this same
        // stamp, so the Run never sees it `Failed` without its mark.
        let stamp = match (to, &failure) {
            (StepStatus::Succeeded, _) => Some(AttemptStamp::Outcome(AttemptOutcome::Succeeded)),
            (StepStatus::Failed, Some(f)) => Some(AttemptStamp::Failure {
                kind: f.kind,
                detail: f.cause.clone(),
                exit_code: f.exit_code,
                allowed: f.allowed,
            }),
            (StepStatus::Failed, None) => Some(AttemptStamp::Outcome(AttemptOutcome::Failed)),
            _ => None,
        };
        let events = self.finalize_events(run, step, attempt, to, failure).await;
        match self
            .db
            .commit_step_transition(
                run,
                step,
                StepStatus::Running,
                to,
                // The verdict is `attempt`'s, so it may land only while that
                // attempt is still the step's latest (git-bug 7f0744c). The
                // callers read the frontier and then await more I/O; in that
                // window the Run can be cancelled, rerun and the step claimed
                // on a newer attempt, whose `Running` a status-only CAS would
                // match — finalizing the rerun's step on a stale verdict.
                AttemptFrontier::Is(Some(attempt)),
                None,
                stamp.as_ref().map(|s| (attempt, s)),
                &events,
                &[],
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(DbError::Conflict) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// The events of a `Running → to` step finalization: `AttemptFinished`
    /// then `StepTransitioned`, at one instant — written in the same commit
    /// as the transition itself, so only the CAS winner's land.
    async fn finalize_events(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        to: StepStatus,
        failure: Option<AttemptFailure>,
    ) -> Vec<EventKind> {
        let at = self.clock.now().await;
        let (kind, cause, exit_code, allowed_failure) = match failure {
            Some(f) => (Some(f.kind), f.cause, f.exit_code, f.allowed),
            None => (None, None, None, false),
        };
        [
            EventPayload::AttemptFinished {
                step: step.clone(),
                attempt: attempt.clone(),
                failure: kind,
                cause,
                exit_code,
                allowed_failure,
            },
            EventPayload::StepTransitioned {
                step: step.clone(),
                from: StepStatus::Running,
                to,
            },
        ]
        .into_iter()
        .map(|kind| event(run, kind, at))
        .collect()
    }
}

/// The cause a step fails with once it has waited for the Data Depot for
/// `limit_ms` or more (GH 298): what the last attempt saw, how long the
/// step waited, and where to look.
fn depot_gave_up(cause: Option<&str>, waited_ms: i64, limit_ms: i64) -> String {
    let seen = cause.unwrap_or(
        "workspace service (Data Depot) unreachable or failing; the step's inputs were not \
         fetched",
    );
    format!(
        "{seen}. The Data Depot stayed unavailable for {}s since this step's first failure on \
         it, and this server waits {}s (SCARAB_DEPOT_OUTAGE_WAIT_SECS): check the workspace \
         StatefulSet's Pods and their volume",
        waited_ms / 1000,
        limit_ms / 1000
    )
}
