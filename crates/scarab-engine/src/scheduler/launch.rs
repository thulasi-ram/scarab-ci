//! Launch intents: draining the outbox, launching each claimed attempt through the
//! executor, polling it, and recording what it reached.

use super::cancel::cancel_attempt_intent;
use super::steps::AttemptFailure;
use super::*;

/// When a launch intent's next poll is due, after
/// [`process_launch_intent`](Scheduler::process_launch_intent).
enum NextPoll {
    /// When this replica's claim lapses (the outbox visibility window), or
    /// never: the intent was dispatched.
    AfterWindow,
    /// After `settling_repoll_ms`: the unit's process exited and its verdict
    /// is seconds away ([`ExecState::Settling`]).
    Soon,
}

/// What everyone who can view the Run reads of an error that stopped a launch
/// intent. A [`Refused`](ExecError::Refused) or [`Held`](ExecError::Held)
/// launch was given its reason for them; any other error is a store's, a
/// forge's or the backend's text, which can name addresses, namespaces and
/// accounts, so it goes to the server's log only.
fn shown_words(e: &SchedulerError) -> String {
    match e {
        SchedulerError::Launch(e @ (ExecError::Refused(_) | ExecError::Held(_))) => e.to_string(),
        SchedulerError::Launch(ExecError::Unavailable) => {
            "Scarab could not reach the backend that runs steps".to_string()
        }
        SchedulerError::Launch(_) => "Scarab could not start the step".to_string(),
        SchedulerError::Exec(_) => "Scarab could not follow the started step".to_string(),
        SchedulerError::Db(_) => "Scarab could not read or write the Run's state".to_string(),
        _ => "Scarab could not process the step's launch".to_string(),
    }
}

/// The Attempt a launch intent launches.
fn launch_target(msg: &OutboxMessage) -> Result<(RunId, StepId, AttemptId), SchedulerError> {
    let intent: LaunchIntent = serde_json::from_value(msg.payload.clone())
        .map_err(|e| SchedulerError::BadPayload(e.to_string()))?;
    Ok((
        RunId(intent.run),
        StepId(intent.step),
        AttemptId(intent.attempt),
    ))
}

impl<'a> Scheduler<'a> {
    /// Drain launch intents: launch (or adopt), poll, and settle any step whose
    /// execution reached a terminal state — retrying per ADR-0047 policy.
    pub async fn reconcile(&self) -> Result<(), SchedulerError> {
        // Attempt wakes (GH 287): the units an executor saw change since the
        // last reconcile get this replica's own claims on their intents
        // freed now, so the claim below polls them without waiting out the
        // window. Only here, at the start: this task drives none of its
        // claims at this point (see `AttemptWakes`). Best-effort; a failed
        // expedite leaves the claims to lapse, as without wakes.
        let woken = self
            .wakes
            .take(self.clock.now().await.0, self.cfg.outbox_visibility_ms);
        if !woken.is_empty() {
            let _ = self
                .db
                .expedite_outbox_claims(&self.owner, LAUNCH_STEP, &woken)
                .await;
        }
        let msgs = self
            .db
            .claim_outbox(
                &self.owner,
                Some(LAUNCH_STEP),
                self.cfg.outbox_batch,
                self.cfg.outbox_visibility_ms,
            )
            .await?;
        for msg in msgs {
            // One driver per launch intent (git-bug 068cc0b): the work runs
            // only while this replica holds the message's claim, and the claim
            // is renewed while it runs. A lost claim means another replica
            // drives the intent now; this one stops and counts nothing.
            let Some(outcome) = self
                .while_claimed(&msg, self.process_launch_intent(&msg))
                .await?
            else {
                continue;
            };
            // The unit's process exited and its verdict is seconds away (GH
            // 287): shorten this replica's own claim, now that it is no longer
            // driving the intent, so a later reconcile polls it again soon
            // rather than after the whole window. Best-effort: a failed
            // renewal leaves the window, which is only slower.
            if outcome.is_ok() {
                // A good delivery ends a failure streak (best-effort: a
                // stale count only delays wakes and moves the poison bound).
                let _ = self.db.clear_outbox_failures(msg.id).await;
            }
            if let Ok(NextPoll::Soon) = outcome {
                if self.cfg.outbox_visibility_ms > 0 {
                    let _ = self
                        .db
                        .renew_outbox_claim(msg.id, &self.owner, self.cfg.settling_repoll_ms)
                        .await;
                }
            }
            // Fault isolation + poison handling (ADR-0047): one failing
            // message must neither stall the batch behind it nor redeliver
            // forever. A processing error counts one failed delivery; at
            // MAX_DELIVERY_ATTEMPTS the message is dead-lettered (never
            // claimed again) and its run transitions to DeadLettered with
            // diagnostics — the operator signal.
            if let Err(e) = outcome {
                let failures = self.db.record_outbox_failure(msg.id).await?;
                let target = launch_target(&msg).ok();
                tracing::warn!(
                    run = %msg.run.0,
                    step = target.as_ref().map(|(_, step, _)| step.0.as_str()),
                    attempt = target.as_ref().map(|(_, _, attempt)| attempt.0.as_str()),
                    outbox_id = msg.id.0,
                    failures,
                    error = %e,
                    "launching or following a step failed"
                );
                if let SchedulerError::Launch(launch) = &e {
                    if let ExecError::Held(hold) = launch {
                        self.settle_held_launch(&msg, hold, failures).await?;
                        continue;
                    }
                    // Any other launch error shows on the Step while it is
                    // tried again too. Best-effort: it is a diagnosis.
                    let waiting = (failures < MAX_DELIVERY_ATTEMPTS).then(|| {
                        let words = format!("{}. Scarab tries again", shown_words(&e));
                        crate::InfraCondition::new("LaunchFailed", Some(words))
                    });
                    let shown = async {
                        let (run, step, attempt) = launch_target(&msg)?;
                        self.show_launch_hold(&run, &step, &attempt, waiting.as_ref())
                            .await
                    };
                    if let Err(show) = shown.await {
                        tracing::warn!(run = %msg.run.0, error = %show,
                            "why a launch failed could not be shown on its step");
                    }
                }
                if failures >= MAX_DELIVERY_ATTEMPTS {
                    let words = shown_words(&e);
                    let mut reason = format!(
                        "outbox message `{}` (id {}) exceeded {MAX_DELIVERY_ATTEMPTS} \
                         failed deliveries — poison: {words}. An operator finds the error in the \
                         server's log",
                        msg.kind, msg.id.0
                    );
                    // Each failed delivery may have created the unit and then
                    // failed before its handle was recorded (git-bug d1b5f72).
                    // Once the intent is dead-lettered its `launch:` key is no
                    // longer pending, so the attempt teardown that
                    // `dead_letter_run` writes would find no handle, retire
                    // as "gone" and leave the unit running. Record the
                    // deterministic handle first, with a teardown of its
                    // own. Best-effort, like the rest
                    // of the dead-letter (ADR-0059): a failure is reported in
                    // the diagnostic, never a reason to skip the dead-letter.
                    match self.adopt_unit_of_poison_launch(&msg).await {
                        // The Step fails with the reason (git-bug 8faa9f4);
                        // `dead_letter_run` then cancels the others. Not
                        // when the unit could not be recorded: the cancel
                        // that `dead_letter_run` writes for a Step still
                        // running is then the only teardown.
                        Ok(()) => {
                            if let Err(fail) = self
                                .fail_launch(
                                    &msg,
                                    FailureKind::Infra {
                                        never_started: false,
                                    },
                                    format!(
                                        "{words}, and gave up after {failures} tries. An \
                                         operator finds the reason in the server's log"
                                    ),
                                )
                                .await
                            {
                                tracing::warn!(run = %msg.run.0, error = %fail,
                                    "the step of a dead-lettered launch could not be failed; it \
                                     is cancelled with its Run");
                            }
                        }
                        Err(adopt) => {
                            tracing::error!(run = %msg.run.0, outbox_id = msg.id.0, error = %adopt,
                                "recording the unit of a dead-lettered launch failed; a step Pod \
                                 may be orphaned");
                            reason.push_str(
                                " (recording the launch's unit also failed, a step Pod may be \
                                 orphaned)",
                            );
                        }
                    }
                    let contained = self.failed_in_its_lane(&msg).await?;
                    self.db.dead_letter_outbox(msg.id).await?;
                    if !contained {
                        self.dead_letter_run(&msg.run, reason).await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Run `work` on the claimed outbox message `msg` only while this replica
    /// holds its claim (git-bug 068cc0b). Returns `None` when the claim was
    /// lost — before `work` started, or while it ran — and `work` was not run
    /// or was dropped; `Some` with `work`'s result otherwise.
    ///
    /// The bug this closes: a claim hid a message for `outbox_visibility_ms`
    /// and nothing extended it, so a launch intent whose poll ran longer than
    /// the window (a workspace drain is a poll, and it can take minutes) was
    /// claimed by a second replica while the first was still inside it. Two
    /// replicas then drove one Pod's drain. Messages later in a batch had the
    /// same hole: they waited out their claim behind the earlier ones.
    ///
    /// So the claim is checked (and extended) just before `work` starts, and
    /// renewed every third of the window while it runs. A replica that dies
    /// stops renewing, its claim lapses within one window, and the intent is
    /// redelivered as before. A replica paused past the window (SIGSTOP, a VM
    /// suspend) can lose the claim to a peer; its next renewal sees that and
    /// drops `work` at its current await point. Dropping is the same as a
    /// crash at that point, which launch-or-adopt already tolerates (ADR-0047):
    /// every step of `process_launch_intent` is re-derived from durable state
    /// by whoever drives the intent next.
    ///
    /// A window of zero or less holds nothing (tests use it to make every
    /// message immediately reclaimable), so there is nothing to renew.
    async fn while_claimed<T>(
        &self,
        msg: &OutboxMessage,
        work: impl std::future::Future<Output = T>,
    ) -> Result<Option<T>, SchedulerError> {
        let window = self.cfg.outbox_visibility_ms;
        if window <= 0 {
            return Ok(Some(work.await));
        }
        if !self
            .db
            .renew_outbox_claim(msg.id, &self.owner, window)
            .await?
        {
            return Ok(None);
        }
        let every = (window / 3).max(1) as u64;
        let renew = async {
            loop {
                self.clock.sleep(every).await;
                // An error is treated like a lost claim: this replica cannot
                // show it still holds the message, so it must not keep
                // driving it past the window.
                if !matches!(
                    self.db
                        .renew_outbox_claim(msg.id, &self.owner, window)
                        .await,
                    Ok(true)
                ) {
                    return;
                }
            }
        };
        Ok(match first_of(work, renew).await {
            First::Left(out) => Some(out),
            First::Right(()) => {
                // `work` was dropped mid-poll; its claim lapses on its own.
                self.wakes.work_dropped();
                None
            }
        })
    }

    /// Whether `attempt` of `step` is still the unit to launch: the Run is not
    /// terminal, and the step is `Running` with `attempt` its latest Attempt,
    /// still in flight (not stamped `Cancelled`/`Superseded`). See
    /// [`process_launch_intent`](Self::process_launch_intent).
    async fn launch_still_wanted(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<bool, SchedulerError> {
        let steps = self.db.steps_of_run(run).await?;
        let step_wanted = steps.iter().find(|s| &s.step == step).is_some_and(|s| {
            s.status == StepStatus::Running
                && s.attempts
                    .last()
                    .is_some_and(|a| &a.id == attempt && a.outcome == AttemptOutcome::Running)
        });
        if !step_wanted {
            return Ok(false);
        }
        Ok(self
            .db
            .run_status(run)
            .await?
            .is_some_and(|s| !s.is_terminal()))
    }

    /// The teardown of a unit launched for an attempt that stopped being
    /// wanted while it launched ([`process_launch_intent`](Self::process_launch_intent)),
    /// when nothing else owes it one.
    ///
    /// Always writes a [`CANCEL_ATTEMPT`] naming only that attempt —
    /// never a Run-wide teardown, which would kill the Run's live units —
    /// keyed per attempt (`…:launch`: an attempt is launched for real at
    /// most once).
    ///
    /// It is written even when the attempt is stamped `Cancelled` or
    /// `Superseded`, whose stamping commit already carried a teardown: that
    /// teardown waits out a pending `launch:` intent only up to its poison
    /// ceiling and is then dead-lettered, and it can reach the ceiling
    /// between any check made here and this launch being marked dispatched.
    /// A launch returning after that would otherwise leave its unit running
    /// (git-bug b9e8e9f). The cost when the first teardown does reach the
    /// unit is one idempotent cancel of a unit already gone. Any other way
    /// an attempt stops being wanted before its unit exists (its step
    /// finalized without it, its Run settled) wrote no teardown at all.
    async fn enqueue_late_launch_teardown(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<(), SchedulerError> {
        let now = self.clock.now().await;
        let mut msg = cancel_attempt_intent(run, step, attempt, now);
        msg.idempotency_key.push_str(":launch");
        self.db.enqueue_outbox(&msg).await?;
        Ok(())
    }

    /// Record and tear down the unit an EARLIER delivery of a now-refused
    /// launch may have created (git-bug 333d389).
    ///
    /// A launch can create its unit and still fail (k8s: Pod accepted, then
    /// the Secret upsert failed, or the create response was lost), and a
    /// replica can die between a launch and [`StepStore::set_attempt_handle`]. No
    /// handle is durable then, the launch intent is redelivered — and if a
    /// cancel, supersession or finalization landed meanwhile, the redelivery
    /// is refused. Dispatched as-is, the attempt's teardown (which waits out
    /// the pending `launch:` key) found no handle and retired as "gone":
    /// the unit ran on, unowned.
    ///
    /// So the backend's deterministic handle ([`Executor::unit_handle`]) is
    /// recorded as the attempt's — BEFORE the launch intent is dispatched, so
    /// a pending attempt teardown sees it on its next pass — and a teardown
    /// is owed exactly as for a late launch. When no unit was ever created
    /// this costs one idempotent cancel of a missing unit.
    ///
    /// [`StepStore::set_attempt_handle`]: crate::stores::StepStore::set_attempt_handle
    async fn adopt_unit_of_refused_launch(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<(), SchedulerError> {
        let fenced = StepRun {
            run: run.clone(),
            step: step.clone(),
            status: StepStatus::Running,
            attempts: vec![Attempt {
                id: attempt.clone(),
                started_at: Timestamp(0),
                failure: None,
                failure_detail: None,
                outcome: AttemptOutcome::Running,
                exit_code: None,
                allowed_failure: false,
            }],
            needs: Vec::new(),
            gate_kind: None,
            check_lane: None,
            key: None,
        };
        let Some(handle) = self.executor.unit_handle(&fenced) else {
            return Ok(());
        };
        self.db
            .set_attempt_handle(run, step, attempt, &handle.0)
            .await?;
        self.enqueue_late_launch_teardown(run, step, attempt).await
    }

    /// A held launch ([`LaunchHold`]) whose intent has now failed `failures`
    /// times in a row, for this reason or another: show why on the Step, or,
    /// once it was tried often enough, fail the Step with it. The intent is
    /// left for redelivery in the first case.
    ///
    /// [`LaunchHold`]: crate::LaunchHold
    async fn settle_held_launch(
        &self,
        msg: &OutboxMessage,
        hold: &crate::LaunchHold,
        failures: u32,
    ) -> Result<(), SchedulerError> {
        let (run, step, attempt) = launch_target(msg)?;
        let (tries, kind) = if hold.refused {
            (REFUSED_LAUNCH_TRIES, FailureKind::Config)
        } else {
            (
                MAX_DELIVERY_ATTEMPTS,
                FailureKind::Infra {
                    never_started: true,
                },
            )
        };
        if failures < tries {
            return self
                .show_launch_hold(&run, &step, &attempt, Some(&hold.condition))
                .await;
        }
        self.show_launch_hold(&run, &step, &attempt, None).await?;
        // The verdict first: a crash after it leaves an intent whose launch
        // is no longer wanted, and its redelivery adopts the unit. The other
        // way round it would find a handle, poll a unit that is not there, and
        // fail the Step as lost.
        self.fail_launch(
            msg,
            kind,
            format!("{hold}. Scarab gave up after {failures} tries"),
        )
        .await?;
        // An earlier try may have failed in another way, after it created the
        // unit.
        self.adopt_unit_of_poison_launch(msg).await?;
        self.db.mark_dispatched(msg.id).await?;
        Ok(())
    }

    /// Make `hold` what holds `attempt` back on the Run's event log: end the
    /// open condition if it is another one, and begin this one. Writes nothing
    /// when the log says it already, so a hold costs two rows however long it
    /// lasts.
    async fn show_launch_hold(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        hold: Option<&crate::InfraCondition>,
    ) -> Result<(), SchedulerError> {
        let events = self.db.events(run).await?;
        let open = crate::open_infra_condition(&events, step, attempt);
        if open.as_ref().map(|(condition, _)| condition) == hold {
            return Ok(());
        }
        let now = self.clock.now().await;
        let row = |condition: &crate::InfraCondition, held_ms| EventPayload::StepInfraCondition {
            step: step.clone(),
            attempt: attempt.clone(),
            reason: condition.reason.clone(),
            message: condition.message.clone(),
            held_ms,
            observations: None,
        };
        if let Some((condition, since)) = &open {
            let held_ms = (now.0 - since.0).max(0);
            self.append(run, row(condition, Some(held_ms)), now).await?;
        }
        if let Some(condition) = hold {
            self.append(run, row(condition, None), now).await?;
        }
        Ok(())
    }

    /// Fail the Step of a launch intent Scarab gives up on, with `cause`. A
    /// Step that is not `Running` on the intent's Attempt any more is left as
    /// it is.
    async fn fail_launch(
        &self,
        msg: &OutboxMessage,
        kind: FailureKind,
        cause: String,
    ) -> Result<(), SchedulerError> {
        let (run, step, attempt) = launch_target(msg)?;
        self.finalize_step(
            &run,
            &step,
            &attempt,
            StepStatus::Failed,
            Some(AttemptFailure::new(kind, Some(cause))),
        )
        .await
    }

    /// Whether the step of a launch Scarab gave up on is failed and counts
    /// toward a Check lane other than the default one: the lane has the
    /// failure, and the Run goes on.
    async fn failed_in_its_lane(&self, msg: &OutboxMessage) -> Result<bool, SchedulerError> {
        // A message that names no step has none to fail.
        let Ok((run, step, _)) = launch_target(msg) else {
            return Ok(false);
        };
        let steps = self.db.steps_of_run(&run).await?;
        Ok(steps
            .iter()
            .any(|s| s.step == step && s.is_allowed_failure()))
    }

    /// Record the unit of a launch intent Scarab gives up on
    /// (git-bug d1b5f72), when no handle is stored yet, and owe its teardown.
    /// See [`adopt_unit_of_refused_launch`](Self::adopt_unit_of_refused_launch),
    /// which this calls: the same gap, reached by exhausting deliveries
    /// instead of by a refusal. The attempt's `:launch` CANCEL_ATTEMPT is
    /// written when a handle is stored too: the Step is failed next, so
    /// `dead_letter_run` writes no teardown for it.
    async fn adopt_unit_of_poison_launch(&self, msg: &OutboxMessage) -> Result<(), SchedulerError> {
        let (run, step, attempt) = launch_target(msg)?;
        if self
            .db
            .attempt_handle(&run, &step, &attempt)
            .await?
            .is_some()
        {
            return self
                .enqueue_late_launch_teardown(&run, &step, &attempt)
                .await;
        }
        self.adopt_unit_of_refused_launch(&run, &step, &attempt)
            .await
    }

    /// Process one launch intent: launch-or-adopt, poll, settle. Extracted so
    /// [`reconcile`](Self::reconcile) can fault-isolate each message
    /// (ADR-0047 poison handling).
    async fn process_launch_intent(&self, msg: &OutboxMessage) -> Result<NextPoll, SchedulerError> {
        {
            let (run, step, attempt) = launch_target(msg)?;

            // Launch-or-adopt (ADR-0047): the durable handle marker splits the
            // two. No marker → this attempt never observably launched → launch
            // (create-or-adopt on the deterministic fence; a crash after launch
            // but before the marker re-runs this branch, where the fence makes
            // it an adopt). Marker present → poll only: the backend object
            // either still exists (re-adoption — same Attempt, same fence,
            // supervision resumes, NO budget consumed) or is gone, which
            // surfaces as `Lost` below — never a blind same-fence relaunch,
            // which would make a zombie and a retry indistinguishable.
            let supervision_key = format!("{}:{}:{}", run.0, step.0, attempt.0);
            let handle = match self.db.attempt_handle(&run, &step, &attempt).await? {
                Some(h) => {
                    // First poll of a handle this instance never launched nor
                    // polled ⇒ a control plane died and we adopted the attempt
                    // (ADR-0047). Surface it (ADR-0056): the recovery is the
                    // durability story, and today it is invisible. Routine
                    // re-polls by the same instance are in `supervised` and
                    // stay silent.
                    let first_contact = self.supervised.first_contact(supervision_key.clone());
                    if first_contact {
                        let now = self.clock.now().await;
                        self.append(
                            &run,
                            EventPayload::AttemptReadopted {
                                step: step.clone(),
                                attempt: attempt.clone(),
                            },
                            now,
                        )
                        .await?;
                    }
                    ExecHandle(h)
                }
                None => {
                    // The service Take this Step reaches (git-bug 4f40f09):
                    // read BEFORE the still-wanted check, so a Rerun that
                    // births the next Take after this read also supersedes
                    // this attempt, and the check refuses it.
                    let stored = self.db.step_spec(&run, &step).await?;
                    let service_take = match &stored {
                        Some(spec) if !spec.uses.is_empty() => {
                            Some(super::services::current_service_take(
                                &self.db.run_services(&run).await?,
                            ))
                        }
                        _ => None,
                    };
                    // Launch only a unit that is still wanted (red team A2):
                    // the step still `Running` on THIS attempt, in a Run not
                    // terminal. A launch intent can outlive its claim — an
                    // operator cancel, or a rerun superseding the attempt,
                    // lands between the claim and this drain (another
                    // replica's, or this one after a transient launch error
                    // left the intent for redelivery) — and a cancel's
                    // teardown that ran first found no handle and was retired
                    // as "gone". Launched anyway, the Pod ran (a deploy acting
                    // on its target) for a Cancelled step, never torn down
                    // and holding nothing.
                    if !self.launch_still_wanted(&run, &step, &attempt).await? {
                        self.adopt_unit_of_refused_launch(&run, &step, &attempt)
                            .await?;
                        self.db.mark_dispatched(msg.id).await?;
                        return Ok(NextPoll::AfterWindow);
                    }
                    let mut spec =
                        stored.ok_or_else(|| SchedulerError::MissingSpec(step.clone()))?;
                    spec.service_take = service_take;

                    // Workspace inputs (ADR-0007/0029/0045): the CAS roots of
                    // the workspaces this step consumes — its explicit
                    // `inputs:` subset or all of its `needs` — merged in
                    // order. The executor materializes them into `/workspace`
                    // before the step starts. Deterministic on re-drive: the
                    // outputs are re-read from the store.
                    //
                    // The step's `needs` go to the executor too, which
                    // places a step with one upstream near it (GH 287).
                    let mut needs = Vec::new();
                    {
                        let all = self.db.steps_of_run(&run).await?;
                        if let Some(me) = all.iter().find(|s| s.step == step) {
                            needs = me.needs.clone();
                            // The explicit `inputs:` subset (if declared) or all
                            // needs (None). `workspace_inputs` resolves the same
                            // way as the skip-signature, so the materialized
                            // workspace and the signature always agree (ADR-0007).
                            // An allowed failure passes its own inputs
                            // through.
                            let explicit_inputs = self.db.step_inputs(&run, &step).await?;
                            let through = super::pass_through(self.db, &run, &all).await?;
                            let consumed = crate::inputs::consumed_steps(
                                &me.needs,
                                explicit_inputs.as_deref(),
                                &through,
                            );
                            let recorded =
                                crate::inputs::RecordedOutputs::read(self.db, &run, &all).await?;
                            // A consumed need that made a workspace whose
                            // snapshot is gone (git-bug 12831fc): retention
                            // forgot the root and kept its content identity.
                            // Launched anyway, this step would get an empty
                            // `/workspace` and fail on its own, or pass on
                            // nothing. Fail it before launch instead, with
                            // the producer to rerun from. A need with no
                            // identity made no workspace and adds no root.
                            let gone = recorded.gone_of(&consumed);
                            if !gone.is_empty() {
                                self.finalize_step(
                                    &run,
                                    &step,
                                    &attempt,
                                    StepStatus::Failed,
                                    Some(AttemptFailure::new(
                                        FailureKind::MissingInputs,
                                        Some(gone_inputs_reason(&gone)),
                                    )),
                                )
                                .await?;
                                self.db.mark_dispatched(msg.id).await?;
                                return Ok(NextPoll::AfterWindow);
                            }
                            // The steps behind those roots, in root order —
                            // stamped so settle resolves a collision sample
                            // against what was LAUNCHED (git-bug b6b8510):
                            // an upstream gaining or losing an output before
                            // settle would shift a re-derived index space.
                            // One reading gives both.
                            let (roots, input_steps) =
                                recorded.inputs_of(&me.needs, explicit_inputs.as_deref(), &through);
                            spec.workspace_inputs = roots;
                            if !input_steps.is_empty() {
                                self.db
                                    .set_attempt_workspace_input_steps(
                                        &run,
                                        &step,
                                        &attempt,
                                        &input_steps,
                                    )
                                    .await?;
                            }

                            // Consumption provenance (ADR-0056): stamp which
                            // upstream ATTEMPT this attempt builds on — the
                            // union of its workspace inputs and its `needs`
                            // (the `${{ outputs.* }}` interpolation sources),
                            // resolved at this launch instant. Recorded, not
                            // inferred: after a mid-run restart the run is a
                            // patchwork of attempt generations. An allowed
                            // failure gives this attempt nothing, so it is
                            // left out; the steps it passed through are in.
                            let mut upstream: Vec<&StepId> = consumed
                                .iter()
                                .chain(me.needs.iter())
                                .filter(|s| !through.contains(s))
                                .collect();
                            upstream.sort_by(|a, b| a.0.cmp(&b.0));
                            upstream.dedup();
                            let mut consumed_attempts = BTreeMap::new();
                            for up in upstream {
                                if let Some(a) = self.db.step_evidence_attempt(&run, up).await? {
                                    consumed_attempts.insert(up.0.clone(), a.0);
                                }
                            }
                            if !consumed_attempts.is_empty() {
                                self.db
                                    .set_attempt_consumed(&run, &step, &attempt, &consumed_attempts)
                                    .await?;
                            }
                        }
                    }

                    // The Run's file inputs (ADR 0096 §4), as Run-level
                    // roots the executor fetches after `workspace_inputs`: a
                    // Step written in the Pipeline file receives each one at
                    // its declared path; a Library Step receives only the
                    // ones its own `with:` binds, at the Library's paths.
                    // The compiler keeps each Step's Cache and `outputs:`
                    // clear of the paths it receives, which the drain's
                    // no-graft-with-`outputs:` rule relies on. Re-read on
                    // every launch, so a re-drive, an adoption and a Retry
                    // get the same roots.
                    match self.run_file_roots_of(&run, spec.scope.as_ref()).await? {
                        Ok(roots) => spec.run_file_roots = roots,
                        Err(reason) => {
                            self.finalize_step(
                                &run,
                                &step,
                                &attempt,
                                StepStatus::Failed,
                                Some(AttemptFailure::new(FailureKind::Config, Some(reason))),
                            )
                            .await?;
                            self.db.mark_dispatched(msg.id).await?;
                            return Ok(NextPoll::AfterWindow);
                        }
                    }

                    // Keyed directory Cache (ADR-0065 s1): resolve the cache
                    // key from the merged input roots and look up the restore
                    // hints. Strictly best-effort — an unresolvable key, a
                    // missing oracle, or a lookup error DISABLES the cache
                    // for this attempt; it never fails or delays the launch.
                    // Deterministic on re-drive, like `workspace_inputs`:
                    // the same inputs fold the same key.
                    self.enrich_cache(&run, &step, &mut spec).await;

                    // Launch-time interpolation (ADR-0041): resolve
                    // `${{ outputs.… }}` against upstream results before
                    // launch. A bad reference fails fast — as a step-level
                    // verdict (not a scheduler error), so the run settles as
                    // Failed.
                    let spec = match self.interpolate_spec(&run, &step, spec).await? {
                        Ok(spec) => spec,
                        // A bad `${{ … }}` reference fails the step before any Pod
                        // is created (ADR-0041 fail-fast). The reason rides the
                        // attempt/event grain as the failure cause (4cf03d7) — a
                        // Pod-less failure has no logs, so this IS its evidence.
                        // Classified `Config`, not `Step` (8de85a8): `Step`
                        // asserts "the author's command ran and exited non-zero",
                        // which cannot be true when no process ever started. An
                        // unresolvable reference is exactly the `Config` contract
                        // — pre-start, permanent, author-fixable — so it fails
                        // fast with a developer verdict and is never auto-retried
                        // (re-launching the identical spec can never succeed).
                        Err(reason) => {
                            self.finalize_step(
                                &run,
                                &step,
                                &attempt,
                                StepStatus::Failed,
                                Some(AttemptFailure::new(FailureKind::Config, Some(reason))),
                            )
                            .await?;
                            self.db.mark_dispatched(msg.id).await?;
                            return Ok(NextPoll::AfterWindow);
                        }
                    };

                    // Reconstruct the fenced StepRun the executor needs. Its
                    // key names the step in the URLs the executor hands the
                    // step's Pod (the results sidecar's).
                    let key = self.db.step_key(&run, &step).await?;
                    let step_run = StepRun {
                        run: run.clone(),
                        step: step.clone(),
                        status: StepStatus::Running,
                        attempts: vec![Attempt {
                            id: attempt.clone(),
                            started_at: self.clock.now().await,
                            failure: None,
                            failure_detail: None,
                            outcome: AttemptOutcome::Running,
                            exit_code: None,
                            allowed_failure: false,
                        }],
                        needs,
                        gate_kind: None,
                        check_lane: None,
                        key,
                    };
                    let handle = match self.executor.launch(&step_run, &spec).await {
                        Ok(handle) => handle,
                        // A policy refusal (ADR-0071 §2: the Deploy Run's
                        // Environment is gone or no longer admits its Project)
                        // is a step verdict, not a scheduler error. Mapped
                        // exactly like the interpolation failure above:
                        // `Config` — pre-start, permanent until someone acts,
                        // never auto-retried — with the reason as the
                        // attempt's evidence. Propagating it with `?` instead
                        // made it a per-run tick failure that spun for
                        // `tick_failure_deadline_ms` and then dead-lettered the
                        // whole Run with the reason buried.
                        Err(ExecError::Refused(reason)) => {
                            self.finalize_step(
                                &run,
                                &step,
                                &attempt,
                                StepStatus::Failed,
                                Some(AttemptFailure::new(FailureKind::Config, Some(reason))),
                            )
                            .await?;
                            self.db.mark_dispatched(msg.id).await?;
                            return Ok(NextPoll::AfterWindow);
                        }
                        Err(e) => return Err(SchedulerError::Launch(e)),
                    };
                    // What held an earlier try back is over. Only after a
                    // failed try: it reads the Run's whole event log. Before
                    // the handle is stored: a crash between the two launches
                    // again, and this is written then.
                    if self.db.outbox_failures(msg.id).await? > 0 {
                        self.show_launch_hold(&run, &step, &attempt, None).await?;
                    }
                    self.db
                        .set_attempt_handle(&run, &step, &attempt, &handle.0)
                        .await?;
                    // The attempt stopped being wanted WHILE it launched
                    // (red team A2): a cancel or supersession committed
                    // between the check above and the handle — its teardown
                    // may already have run and found nothing. Tear the unit
                    // down with an intent of its own (the handle is recorded
                    // first, so the teardown sees it) and stop supervising
                    // it.
                    if !self.launch_still_wanted(&run, &step, &attempt).await? {
                        self.enqueue_late_launch_teardown(&run, &step, &attempt)
                            .await?;
                        self.db.mark_dispatched(msg.id).await?;
                        return Ok(NextPoll::AfterWindow);
                    }
                    // We launched it — later re-polls by this instance are
                    // routine supervision, not adoption (ADR-0056).
                    self.supervised.first_contact(supervision_key);
                    handle
                }
            };

            let state = self.executor.poll(&handle).await?;
            let next = if state == ExecState::Settling {
                NextPoll::Soon
            } else {
                NextPoll::AfterWindow
            };
            match state {
                ExecState::Succeeded => {
                    // Capture the step's named results (ADR-0041) under the fence,
                    // so a dependent can read them via `${{ outputs.<step>.… }}`.
                    // On k8s they arrived already, through the sidecar's POST.
                    let results = self.executor.results(&handle).await?;
                    if !results.is_empty() {
                        self.db
                            .set_step_results(&run, &step, &attempt, &results)
                            .await?;
                    }
                    // The files the backend did not read as results, said on
                    // the step (git-bug 869e9e3, RS1), before the verdict, so
                    // a step that fails for a missing result says why.
                    let skipped = self.executor.results_skipped(&handle).await?;
                    if !skipped.is_empty() {
                        self.record_skipped_results(&run, &step, &attempt, &skipped)
                            .await;
                    }
                    // Exit 0 is not yet success (git-bug 869e9e3): results the
                    // step wrote that were not delivered, or a result it
                    // declares that is missing, fail the attempt as a failed
                    // step does, before anything records it as succeeded.
                    if let Some(failure) =
                        self.results_verdict(&run, &step, &attempt, &handle).await?
                    {
                        let artifacts = self.executor.artifacts(&handle).await?;
                        if !artifacts.is_empty() {
                            let now = self.clock.now().await;
                            self.db
                                .put_artifacts(&run, &step, &attempt, false, &artifacts, now)
                                .await?;
                        }
                        self.settle_failed_attempt(&run, &step, &attempt, failure)
                            .await?;
                        self.db.mark_dispatched(msg.id).await?;
                        return Ok(NextPoll::AfterWindow);
                    }
                    // Record the output workspace snapshot (if the backend
                    // produced one) so dependents can materialize it, plus its
                    // content identity so restart can ask whether the content
                    // changed (ADR-0027, 0029, 0061 s8 — the two are different
                    // digests, see `Executor::output_identity`).
                    // Attempt-grain (ADR-0056): the write lands on both the
                    // attempt's immutable evidence row and the step's
                    // latest-evidence denormalization.
                    //
                    // (`outputs:` per-path publishing IS honored — by the egress
                    // leg, which prunes the post-step snapshot with
                    // `scarab_storage::prune_tree` before the root reaches us. This
                    // comment used to say it was blocked on "CAS sub-tree
                    // addressing"; that premise was false and ADR-0007's 2026-07-25
                    // amendment records why.)
                    if let Some(output) = self.executor.output(&handle).await? {
                        let identity = self.executor.output_identity(&handle).await?;
                        self.db
                            .set_step_output(&run, &step, &attempt, &output, identity.as_deref())
                            .await?;
                    }
                    // Persist the artifacts of record the step published
                    // (ADR-0052) — blobs are already in the object store;
                    // this durably indexes them for list/download, keyed by
                    // this attempt (ADR-0056: immutable per attempt).
                    let artifacts = self.executor.artifacts(&handle).await?;
                    if !artifacts.is_empty() {
                        let now = self.clock.now().await;
                        self.db
                            .put_artifacts(&run, &step, &attempt, true, &artifacts, now)
                            .await?;
                    }
                    // A declared glob that published nothing is said on the
                    // step (git-bug 869e9e3, A2).
                    self.record_unmatched_artifact_globs(&run, &step, &attempt, &artifacts)
                        .await;
                    // A build in a Pod made for BuildKit's process sandbox
                    // whose library did not confirm it (git-bug dfa1b5f).
                    self.record_unconfirmed_process_sandbox(&run, &step, &attempt, &handle)
                        .await;
                    // Keyed-cache saves (ADR-0065 s1): upsert the key→root
                    // mapping, best-effort BOTH ways — a read or upsert
                    // failure never fails the step (the drain already treats
                    // cache-only bytes as unpromised). PR-context runs never
                    // write (dbe05e5 amendment #1).
                    self.record_cache_saves(&run, &step, &attempt, &handle)
                        .await;
                    // Fan-in collision evidence (ticket 2e1a458): if the
                    // backend's fetcher reported that this step's merged
                    // inputs overwrote paths, append the event now — the
                    // overwrite is ADR-0007 semantics, this makes it loud.
                    self.record_workspace_collisions(&run, &step, &attempt, &handle)
                        .await;
                    // Exit 0: succeed the step.
                    self.succeed_step(&run, &step, &attempt).await?;
                    self.db.mark_dispatched(msg.id).await?;
                }
                ExecState::Failed {
                    class,
                    cause,
                    exit_code,
                } => {
                    // A failed attempt's artifacts are evidence — often THE
                    // evidence (the test report of the failure a retry
                    // recovered from). Harvest them too (ADR-0056), marked
                    // unsuccessful so the of-record resolution skips them.
                    let artifacts = self.executor.artifacts(&handle).await?;
                    if !artifacts.is_empty() {
                        let now = self.clock.now().await;
                        self.db
                            .put_artifacts(&run, &step, &attempt, false, &artifacts, now)
                            .await?;
                    }
                    // Fan-in collision evidence (ticket 2e1a458) on
                    // STEP-classed failures too: `Step` asserts the author's
                    // command ran, so the fetch succeeded and its summary
                    // exists — and a collision can be exactly why the step
                    // failed. Infra/timeout classes are skipped: the Pod
                    // evidence may be gone, and a pre-start failure has no
                    // summary to read.
                    if matches!(class, FailureClass::Step) {
                        self.record_workspace_collisions(&run, &step, &attempt, &handle)
                            .await;
                    }
                    // The process never ran: tear the unit down, as the
                    // provisioning deadline below does. Nothing in it is
                    // evidence, and the attempt's Secrets go with the
                    // credential this poll took back, so a kept unit can
                    // never start. A Pending Pod is still in the scheduler's
                    // queue, though: once a node frees up it is placed, sits
                    // in Init and holds its CPU and memory request until the
                    // Run's Pod sweep, which on a small node makes every
                    // later step Unschedulable (the demo box, 2026-11-10).
                    if matches!(
                        class,
                        FailureClass::Infra {
                            never_started: true
                        } | FailureClass::Config
                            | FailureClass::MissingInputs
                            | FailureClass::DepotUnavailable
                    ) {
                        self.stop_attempt(&run, &step, &attempt, &handle).await?;
                    }
                    // The adapter classified the failure (ADR-0047); the engine
                    // consumes the class verbatim and applies retry policy.
                    let kind = match class {
                        FailureClass::Infra { never_started } => {
                            FailureKind::Infra { never_started }
                        }
                        FailureClass::Step => FailureKind::Step,
                        FailureClass::Timeout => FailureKind::Timeout,
                        FailureClass::Config => FailureKind::Config,
                        FailureClass::MissingInputs => FailureKind::MissingInputs,
                        // Recorded as what it is under the policy every
                        // other reader knows: the process never ran. The
                        // wait for the Depot is the settle path's (GH 298).
                        FailureClass::DepotUnavailable => FailureKind::Infra {
                            never_started: true,
                        },
                    };
                    let failure = AttemptFailure {
                        exit_code,
                        depot_unavailable: class == FailureClass::DepotUnavailable,
                        ..AttemptFailure::new(kind, cause)
                    };
                    self.settle_failed_attempt(&run, &step, &attempt, failure)
                        .await?;
                    self.db.mark_dispatched(msg.id).await?;
                }
                // The backend lost a launched execution (ADR-0047): vanished
                // Pod / dead process. Conservatively post-start — settle it
                // (assertion-gated retry on a NEW fence, budget consumed).
                // No artifact harvest: the backend object is gone, or on a
                // node nobody can reach, where the process may still run. So
                // the unit is stopped like the others: a cancel of one that is
                // gone answers Ok, and its teardown is retired at the first
                // check.
                ExecState::Lost => {
                    self.stop_attempt(&run, &step, &attempt, &handle).await?;
                    self.settle_failed_attempt(
                        &run,
                        &step,
                        &attempt,
                        AttemptFailure::new(FailureKind::Lost, None),
                    )
                    .await?;
                    self.db.mark_dispatched(msg.id).await?;
                }
                // Not terminal yet: leave the intent claimed; the lease expires
                // and a later reconcile re-polls (adopting via the stored
                // handle). No duplicate effect.
                //
                // Engine-side deadlines (ADR-0047, git-bug cfb5edb). The
                // attempt's `started_at` is its claim, before the unit exists,
                // so the step's `timeout:` is measured from the first poll
                // that saw the process running instead: waiting for a node,
                // an image or the workspace fetch does not use it up. Until
                // then the provisioning deadline applies, and missing it is a
                // never-started infra failure, not a `Timeout`. The run
                // budget is left as it is: `enforce_run_budget` sums the
                // Run's own Running intervals, which is a different question.
                // `Settling` (GH 287) is `Running` whose verdict is seconds
                // away: the same deadlines, and a sooner re-poll.
                observed @ (ExecState::Pending | ExecState::Running | ExecState::Settling) => {
                    let now = self.clock.now().await;
                    let execution_started = if observed != ExecState::Pending {
                        Some(
                            self.db
                                .mark_attempt_execution_started(&run, &step, &attempt, now)
                                .await?,
                        )
                    } else {
                        self.db
                            .attempt_execution_started(&run, &step, &attempt)
                            .await?
                    };
                    let verdict = match execution_started {
                        Some(began) => {
                            let timeout_ms = self.step_timeout_ms(&run, &step).await?;
                            (now.0 >= began.0 + timeout_ms + TIMEOUT_BACKSTOP_GRACE_MS)
                                .then_some((FailureKind::Timeout, None))
                        }
                        None => {
                            let claimed = self
                                .db
                                .attempts_of_step(&run, &step)
                                .await?
                                .iter()
                                .find(|a| a.id == attempt)
                                .map(|a| a.started_at);
                            let deadline = i64::from(PROVISIONING_DEADLINE_SECS) * 1000;
                            claimed.filter(|c| now.0 >= c.0 + deadline).map(|_| {
                                (
                                    FailureKind::Infra {
                                        never_started: true,
                                    },
                                    Some(format!(
                                        "the step did not start running within {} minutes of \
                                         being launched (waiting for a node, pulling the image \
                                         or fetching the workspace); its timeout was not used",
                                        deadline / 60_000
                                    )),
                                )
                            })
                        }
                    };
                    if let Some((kind, cause)) = verdict {
                        self.stop_attempt(&run, &step, &attempt, &handle).await?;
                        self.settle_failed_attempt(
                            &run,
                            &step,
                            &attempt,
                            AttemptFailure::new(kind, cause),
                        )
                        .await?;
                        self.db.mark_dispatched(msg.id).await?;
                    }
                }
            }
            Ok(next)
        }
    }

    /// Whether a step that exited 0 failed on its results (git-bug
    /// 869e9e3), read before anything records it as succeeded:
    ///
    /// - **Not delivered** (RS3): the backend reports that the results it
    ///   collected did not reach the server (on k8s, the results sidecar
    ///   gave up or was killed), and the attempt has none stored. The
    ///   sidecar posts every result in one write, so stored results mean
    ///   that write landed whatever the sidecar did after. For a step that
    ///   declares `results:`, a post-start infra failure, as the drain's
    ///   lost evidence is (ADR-0047): the step ran, so only its `retry:`
    ///   re-runs it, and a Run that runs out of attempts dead-letters, the
    ///   operator's signal. Results the server refused as too large are the
    ///   author's: `Config`. A step that declares none does not fail: the
    ///   delivery is said on the step and logged (a stray file left in
    ///   /scarab/results, or a results endpoint down, would otherwise fail
    ///   every step).
    /// - **Not written** (RS2): a result the step declares in `results:` is
    ///   not among the attempt's stored results. A `Config` failure, as a
    ///   declared `outputs:` path missing is: the author's to fix, never
    ///   retried, and not an exit code `allow_failure` can allow. On a
    ///   server that collects no results the reason names that config.
    ///
    /// `Err` is the store, or, for a step that declares results, a backend
    /// that could not say whether it delivered (never read as delivered).
    async fn results_verdict(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &ExecHandle,
    ) -> Result<Option<AttemptFailure>, SchedulerError> {
        let declared = self.step_declared_results(run, step).await?;
        let delivery = if declared.is_empty() {
            // Nothing depends on the delivery: a backend that cannot say
            // does not hold the settle.
            match self.executor.results_delivery_failure(handle).await {
                Ok(how) => how,
                Err(e) => {
                    tracing::warn!(
                        run = %run.0,
                        step = %step.0,
                        attempt = %attempt.0,
                        error = %e,
                        "could not check that the step's results were delivered; it declares \
                         none, so it is not failed"
                    );
                    None
                }
            }
        } else {
            self.executor.results_delivery_failure(handle).await?
        };
        let stored = self.db.attempt_results(run, step, attempt).await?;
        if let Some(how) = delivery {
            if stored.is_empty() {
                // The server refused them as too large: the author's to fix,
                // not the delivery's (the ingest recorded why).
                let log = crate::WithheldLog::from_events(&self.db.events(run).await?);
                let too_large = log
                    .of_attempt(step, attempt)
                    .iter()
                    .find(|w| w.is(crate::WithheldKind::Results, crate::WithheldCause::TooLarge))
                    .cloned();
                if declared.is_empty() {
                    tracing::warn!(
                        run = %run.0,
                        step = %step.0,
                        attempt = %attempt.0,
                        delivery = %how,
                        "the step's results were not delivered; it declares none, so it is not \
                         failed"
                    );
                    if too_large.is_none() {
                        self.record_withheld(
                            run,
                            step,
                            attempt,
                            crate::Withheld::new(
                                crate::WithheldKind::Results,
                                crate::WithheldCause::Unavailable,
                                "what the step wrote under /scarab/results was not delivered to \
                                 the server; the step declares no `results:`, so it does not fail",
                            ),
                        )
                        .await;
                    }
                    return Ok(None);
                }
                if let Some(w) = too_large {
                    return Ok(Some(AttemptFailure::new(
                        FailureKind::Config,
                        Some(w.reason.clone()),
                    )));
                }
                tracing::warn!(
                    run = %run.0,
                    step = %step.0,
                    attempt = %attempt.0,
                    delivery = %how,
                    "the step's results were not delivered; the attempt fails"
                );
                return Ok(Some(AttemptFailure::new(
                    FailureKind::Infra {
                        never_started: false,
                    },
                    Some(format!("the step's results were not delivered: {how}")),
                )));
            }
        }
        let missing: Vec<&String> = declared
            .iter()
            .filter(|name| !stored.contains_key(*name))
            .collect();
        if missing.is_empty() {
            return Ok(None);
        }
        let names = missing
            .iter()
            .map(|n| format!("`{n}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let files = missing
            .iter()
            .map(|n| format!("/scarab/results/{n}.json"))
            .collect::<Vec<_>>()
            .join(", ");
        tracing::warn!(
            run = %run.0,
            step = %step.0,
            attempt = %attempt.0,
            missing = %names,
            "the step exited 0 without a result it declares; the attempt fails"
        );
        let reason = if !self.cfg.collects_results {
            format!(
                "the step declares {names} in `results:`, and this server collects no results \
                 (results egress is not configured): an operator sets \
                 SCARAB_RESULTS_TOKEN_SECRET, or the step declares none"
            )
        } else if missing.len() == 1 {
            format!(
                "the step declares result {names} in `results:`, and it was not received: \
                 write it as valid JSON to {files}"
            )
        } else {
            format!(
                "the step declares results {names} in `results:`, and they were not \
                 received: write each as valid JSON to {files}"
            )
        };
        Ok(Some(AttemptFailure::new(FailureKind::Config, Some(reason))))
    }

    /// The names step `step` of `run` declares in `results:`, from the Run's
    /// stored IR (the same lookup as its `timeout:`). Empty when it declares
    /// none, or the IR does not say.
    async fn step_declared_results(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Vec<String>, SchedulerError> {
        let Some(ir) = self.db.run_ir(run).await? else {
            return Ok(Vec::new());
        };
        Ok(crate::render::ir_step(&ir, step)
            .and_then(|s| s.get("results"))
            .and_then(|r| serde_json::from_value::<Vec<String>>(r.clone()).ok())
            .unwrap_or_default())
    }

    /// Say on `step` that its build library did not confirm BuildKit's
    /// process sandbox (git-bug dfa1b5f): this `rootless-buildkit` Step's
    /// unit was made for the sandbox (read from the unit itself,
    /// [`Executor::made_for_process_sandbox`](crate::Executor::made_for_process_sandbox)),
    /// and the Attempt, which succeeded, stored no
    /// [`PROCESS_SANDBOX_RESULT`](scarab_pipeline::PROCESS_SANDBOX_RESULT)
    /// of `{"confirmed": true}`. An older Scarab build library, or another
    /// publisher's, may run BuildKit without the sandbox. A notice, not a
    /// failure, and a hint, not proof either way: a library that runs
    /// BuildKit without the sandbox lets a Dockerfile `RUN` write the result.
    ///
    /// The library is not blamed when Scarab could not read the result: a
    /// server that collects no results says that instead, and an Attempt
    /// whose results were not all read (not delivered, too large, a file not
    /// read) says nothing more, as its results notice already does. Only a
    /// succeeded Attempt is checked: the library confirms after a build that
    /// succeeded, so a failed build of the confirming library has no result
    /// either, and the notice would name every failed build. Best effort, as
    /// every narrative record is.
    async fn record_unconfirmed_process_sandbox(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &ExecHandle,
    ) {
        let rootless_buildkit = match self.db.step_spec(run, step).await {
            Ok(Some(spec)) => matches!(
                spec.sandbox.as_ref().map(|s| s.sandbox),
                Some(scarab_pipeline::Sandbox::RootlessBuildkit)
            ),
            _ => return,
        };
        if !rootless_buildkit {
            return;
        }
        match self.executor.made_for_process_sandbox(handle).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                tracing::warn!(
                    run = %run.0,
                    step = %step.0,
                    attempt = %attempt.0,
                    error = %e,
                    "could not tell whether the build step's Pod was made for BuildKit's \
                     process sandbox; its build library's confirmation is not checked"
                );
                return;
            }
        }
        if !self.cfg.collects_results {
            self.record_withheld(
                run,
                step,
                attempt,
                crate::Withheld::new(
                    crate::WithheldKind::ProcessSandbox,
                    crate::WithheldCause::NotCollected,
                    "the step's Pod was made for BuildKit's process sandbox, but this server \
                     collects no results, so it cannot read whether the build library \
                     confirmed BuildKit ran with it",
                ),
            )
            .await;
            return;
        }
        let results_not_read = match self.db.events(run).await {
            Ok(events) => crate::WithheldLog::from_events(&events)
                .of_attempt(step, attempt)
                .iter()
                .any(|w| w.kind == crate::WithheldKind::Results.as_str()),
            Err(_) => true,
        };
        if results_not_read {
            return;
        }
        let confirmed = match self.db.attempt_results(run, step, attempt).await {
            Ok(stored) => stored
                .get(scarab_pipeline::PROCESS_SANDBOX_RESULT)
                .is_some_and(|r| r.get("confirmed") == Some(&serde_json::Value::Bool(true))),
            Err(e) => {
                tracing::warn!(
                    run = %run.0,
                    step = %step.0,
                    attempt = %attempt.0,
                    error = %e,
                    "could not read the step's results to check that its build library \
                     confirmed BuildKit's process sandbox"
                );
                return;
            }
        };
        if confirmed {
            return;
        }
        self.record_withheld(
            run,
            step,
            attempt,
            crate::Withheld::new(
                crate::WithheldKind::ProcessSandbox,
                crate::WithheldCause::NotConfirmed,
                "this build library did not confirm BuildKit's process sandbox: the step's Pod \
                 was made for it, but the step wrote no `process_sandbox` result, so BuildKit \
                 may have run without it. An older Scarab build library, or a library from \
                 another publisher, does not write it",
            ),
        )
        .await;
    }

    /// Record `withheld` on Attempt `attempt` of `step`, and warn of it
    /// once. Best effort, as every narrative record is.
    async fn record_withheld(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        withheld: crate::Withheld,
    ) {
        let record = crate::StepWithheld {
            step: step.clone(),
            attempt: attempt.clone(),
            withheld,
        };
        let now = self.clock.now().await;
        for r in crate::withheld::record(self.db, run, vec![record], now).await {
            let what = if r.withheld.kind == crate::WithheldKind::ProcessSandbox.as_str() {
                "the step's process sandbox is not confirmed"
            } else {
                "the step published less than it declares"
            };
            tracing::warn!(
                run = %run.0,
                step = %step.0,
                attempt = %attempt.0,
                reason = %r.withheld.reason,
                "{what}"
            );
        }
    }

    /// Record, on the step, the files under /scarab/results the backend did
    /// not read (git-bug 869e9e3, RS1), in the words the results ingest uses
    /// for the k8s sidecar's list. Best effort.
    async fn record_skipped_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        skipped: &crate::SkippedResults,
    ) {
        let declared = self
            .step_declared_results(run, step)
            .await
            .unwrap_or_default();
        if let Some(w) = skipped.clone().capped().withheld(&declared) {
            self.record_withheld(run, step, attempt, w).await;
        }
    }

    /// Record, on the step, each `artifacts:` glob it declares that matched
    /// none of the files it published (git-bug 869e9e3, A2). A notice, not a
    /// failure: the step still succeeds. Best effort, as every narrative
    /// record is.
    async fn record_unmatched_artifact_globs(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        published: &[crate::ArtifactMeta],
    ) {
        let globs = match self.db.step_spec(run, step).await {
            Ok(Some(spec)) => spec.artifacts,
            _ => return,
        };
        // A backend that publishes no artifacts: said once on the step, not
        // a glob at a time as if each matched nothing. The log says it once
        // at start (the local executor) or at the Pod's settle (k8s with no
        // artifact store), so no warning here.
        if !self.executor.collects_artifacts() {
            if globs.is_empty() {
                return;
            }
            let names = globs
                .iter()
                .map(|g| format!("`{g}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let record = crate::StepWithheld {
                step: step.clone(),
                attempt: attempt.clone(),
                withheld: crate::Withheld::new(
                    crate::WithheldKind::Artifacts,
                    crate::WithheldCause::NotCollected,
                    format!(
                        "this server's executor does not collect artifacts, so `artifacts:` \
                         ({names}) published nothing"
                    ),
                ),
            };
            let now = self.clock.now().await;
            crate::withheld::record(self.db, run, vec![record], now).await;
            return;
        }
        let unmatched: Vec<&String> = globs
            .iter()
            .filter(|g| {
                !published
                    .iter()
                    .any(|a| crate::artifact_glob_matches(g, &a.name))
            })
            .collect();
        if unmatched.is_empty() {
            return;
        }
        let names = unmatched
            .iter()
            .map(|g| format!("`{g}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let reason = if unmatched.len() == 1 {
            format!(
                "artifact glob {names} matched no file under /scarab/artifacts, so it published \
                 nothing"
            )
        } else {
            format!(
                "artifact globs {names} matched no file under /scarab/artifacts, so they \
                 published nothing"
            )
        };
        let record = crate::StepWithheld {
            step: step.clone(),
            attempt: attempt.clone(),
            withheld: crate::Withheld::new(
                crate::WithheldKind::Artifacts,
                crate::WithheldCause::NoMatch,
                reason,
            ),
        };
        let now = self.clock.now().await;
        for r in crate::withheld::record(self.db, run, vec![record], now).await {
            tracing::warn!(
                run = %run.0,
                step = %step.0,
                attempt = %attempt.0,
                reason = %r.withheld.reason,
                "the step published less than it declares"
            );
        }
    }

    /// Settle-time cache recording (ADR-0065 s1): upsert each reported save
    /// into the `cache_entries` mapping. **Best-effort both ways** — nothing
    /// here may fail the step: a save is an optimisation hint, and the drain
    /// already treats cache-only bytes as unpromised.
    ///
    /// Write scope: the save lands under the key the launch folded, which
    /// carries the Run's own [`crate::CacheScope`] — never the default
    /// branch's scope a fallback restore read from. That is what lets a pull
    /// request save at all: it writes only `refs/pull/<n>/head`, which no
    /// other ref's Run and no Environment-governed Run reads.
    async fn record_cache_saves(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &ExecHandle,
    ) {
        // A save that is not recorded is logged at INFO with the Run and the
        // Step (git-bug 869e9e3, C4); the next Run is only slower.
        let saves = match self.executor.cache_saves(handle).await {
            Ok(Some(saves)) => saves,
            Ok(None) => return,
            Err(e) => {
                tracing::info!(run = %run.0, step = %step.0, error = %e, "cache save not recorded: the backend could not report it");
                return;
            }
        };
        if saves.key.is_empty() || saves.roots.is_empty() {
            return;
        }
        // A Run with a file input restores Caches but saves none (ADR 0096
        // §5): Runs fall back to the default branch's Cache scope, fork pull
        // request Runs included, so a saved Cache holding the file would
        // reach them. The drain still ran with `--cache-dirs`, so the cache
        // dirs stayed out of the published root. A read error saves nothing.
        match self.db.run_file_roots(run).await {
            Ok(rows) if rows.is_empty() => {}
            Ok(_) => {
                tracing::info!(run = %run.0, step = %step.0, "cache save not recorded: the Run has a file input");
                return;
            }
            Err(e) => {
                tracing::info!(run = %run.0, step = %step.0, error = %e, "cache save not recorded: the Run's file inputs could not be read");
                return;
            }
        }
        let project = match self.db.run_project(run).await {
            Ok(Some(p)) if !p.is_empty() => p,
            _ => {
                tracing::info!(run = %run.0, step = %step.0, "cache save not recorded: the run's repository could not be read");
                return;
            }
        };
        let now = self.clock.now().await;
        for (dir, root) in &saves.roots {
            // Per-row best-effort: one failed upsert must not lose the rest.
            if let Err(e) = self
                .db
                .cache_record(&project, &saves.key, dir, root, run, step, attempt, now)
                .await
            {
                tracing::info!(run = %run.0, step = %step.0, dir = %dir, error = %e, "cache save not recorded");
            }
        }
    }

    /// Fan-in collision evidence (ticket 2e1a458), read at settle: the
    /// backend's [`crate::ProvisioningReport`] (on k8s, the fetch init
    /// container's bounded termination summary) carries declared-order root
    /// indices; this resolves them back to step ids through the list
    /// [`crate::workspace_input_steps`] — THE one consumption function
    /// (consumed needs that produced an output, in order; ADR-0007's
    /// one-function rule) — produced at LAUNCH and stamped on the attempt
    /// (git-bug b6b8510), and appends
    /// [`EventPayload::WorkspaceInputCollisions`]. Only an attempt with no
    /// stamp (launched before the column existed) re-derives the list from
    /// settle-time outputs, the pre-b6b8510 behaviour.
    ///
    /// Best-effort THROUGHOUT, mirroring `record_cache_saves`: every failure
    /// path is a silent return, because collision evidence must never fail a
    /// settle that would otherwise succeed (the Pod-log rung still exists).
    /// A sample whose index no longer resolves is dropped; `count` stays
    /// authoritative either way.
    async fn record_workspace_collisions(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &ExecHandle,
    ) {
        let report = match self.executor.workspace_provisioning(handle).await {
            Ok(Some(r)) if r.collisions > 0 => r,
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(run = %run.0, step = %step.0, error = %e,
                    "the workspace's provisioning report could not be read");
                return;
            }
        };
        let ordered = match self
            .db
            .attempt_workspace_input_steps(run, step, attempt)
            .await
        {
            Ok(Some(launched)) => launched,
            Ok(None) => {
                let Ok(all) = self.db.steps_of_run(run).await else {
                    return;
                };
                let Some(me) = all.iter().find(|s| s.step == *step) else {
                    return;
                };
                let Ok(explicit_inputs) = self.db.step_inputs(run, step).await else {
                    return;
                };
                let mut output_of = HashMap::new();
                for s in &all {
                    match self.db.step_output(run, &s.step).await {
                        Ok(Some(o)) => {
                            output_of.insert(s.step.clone(), o);
                        }
                        Ok(None) => {}
                        Err(_) => return,
                    }
                }
                let Ok(through) = super::pass_through(self.db, run, &all).await else {
                    return;
                };
                crate::workspace_input_steps(
                    &me.needs,
                    explicit_inputs.as_deref(),
                    &output_of,
                    &through,
                )
            }
            Err(_) => return,
        };
        let sample: Vec<crate::WorkspaceCollision> = report
            .sample
            .iter()
            .filter_map(|c| {
                Some(crate::WorkspaceCollision {
                    path: c.path.clone(),
                    winner: ordered.get(c.winner)?.clone(),
                    loser: ordered.get(c.loser)?.clone(),
                })
            })
            .collect();
        let now = self.clock.now().await;
        let _ = self
            .append(
                run,
                EventPayload::WorkspaceInputCollisions {
                    step: step.clone(),
                    attempt: attempt.clone(),
                    count: report.collisions,
                    sample,
                },
                now,
            )
            .await;
    }

    /// The Run-level roots a Step with `scope` receives (ADR 0096 §4),
    /// ordered by path: for a Step written in the Pipeline file, the stored
    /// row of each file input the Run's Pipeline declares, at its declared
    /// path; for a Library Step, the row of each file its own `with:` binds,
    /// at the Library's path ([`scarab_pipeline::file_placements`]). A Step
    /// that receives none reads no rows.
    ///
    /// `Ok(Err(reason))` fails the Step as `Config`: a placement with no
    /// stored row, or, for a Step written in the Pipeline file, rows the
    /// Run's declared inputs cannot be read against. Running the Step
    /// without the file would give a wrong answer, not an error.
    async fn run_file_roots_of(
        &self,
        run: &RunId,
        scope: Option<&scarab_pipeline::Scope>,
    ) -> Result<Result<Vec<crate::FileInputRoot>, String>, SchedulerError> {
        // Only a Step written in the Pipeline file reads the declared
        // inputs; a Library Step's placements are all in its scope.
        let declared = if scarab_pipeline::reads_run_inputs(scope) {
            let ir = self.db.run_ir(run).await?;
            let declared: Option<Vec<scarab_pipeline::ParamSpec>> = match ir
                .as_ref()
                .and_then(|ir| ir.get("interface")?.get("inputs").cloned())
            {
                None => Some(Vec::new()),
                Some(inputs) => serde_json::from_value(inputs).ok(),
            };
            let Some(declared) = declared else {
                if self.db.run_file_roots(run).await?.is_empty() {
                    return Ok(Ok(Vec::new()));
                }
                return Ok(Err(
                    "the Run's declared inputs could not be read, so its file inputs cannot \
                     be placed; start a new Run"
                        .to_string(),
                ));
            };
            if let Some(input) = declared
                .iter()
                .find(|p| p.r#type == scarab_pipeline::ParamType::File && p.path.is_none())
            {
                return Ok(Err(format!(
                    "the Run's file input `{}` declares no path",
                    input.name
                )));
            }
            declared
        } else {
            Vec::new()
        };
        let wanted = scarab_pipeline::file_placements(scope, &declared);
        if wanted.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        let rows = self.db.run_file_roots(run).await?;
        let mut roots = Vec::with_capacity(wanted.len());
        for w in &wanted {
            let Some(row) = rows
                .iter()
                .find(|r| r.param == w.input() && r.path == w.path())
            else {
                return Ok(Err(format!(
                    "the Run's file input `{}` was not stored at `{}`",
                    w.input(),
                    w.path()
                )));
            };
            roots.push(crate::FileInputRoot {
                path: row.path.clone(),
                root: row.root.clone(),
            });
        }
        roots.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Ok(roots))
    }

    /// Launch-time cache enrichment (ADR-0065 s1): fold the cache key from
    /// the Run's cache scope and the key files' blob hashes (resolved through
    /// the merged input roots, last-overlay-wins — the same order the
    /// workspace materialises in) and fill `spec.cache.{key, restore}` from
    /// the `cache_entries` mapping. When the Run's own scope has no entry for
    /// any declared dir and the scope names a fallback (the default
    /// branch's), the restore comes from the fallback's key instead, named in
    /// `fallback_key`; `key` stays the Run's own, so the save never lands in
    /// the default branch's scope.
    ///
    /// **Best-effort by principle**: every early return below leaves the
    /// cache DISABLED for this attempt (`key: None`, no restore) — a missing
    /// oracle, an untenanted run, a key file absent from every input
    /// (author-visible misconfiguration, surfaced by the fetcher's own log
    /// line rather than an error), or a transient oracle/lookup failure. None
    /// of these may fail or delay the launch; a mis-keyed cache would be
    /// wrong, a disabled one is only slower.
    async fn enrich_cache(&self, run: &RunId, step: &StepId, spec: &mut StepSpec) {
        let Some(cache) = &spec.cache else { return };
        if cache.dirs.is_empty() || cache.key_files.is_empty() {
            return;
        }
        let Some(oracle) = self.snapshots else { return };
        // Cache rows are namespaced by the run's project (org/repo): an
        // untenanted inline run has no namespace to save under, so its cache
        // stays off rather than sharing a global one across tenants.
        // Each way the cache stays off is logged at INFO with the Run and
        // the Step (git-bug 869e9e3, C2): a cache is performance only, so
        // the Run page does not show it.
        let off = |why: &str| {
            tracing::info!(run = %run.0, step = %step.0, "cache off for this attempt: {why}");
        };
        let project = match self.db.run_project(run).await {
            Ok(Some(p)) if !p.is_empty() => p,
            _ => return off("the run belongs to no repository"),
        };
        // No scope (no ref and no Environment, or a Run created before
        // scopes were stored), or a failed read: the cache stays off. A Run
        // must never fall into some other scope's entries.
        let scope = match self.db.run_cache_scope(run).await {
            Ok(Some(scope)) => scope,
            Ok(None) => return off("the run names no branch, tag or Environment"),
            Err(_) => return off("its scope could not be read"),
        };
        let mut resolved: Vec<(String, String)> = Vec::new();
        'files: for path in &cache.key_files {
            // Last-overlay-wins: the LAST input root to hold the file owns
            // it, so probe the merge order in reverse and take the first hit.
            for root in spec.workspace_inputs.iter().rev() {
                match oracle.file_blob_hash(root, path).await {
                    Ok(Some(hash)) => {
                        resolved.push((path.clone(), hash));
                        continue 'files;
                    }
                    // Definitively not in this overlay — try the next-earlier.
                    Ok(None) => continue,
                    // Transient: NOT proof of absence. Disabling beats
                    // mis-keying (a key folded over a partial view would
                    // restore the wrong tree as if it were right).
                    Err(_) => return off("a key file's content could not be read"),
                }
            }
            // Absent from every input ⇒ the author keyed on a file this step
            // never receives — cache off for the attempt, never an error.
            return off(&format!(
                "key file `{path}` is in none of the step's inputs"
            ));
        }
        // What a scope's key restores: every authored dir it holds an entry
        // for. Lookup failures degrade to a cold cache (key still set, so the
        // save side records under it and the next attempt hits).
        let (db, project_name, dirs) = (self.db, project.as_str(), &cache.dirs);
        let lookup = |key: String| async move {
            let rows = db
                .cache_lookup(project_name, &key)
                .await
                .unwrap_or_default();
            dirs.iter()
                .filter_map(|dir| {
                    rows.iter()
                        .find(|(d, _)| d == dir)
                        .map(|(_, root)| (dir.clone(), root.clone()))
                })
                .collect::<Vec<_>>()
        };
        // The Run's own (ref) scope first, then the fallback scope (the
        // default branch's) on a miss. All or nothing per scope: the restore
        // reads one key, so it reads one Depot replica (that key's home).
        let mut own = None;
        if let Some(own_scope) = &scope.own {
            let key = crate::cache_key(&project, own_scope, &resolved);
            let mut restore = lookup(key.clone()).await;
            let mut fallback_key = None;
            if restore.is_empty() {
                if let Some(fallback) = &scope.fallback {
                    let candidate = crate::cache_key(&project, fallback, &resolved);
                    restore = lookup(candidate.clone()).await;
                    if !restore.is_empty() {
                        fallback_key = Some(candidate);
                    }
                }
            }
            own = Some((key, restore, fallback_key));
        }
        // The Environment's scope (git-bug 31a2533): resolved beside the
        // ref's, and used only once the launch finds the Step admitted by an
        // approved Environment approval gate. No fallback.
        let approved = match &scope.environment {
            Some(env_scope) => {
                let key = crate::cache_key(&project, env_scope, &resolved);
                let restore = lookup(key.clone()).await;
                Some(crate::CacheResolution { key, restore })
            }
            None => None,
        };
        if let Some(cache) = &mut spec.cache {
            if let Some((key, restore, fallback_key)) = own {
                cache.key = Some(key);
                cache.restore = restore;
                cache.fallback_key = fallback_key;
            }
            cache.approved = approved;
        }
    }

    /// Render a step's launch spec (ADR-0041, ADR-0076) with
    /// [`render_launch_spec`](crate::render::render_launch_spec), after its
    /// `skip_when` refusal ([`skip_when_launch_refusal`](crate::render::skip_when_launch_refusal)), returning
    /// the launchable spec — or the render error (`Ok(Err(_))`) when a
    /// reference is bad, which the caller turns into a *step* failure
    /// (fail-fast, not a scheduler error). A `DbError` (infra) propagates as
    /// `Err(_)` so it retries.
    ///
    /// Every launched step receives its inputs as `SCARAB_PARAM_<NAME>` env
    /// (ADR-0008): a Step written in the Pipeline file gets the Run's launch
    /// parameters, a library Step its own bound inputs. They are added after
    /// rendering, so a value holding `${{` reaches the step as text.
    async fn interpolate_spec(
        &self,
        run: &RunId,
        step: &StepId,
        spec: StepSpec,
    ) -> Result<Result<StepSpec, String>, SchedulerError> {
        // A Step with a `skip_when` launches only once its reach was decided
        // and did not skip it (ADR-0094 §4, §9).
        if let Some(why) = crate::render::skip_when_launch_refusal(self.db, run, step).await? {
            return Ok(Err(why));
        }
        Ok(crate::render::render_launch_spec(self.db, run, step, spec).await?)
    }
}

/// The failure cause of a Step whose consumed workspaces are gone
/// ([`RecordedOutputs::gone_of`](crate::inputs::RecordedOutputs::gone_of)):
/// which producers, and the recovery. A Rerun or Retry of this Step widens
/// to those producers (the rerun planner reads the same record), so the
/// cause says so.
fn gone_inputs_reason(gone: &[StepId]) -> String {
    let names: Vec<String> = gone.iter().map(|s| format!("`{}`", s.0)).collect();
    if let [one] = names.as_slice() {
        format!(
            "the workspace of {one} is gone (its snapshot was deleted), so this Step \
             would start without it; a Rerun or Retry of this Step runs {one} again first"
        )
    } else {
        let all = names.join(", ");
        format!(
            "the workspaces of {all} are gone (their snapshots were deleted), so this \
             Step would start without them; a Rerun or Retry of this Step runs them \
             again first"
        )
    }
}
