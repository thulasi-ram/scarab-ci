//! Teardown intents: cancelling the units of cancelled and superseded attempts
//! until they are gone.

use super::*;

/// Ends an abandoned teardown's reason: everyone who can view the Run reads
/// it, and the error can name the cluster's addresses and namespaces.
const ERROR_IN_LOG: &str = "An operator finds the error in the server's log";

/// Log the error the teardown message `msg` is abandoned for.
fn log_teardown_error(msg: &OutboxMessage, error: &dyn std::fmt::Display) {
    tracing::error!(
        run = %msg.run.0,
        outbox_kind = %msg.kind,
        outbox_id = msg.id.0,
        %error,
        "teardown failed at its last try"
    );
}

/// How long after each check of a unit that is still terminating the next one
/// comes, in seconds, at the default outbox window of 30 s: ten checks in five
/// minutes. The first ones are close together, because most units go within
/// seconds of the cancel and the next Run of a concurrency group may wait for
/// it; one comes soon after the 30 s grace a cancel gives a Pod; and the last
/// ones leave a slow node its time before the teardown is abandoned.
const TEARDOWN_CHECK_GAPS_SECS: [i64; MAX_DELIVERY_ATTEMPTS as usize - 1] =
    [3, 4, 8, 20, 20, 45, 60, 70, 70];

/// The gap after check `checks` (counted from 1) of a unit that is still
/// terminating, for an outbox window of `visibility_ms`. Counted in checks and
/// not from the age of the message: a control plane that was down for five
/// minutes still makes every check.
fn teardown_check_gap_ms(checks: u32, visibility_ms: i64) -> i64 {
    let last = TEARDOWN_CHECK_GAPS_SECS.len() - 1;
    let i = (checks.saturating_sub(1) as usize).min(last);
    TEARDOWN_CHECK_GAPS_SECS[i] * 1000 * visibility_ms / 30_000
}

/// What one pass of a teardown message over its units reached (git-bug
/// f22056d; review correctness LOW `cancel_until_gone`). A genuine failure
/// outranks a unit still terminating, which outranks every unit gone.
enum TeardownPass {
    /// Every unit is gone: the message is retired.
    Gone,
    /// Every cancel was delivered, but the unit behind this handle is still
    /// terminating (a k8s Pod in its grace): retried, not a failure.
    StillTerminating(String),
    /// A named attempt has no unit recorded yet, but its launch intent (this
    /// key) is still pending — a unit may be being created right now:
    /// retried, not a failure.
    Launching(String),
    /// A shared service with no handle recorded was torn down by the
    /// handle the backend derives: its launch may still be creating the
    /// unit, or have created it and failed to record it, so the message
    /// stays pending, without counting a failed delivery, until
    /// [`UNRECORDED_HANDLE_WAIT_MS`] after the Run ended (git-bug 7f46a1a).
    Unrecorded,
    /// The shared service behind this handle is stopped, but its address
    /// is kept because a Step of the Run that uses it may still run
    /// (git-bug 4f40f09): retried without counting a failed delivery, up to
    /// [`SERVICE_HOLD_LIMIT_MS`] after the Run ended.
    ServiceHeld(String),
    /// A cancel (or a shared-service teardown) the backend refused.
    Failed(ExecError),
}

impl TeardownPass {
    /// Fold one unit's [`Scheduler::cancel_until_gone`] answer in.
    fn absorb(&mut self, unit: Result<bool, ExecError>, handle: &ExecHandle) {
        match unit {
            Ok(true) => {}
            Ok(false) => {
                if matches!(self, Self::Gone) {
                    *self = Self::StillTerminating(handle.0.clone());
                }
            }
            Err(e) => *self = Self::Failed(e),
        }
    }

    /// Fold in an attempt whose launch (intent `launch`) is still in flight.
    fn launching(&mut self, launch: &str) {
        if matches!(self, Self::Gone) {
            *self = Self::Launching(launch.to_string());
        }
    }

    /// Fold in one shared service's [`Executor::teardown_service`] answer.
    fn service(&mut self, done: Result<bool, ExecError>, handle: &ExecHandle) {
        match done {
            Ok(true) => {}
            Ok(false) => {
                if matches!(self, Self::Gone | Self::Unrecorded) {
                    *self = Self::ServiceHeld(handle.0.clone());
                }
            }
            Err(e) => *self = Self::Failed(e),
        }
    }

    /// Fold in a shared service torn down by its derived handle, none being
    /// recorded.
    fn unrecorded(&mut self) {
        if matches!(self, Self::Gone) {
            *self = Self::Unrecorded;
        }
    }
}

/// The newest Take an ending that could not read its Run's services
/// stopped, from `rows` read BEFORE `guard` and the intervention count its
/// commit left (`ended_rearm_seq`).
///
/// With the count unchanged no intervention has landed since the ending,
/// so no Take in `rows` is newer than it: every Take is the ending's. A
/// Take born after the guard read is newer than all of `rows` and stays
/// out. With the count changed a Rerun may have born the newest Take, so it
/// is left alone; when the intervention was a Retry instead, that newest
/// Take is the ending's own, and the Run's next ending, which reads its
/// services, tears it down.
pub(super) fn unread_ending_through(
    rows: &[crate::RunService],
    guard: Option<RunGuard>,
    ended_rearm_seq: u64,
) -> i64 {
    let newest = super::services::current_service_take(rows);
    match guard {
        Some(g) if g.rearm_seq != ended_rearm_seq => newest - 1,
        _ => newest,
    }
}

impl<'a> Scheduler<'a> {
    /// Drain cancel-teardown intents (ADR-0054): every [`CANCEL_ATTEMPT`]
    /// tears down exactly the attempts it names
    /// ([`drain_attempt_teardowns`](Self::drain_attempt_teardowns)), and
    /// every [`CANCEL_SERVICES`] (and a legacy [`CANCEL_RUN`]) the cancelled
    /// Run's shared services (ADR-0058),
    /// which are not steps and so are reached by no attempt intent and by no
    /// later tick. A message is retired only once everything it names reached
    /// the desired end state; a genuinely failed teardown is retried rather
    /// than silently orphaning the unit (see
    /// [`settle_teardown`](Self::settle_teardown)).
    ///
    /// Nothing here reads "the step's latest attempt" at drain time (red team
    /// R2-E1): a cancel's intent still pending when the Run is rerun would
    /// otherwise tear down the rerun's fresh, live attempt.
    pub async fn reconcile_cancellations(&self) -> Result<(), SchedulerError> {
        self.drain_attempt_teardowns(CANCEL_ATTEMPT).await?;
        // The services intent's own kind first, then `cancel_run`: an older
        // binary's null-payload cancel, or a services row written before
        // CANCEL_SERVICES existed (git-bug aaa559c). One body serves both.
        let mut msgs = self
            .db
            .claim_outbox(
                &self.owner,
                Some(CANCEL_SERVICES),
                self.cfg.outbox_batch,
                self.cfg.outbox_visibility_ms,
            )
            .await?;
        msgs.extend(
            self.db
                .claim_outbox(
                    &self.owner,
                    Some(CANCEL_RUN),
                    self.cfg.outbox_batch,
                    self.cfg.outbox_visibility_ms,
                )
                .await?,
        );
        for msg in msgs {
            // Per-MESSAGE fault isolation (ADR-0059): the body's own `?` sites
            // (the db reads) would otherwise abort the whole tick for every run,
            // and a permanently failing one — a poison row — would stall the
            // fleet on every cycle forever.
            let processed = async {
                let mut outcome = TeardownPass::Gone;
                // Rolling upgrade: a `cancel_run` written by an older binary
                // has a `null` payload and was its cancel's ONLY teardown of
                // step units. Honour it for what that cancel provably stopped
                // — attempts stamped `Cancelled` — never an attempt still
                // `Running` (a rerun's), which is what made the run-scoped
                // drain unsafe. Every Cancelled attempt, not only the latest:
                // a rerun admitted before this drain makes a2 the latest, and
                // the cancelled a1 was then never torn down (git-bug
                // aaa559c). A Cancelled attempt of an earlier cancel costs one
                // idempotent cancel of a unit already gone.
                if msg.payload.is_null() {
                    for step in self.db.steps_of_run(&msg.run).await? {
                        for a in step
                            .attempts
                            .iter()
                            .filter(|a| a.outcome == AttemptOutcome::Cancelled)
                        {
                            if let Some(h) =
                                self.db.attempt_handle(&msg.run, &step.step, &a.id).await?
                            {
                                let h = ExecHandle(h);
                                let gone = self.cancel_until_gone(&h).await;
                                outcome.absorb(gone, &h);
                            }
                        }
                    }
                }
                // Run-scoped shared services (ADR-0058) are NOT steps — they
                // live in `run_services`, not `steps_of_run` — so no attempt
                // intent reaches them. Without this an operator cancel tore
                // down every step Pod and left the run's services running
                // forever: `reconcile_services`' terminal-teardown arm only
                // visits runs in the ACTIVE set, and a cancelled run has
                // already left it, so no later tick would collect them. Every
                // ending of a Run with services (a settle, a cancel, a budget
                // failure, a dead-letter) writes this intent in its own
                // commit, and tries the teardown inline once after it.
                //
                // Deliberately not `teardown_service_units`: it `?`s on an
                // executor error, which would abort the message body and fall
                // through to `abandon_poison_message`, bypassing
                // `settle_teardown` — the accounting that retries a genuinely
                // failed teardown. Folding the error into `outcome` keeps the
                // promise in this function's doc comment.
                //
                // Take-bounded (git-bug 8335544, 9e01721): only the Takes the
                // ending stopped, up to `through_take`, are torn down, whatever
                // their rows say. The ending's commit marked them `TornDown`
                // before their units were gone, so the row status says nothing
                // about the unit. A later Take is a Rerun's own and is never
                // touched. A dead-letter that could not read the services
                // names its ending by `ended_rearm_seq` instead, resolved here
                // against rows read before the guard. A payload with neither
                // (written by an older binary) keeps the old drain: every row
                // not terminal.
                //
                // A unit launched after its row turned terminal names that
                // one unit (`take` and `name`, git-bug 7f46a1a).
                let rows = self.db.run_services(&msg.run).await?;
                let unit = msg
                    .payload
                    .get("take")
                    .and_then(|t| t.as_i64())
                    .zip(msg.payload.get("name").and_then(|n| n.as_str()));
                let through_take = match (
                    msg.payload.get("through_take").and_then(|t| t.as_i64()),
                    msg.payload.get("ended_rearm_seq").and_then(|t| t.as_u64()),
                ) {
                    (Some(t), _) => Some(t),
                    (None, Some(ended)) => {
                        let now = self.db.run_guard(&msg.run).await?;
                        Some(unread_ending_through(&rows, now, ended))
                    }
                    (None, None) => None,
                };
                for svc in rows {
                    let mine = match (unit, through_take) {
                        (Some((take, name)), _) => svc.take == take && svc.name == name,
                        (None, Some(t)) => svc.take <= t,
                        (None, None) => !svc.status.is_terminal(),
                    };
                    if !mine {
                        continue;
                    }
                    if let Some(h) = self.service_unit(&msg.run, &svc) {
                        match self.executor.teardown_service(&h).await {
                            // Kept for a Step that may still reach it: the
                            // message stays pending, and a later pass
                            // removes what is left once that Step is gone.
                            Ok(done) => {
                                // Debug: each pass while the Step runs. The
                                // hold was logged once, where it started.
                                if !done {
                                    tracing::debug!(
                                        run = %msg.run.0,
                                        take = svc.take,
                                        service = %svc.name,
                                        "shared service teardown held: its Service is kept \
                                         while a Step that uses it may still run, and retried"
                                    );
                                }
                                outcome.service(Ok(done), &h);
                                if svc.handle.is_none() {
                                    outcome.unrecorded();
                                }
                            }
                            Err(e) => {
                                // Leave the row as it is so the retried message
                                // re-attempts it.
                                tracing::warn!(
                                    run = %msg.run.0,
                                    take = svc.take,
                                    service = %svc.name,
                                    error = %e,
                                    "shared service teardown failed; retried"
                                );
                                outcome.service(Err(e), &h);
                                continue;
                            }
                        }
                    }
                    if !svc.status.is_terminal() {
                        self.db
                            .set_run_service(
                                None,
                                &msg.run,
                                svc.take,
                                &svc.name,
                                crate::ServiceStatus::TornDown,
                                None,
                            )
                            .await?;
                    }
                }
                self.settle_teardown(&msg, outcome).await
            }
            .await;
            if let Err(e) = processed {
                self.abandon_poison_message(&msg, &e).await?;
            }
        }
        Ok(())
    }

    /// Drain supersede-teardown intents (ADR-0056 amendment): a Rerun re-armed
    /// in-flight descendants, so each superseded attempt's Pod is cancelled
    /// (SIGTERM + grace) to stop it orphaning. Scoped to the named attempts —
    /// the run stays alive and the re-armed steps relaunch under fresh fences.
    pub async fn reconcile_supersessions(&self) -> Result<(), SchedulerError> {
        self.drain_attempt_teardowns(SUPERSEDE_TEARDOWN).await
    }

    /// Drain one kind of attempt-scoped teardown ([`CANCEL_ATTEMPT`],
    /// [`SUPERSEDE_TEARDOWN`]): tear down the unit of each attempt the
    /// payload names — exactly those, never another attempt of the same step
    /// — until every one is gone.
    ///
    /// An attempt with no recorded handle has no unit yet. It is gone only if
    /// its launch can no longer create one: while its `launch:` intent is
    /// still pending a launch may be creating the unit right now (its
    /// still-wanted check passed before the cancel), so the teardown is
    /// retried until the launch settles — after which the handle is recorded
    /// (and torn down here) or the launch was refused. Retired early as
    /// "gone", the teardown ended while that launch went on to create a live
    /// Pod (red team A2, R2-E2b).
    async fn drain_attempt_teardowns(&self, kind: &str) -> Result<(), SchedulerError> {
        let msgs = self
            .db
            .claim_outbox(
                &self.owner,
                Some(kind),
                self.cfg.outbox_batch,
                self.cfg.outbox_visibility_ms,
            )
            .await?;
        for msg in msgs {
            // Per-MESSAGE fault isolation (ADR-0059). A malformed payload is the
            // sharp case: `BadPayload` is permanent, so propagating it aborted
            // every later run's tick on this and every future cycle — one
            // un-deserializable row could wedge the whole fleet indefinitely.
            let processed = async {
                let payload: AttemptTeardown = serde_json::from_value(msg.payload.clone())
                    .map_err(|e| SchedulerError::BadPayload(e.to_string()))?;
                // Tear down every named unit, remembering whether any cancel
                // genuinely failed (an already-gone unit is `Ok`). A later
                // reconcile re-cancels the already-gone ones harmlessly and
                // retries only those still up.
                let mut outcome = TeardownPass::Gone;
                for item in payload.attempts {
                    let step = StepId(item.step);
                    let attempt = AttemptId(item.attempt);
                    match self.db.attempt_handle(&msg.run, &step, &attempt).await? {
                        Some(h) => {
                            let h = ExecHandle(h);
                            let gone = self.cancel_until_gone(&h).await;
                            outcome.absorb(gone, &h);
                        }
                        None => {
                            let launch = launch_key(&msg.run, &step, &attempt);
                            if self.db.outbox_key_pending(&launch).await? {
                                outcome.launching(&launch);
                            }
                        }
                    }
                }
                self.settle_teardown(&msg, outcome).await
            }
            .await;
            if let Err(e) = processed {
                self.abandon_poison_message(&msg, &e).await?;
            }
        }
        Ok(())
    }

    /// Cancel the unit behind `handle` and answer whether it is **gone**
    /// ([`Executor::torn_down`]), so a teardown message is retired only then
    /// (git-bug f22056d). While it is still terminating (`Ok(false)`: a k8s
    /// Pod in its grace) the message stays pending through the same retry
    /// and poison ceiling as a failed cancel: a unit that never goes is
    /// abandoned with a `TeardownAbandoned` diagnostic after
    /// [`MAX_DELIVERY_ATTEMPTS`]. `Err` is a
    /// cancel (or check) the backend genuinely refused.
    async fn cancel_until_gone(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.executor.cancel(handle).await?;
        self.executor.torn_down(handle).await
    }

    /// Count one failed *processing* attempt of a teardown message and, at
    /// [`MAX_DELIVERY_ATTEMPTS`], retire it as poison with a diagnostic on the
    /// run's event log (ADR-0047's ceiling, ADR-0059's isolation).
    ///
    /// Distinct from [`settle_teardown`](Self::settle_teardown), which handles
    /// the *cancel outcome*: this is for errors in the surrounding work (a db
    /// read, an un-deserializable payload). Like `settle_teardown` it never
    /// touches the run's own state — teardown is resource hygiene, and fencing
    /// already keeps durable state correct whether or not a stale Pod dies. The
    /// `?` sites here are deliberate: failing to *record* a failure is
    /// infrastructural, not per-run poison (ADR-0059 decision 2).
    async fn abandon_poison_message(
        &self,
        msg: &OutboxMessage,
        e: &SchedulerError,
    ) -> Result<(), SchedulerError> {
        let failures = self.db.record_outbox_failure(msg.id).await?;
        if failures >= MAX_DELIVERY_ATTEMPTS {
            log_teardown_error(msg, e);
            self.abandon_teardown(
                msg,
                format!(
                    "teardown message could not be processed {MAX_DELIVERY_ATTEMPTS} times \
                     and was abandoned; the backend unit may be orphaned (fencing keeps run \
                     state correct). {ERROR_IN_LOG}"
                ),
            )
            .await?;
        }
        Ok(())
    }

    /// Retire a Pod-teardown outbox message iff the teardown reached its desired
    /// end state, otherwise leave it to be retried — closing the orphan-Pod leak
    /// (git-bug fd6e6d4). Shared by [`reconcile_cancellations`](Self::reconcile_cancellations)
    /// and [`reconcile_supersessions`](Self::reconcile_supersessions).
    ///
    /// `cancel` returns `Ok` both when it tore the Pod down AND when the Pod was
    /// already gone (the k8s adapter folds a `404` into `Ok`; the local backend
    /// `Ok`s an absent process) — either way the goal (no live Pod) is met, so
    /// the message is dispatched. A genuine `Err` (a transient k8s API error /
    /// throttling — the Pod may still be running) must NOT retire the message:
    /// leaving it un-dispatched lets a later reconcile re-serve it once the claim
    /// lease lapses and retry the teardown, rather than discarding the failure
    /// and orphaning the Pod. The retry rides the same delivery-attempt/poison
    /// ceiling as launch intents (ADR-0047): at [`MAX_DELIVERY_ATTEMPTS`] the
    /// message dead-letters (stops redelivering) and a diagnostic lands on the
    /// run's event log, so an unreachable backend can't spin teardown forever.
    /// A unit that is merely still terminating ([`TeardownPass::StillTerminating`])
    /// is retried up to the same ceiling, sooner at first
    /// ([`teardown_check_gap_ms`]), and its diagnostic says so rather than
    /// calling it a failed teardown. Teardown is idempotent, so a redelivery after a partial success re-cancels
    /// the already-gone Pods harmlessly. The run's own state is never touched —
    /// this is pure resource hygiene; fencing already keeps the durable state
    /// correct whether or not the stale Pod dies.
    async fn settle_teardown(
        &self,
        msg: &OutboxMessage,
        outcome: TeardownPass,
    ) -> Result<(), SchedulerError> {
        let mut error = None;
        let terminating = matches!(outcome, TeardownPass::StillTerminating(_));
        let why = match outcome {
            TeardownPass::Gone => {
                self.db.mark_dispatched(msg.id).await?;
                return Ok(());
            }
            // Every cancel was delivered; the unit is just not gone yet. Not
            // a failed teardown, but it rides the same ceiling so that it
            // stays bounded — and if it never goes, the diagnostic says what
            // was actually observed.
            TeardownPass::StillTerminating(handle) => format!(
                "`{handle}` was still terminating after {MAX_DELIVERY_ATTEMPTS} checks — every \
                 cancel was accepted, but the backend never reported the unit gone (a \
                 termination grace longer than the retry window, or an unreachable node); \
                 the teardown is abandoned, so the unit may still be running (fencing keeps run state correct)"
            ),
            // A Step that uses the service may still run: a normal wait,
            // so it counts no failed delivery. The message is redelivered
            // once its claim lapses, until the longest step grace has
            // passed since the Run ended.
            // No handle was recorded: wait a short while for a launch that
            // may still create the unit, tearing it down on each pass, then
            // retire the message. Not a failed delivery.
            TeardownPass::Unrecorded => {
                let now = self.clock.now().await;
                if now.0 - msg.at.0 > UNRECORDED_HANDLE_WAIT_MS {
                    self.db.mark_dispatched(msg.id).await?;
                }
                return Ok(());
            }
            TeardownPass::ServiceHeld(handle) => {
                let now = self.clock.now().await;
                if now.0 - msg.at.0 <= SERVICE_HOLD_LIMIT_MS {
                    return Ok(());
                }
                return self
                    .abandon_teardown(
                        msg,
                        format!(
                            "the shared service `{handle}` was stopped, but its address was kept \
                             for {} s because a Step of the Run that uses it was still running, \
                             longer than any step's termination grace; the teardown is \
                             abandoned, and the step Pod sweep removes the address once no \
                             such Step is left and the Run is past its grace",
                            SERVICE_HOLD_LIMIT_MS / 1000
                        ),
                    )
                    .await;
            }
            TeardownPass::Launching(launch) => format!(
                "`{launch}` was still pending after {MAX_DELIVERY_ATTEMPTS} checks — an attempt \
                 to tear down had no unit recorded while its launch could still create one; \
                 the teardown is abandoned, so a unit that launch creates may run on (fencing keeps run state correct)"
            ),
            TeardownPass::Failed(e) => {
                error = Some(e);
                format!(
                    "Pod teardown failed {MAX_DELIVERY_ATTEMPTS} times and was abandoned; the \
                     backend unit may be orphaned (fencing keeps run state correct). \
                     {ERROR_IN_LOG}"
                )
            }
        };
        let failures = self.db.record_outbox_failure(msg.id).await?;
        if failures >= MAX_DELIVERY_ATTEMPTS {
            if let Some(e) = &error {
                log_teardown_error(msg, e);
            }
            self.abandon_teardown(msg, why).await?;
        } else if terminating {
            // Best-effort: without it the next check comes after the whole
            // window, which is only slower.
            let gap = teardown_check_gap_ms(failures, self.cfg.outbox_visibility_ms);
            let _ = self.db.renew_outbox_claim(msg.id, &self.owner, gap).await;
        }
        Ok(())
    }

    /// Give up on the teardown message `msg`, for the reason `why`. A
    /// service row the Run's ending marked `TornDown` keeps saying so, and
    /// a step's Attempt keeps its outcome, so the `TeardownAbandoned` event
    /// is the only record that the unit may still run: an operator sees it
    /// on the Run's event log (`GET /v1/runs/{id}/events`) and deletes the
    /// unit by hand.
    async fn abandon_teardown(
        &self,
        msg: &OutboxMessage,
        why: String,
    ) -> Result<(), SchedulerError> {
        self.db.dead_letter_outbox(msg.id).await?;
        tracing::warn!(
            run = %msg.run.0,
            outbox_kind = %msg.kind,
            reason = %why,
            "teardown abandoned; the unit may still run"
        );
        let now = self.clock.now().await;
        self.append(
            &msg.run,
            EventPayload::Raw(serde_json::json!({
                "event": "TeardownAbandoned",
                "outbox_kind": msg.kind,
                "outbox_id": msg.id.0,
                "reason": why,
            })),
            now,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_terminating_unit_is_checked_soon_then_less_often_for_five_minutes() {
        let mut at = 0;
        let checks: Vec<i64> = (1..MAX_DELIVERY_ATTEMPTS)
            .map(|n| {
                at += teardown_check_gap_ms(n, 30_000);
                at
            })
            .collect();
        assert!(checks[0] <= 5_000, "{checks:?}");
        assert!(
            checks.iter().any(|at| (30_001..=40_000).contains(at)),
            "one soon after a cancel's 30 s grace: {checks:?}"
        );
        assert_eq!(checks.last(), Some(&300_000), "{checks:?}");
        // It follows the outbox window, down to none.
        assert_eq!(teardown_check_gap_ms(1, 10_000), 1_000);
        assert_eq!(teardown_check_gap_ms(9, 0), 0);
    }
}
