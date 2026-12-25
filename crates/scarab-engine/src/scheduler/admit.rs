//! Admission: starting a pending Run, promoting steps whose needs are met, and
//! claiming ready steps with a launch intent.

use super::gates::{only_gate_waits, ForkGates, ForkHold, GateHolds};
use super::reach_condition::SkipWhenStep;
use super::services::{current_service_take, shared_service_failures};
use super::*;

impl<'a> Scheduler<'a> {
    /// Admit ready work for `run` (leader-only) and emit launch intents.
    ///
    /// A leader deposed while it admits (its lease taken over after it was
    /// paused past the TTL) has its next fenced write refused with
    /// [`DbError::NotLeader`], and one whose fenced transaction hits its
    /// bound gets [`DbError::FenceTimeout`]; either way the leg ends quietly
    /// — no error, no failure streak — and the run is admitted next tick, by
    /// the new leader or by this one.
    pub async fn admit(&self, run: &RunId) -> Result<(), SchedulerError> {
        self.admit_leg(run).await.map(|_| ())
    }

    pub(super) async fn admit_leg(&self, run: &RunId) -> Result<Leg, SchedulerError> {
        let Some(term) = self.leader_term().await? else {
            return Ok(Leg::Done);
        };
        leader_leg(
            self.as_leader(term.clone())
                .admit_as_leader(&term, run)
                .await,
        )
    }

    async fn admit_as_leader(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
    ) -> Result<(), SchedulerError> {
        let status = self
            .db
            .run_status(run)
            .await?
            .ok_or_else(|| SchedulerError::RunNotFound(run.clone()))?;
        if status.is_terminal() {
            return Ok(());
        }
        // Start a Pending run — subject to its concurrency group (ADR-0011,
        // 0032). If another run keeps the group's slot (it is active, or it
        // ended and its step Pods are still being torn down), `queue` waits
        // (retry next tick) and `cancel-in-progress` cancels the holder
        // first (this run then acquires once the holder releases). A run that
        // has already started holds its slot, so we only gate on entry.
        //
        // Before the gate evaluation below: a run still queued has not begun,
        // so none of its gates may start a wait (and their clocks) yet.
        if status == RunStatus::Pending {
            // A Run a person reopened (a Rerun of one that never started,
            // ADR-0092) only queues: it cancels and replaces nothing, older
            // or newer, and waits for the slot.
            let reopened = self.db.run_reopen_generation(run).await? > 0;
            // Newest-wins (ADR-0011, 0032): this run auto-cancels older in-flight
            // runs sharing its supersede key. Deploy runs carry no key and so
            // never supersede or get superseded.
            // Each is marked replaced by this run first, so the runs list can
            // tell it from a run a person cancelled.
            // A run this cancel did not end (it had ended, or a person
            // cancelled it first) loses the mark again.
            let (superseded, replaceable) = if reopened {
                (Vec::new(), Vec::new())
            } else {
                (
                    self.db.superseded_by(run).await?,
                    self.db.replaceable_by(run).await?,
                )
            };
            for older in superseded {
                self.supersede(&older, run).await?;
            }
            // `replace-waiting` (ADR-0092): this run cancels every older run
            // of its group that also holds the policy and has not reached its
            // commit point; the rest it waits for, at the slot below.
            for older in replaceable {
                if self.replace(&older, run).await? == super::replace::ReplaceOutcome::Wait {
                    return Ok(()); // decided on a later pass
                }
            }
            // Backpressure + fairness (ADR-0011, 0032): hold the run Pending if
            // the global or its project's in-flight cap is reached. tick_all
            // admits in priority order, so scarce capacity goes to higher-
            // priority work first; the rest wait durably.
            if self.db.count_in_flight_runs(None).await? >= self.cfg.global_run_cap {
                return Ok(());
            }
            if let Some(cap) = self.cfg.project_run_cap {
                if let Some(project) = self.db.run_project(run).await? {
                    if self.db.count_running_runs(&project).await? >= cap {
                        return Ok(());
                    }
                }
            }
            if let Some((group, policy)) = self.db.run_concurrency(run).await? {
                if let Some(holder) = self.db.acquire_slot(leader, &group, run).await? {
                    // Only a holder that holds `cancel-in-progress` itself is
                    // cancelled: a governed or deploy Run stores it as
                    // `queue`, and so does a Run of fork code or one a comment
                    // started (ADR-0074 §2, ADR-0092 §1), whatever the newer
                    // Run's Pipeline says.
                    if policy == ConcurrencyPolicy::CancelInProgress
                        && !reopened
                        && self.db.run_concurrency(&holder).await?.map(|(_, p)| p)
                            == Some(ConcurrencyPolicy::CancelInProgress)
                    {
                        self.supersede(&holder, run).await?;
                    }
                    return Ok(()); // slot busy — wait for it to free
                }
            }
            if !self
                .transition_run(run, RunStatus::Pending, RunStatus::Running)
                .await?
            {
                return Ok(()); // a peer moved it first: the next pass decides
            }
        }

        // Per-gate waits (slice b, criterion 3) — evaluated whether the run is
        // Running or Suspended: every reached gate gets an Attempt whose
        // `started_at` is its own clock start, and each is checked against its
        // own timer / `gate.expires_after`. Before any promotion, so a gate
        // that resolves now unblocks (or Skips) its dependents this same pass.
        self.evaluate_waiting_gates(leader, run).await?;
        // The Run's Fork Run approval gates (ADR-0086 §9), read from its IR
        // at most once in this pass, and only while a gate has not Succeeded.
        let mut fork_gates = ForkGates::default();
        // A gate whose dependents have all finished can no longer change the
        // Run's outcome: it ends Skipped, so the Run settles now rather than
        // suspending on it. Before the suspend check below, which would
        // otherwise return early on that very wait.
        self.settle_unneeded_gates(run, &mut fork_gates).await?;

        // A suspended run is one whose only outstanding work is gate waits.
        // It reopens as soon as that stops being true — a gate resolved, a
        // rerun re-armed a sibling — and admission continues in this same
        // pass.
        if status == RunStatus::Suspended {
            let steps = self.db.steps_of_run(run).await?;
            if only_gate_waits(self.db, run, &steps, &mut fork_gates).await? {
                return Ok(());
            }
            if !self
                .transition_run(run, RunStatus::Suspended, RunStatus::Running)
                .await?
            {
                return Ok(()); // a peer moved it first: the next pass decides
            }
        }

        // Opt-in run budget (ADR-0047): active time only — gate-suspended time
        // never counts (a run suspended weeks on a gate is the wedge, not a
        // hang). Exhaustion cancels in-flight steps and fails the run. A gate
        // waiting while siblings still run DOES bill: the run is active.
        if self.enforce_run_budget(run).await? {
            return Ok(());
        }

        // Dependency-aware admission (ADR-0006, 0011): promote a Pending step to
        // Ready only once ALL its `needs` have Succeeded — emergent parallelism
        // falls out (steps with satisfied/empty needs promote together). If a
        // dependency reached a terminal non-success state it can never succeed,
        // so the dependent is Skipped and the run can settle rather than
        // deadlock (default all-success join, ADR-0023). Richer join policies
        // (all-complete / any-success) and gate/skip nuances are Slice 4.
        //
        // `seq` is the Run's intervention count in the same snapshot. Every
        // Step this pass moves names it: a Rerun or a Retry committed since
        // may have left that Step `Pending` and re-armed what it needs, and
        // the pass must then move nothing for reasons that no longer hold.
        let (seq, steps) = self.db.steps_with_rearm_seq(run).await?;
        // A need is met when it Succeeded or is an allowed failure.
        let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
        let deps_satisfied = |step: &StepRun| {
            step.needs
                .iter()
                .all(|d| by_id.get(d).is_some_and(|s| s.meets_needs()))
        };
        // What the gates hold in this snapshot: the same rule the suspend
        // check and `settle_unneeded_gates` read. A need that is a gate
        // Skipped as no longer needed is not dead: a Rerun re-armed a Step
        // behind it after this pass's settle, and the next pass puts the
        // gate back to Pending.
        let holds = GateHolds::new(&steps, fork_gates.of(self.db, run, &steps).await?)
            .reading_unneeded(self.db, run)
            .await?;
        let dep_dead = |step: &StepRun| holds.need_refused(step);

        // Gate pre-pass (ADR-0008): a waiting gate no longer suspends the whole
        // run — it holds only the steps that need it (they stay Pending because
        // the gate is not Succeeded), and the run suspends below only once
        // nothing else is runnable (slice b, criterion 3). A gate whose deps
        // can never succeed can never be approved, so skip it here: the
        // non-gate skip loop below `continue`s past gates, so without this a
        // dead-upstream gate lingers Pending, `advance` never sees an
        // all-terminal DAG, and the run hangs Running until its budget (a
        // liveness backstop) eventually fails it.
        for step in &steps {
            if step.status != StepStatus::Pending || !step.is_gate() {
                continue;
            }
            if dep_dead(step) {
                self.transition_step(
                    run,
                    &step.step,
                    seq,
                    StepStatus::Pending,
                    StepStatus::Skipped,
                )
                .await?;
            }
        }

        // Outputs recorded so far — the material for each step's input signature
        // (restart skip-if-unchanged, ADR-0027).
        //
        // The signature is built over each upstream's **content identity**, not
        // its snapshot root, and that distinction is the whole of git-bug
        // `945b1f4`: a root covers every file's mtime, so a producer re-running
        // writes identical bytes at a new wall clock and can never reproduce it.
        // Signing roots therefore always reports "changed" and nothing downstream
        // is ever skipped — skip-if-unchanged looked built and was dead.
        // `Db::step_output_identity` falls back to the root when a row carries no
        // identity, which cascades rather than falsely skipping.
        //
        // The map is named for what it holds: comparison digests, NOT snapshot
        // roots. The launch path further down builds its own from `step_output`,
        // because materializing a workspace needs the address.
        let mut signature_of: HashMap<StepId, String> = HashMap::new();
        for s in &steps {
            if let Some(id) = self.db.step_output_identity(run, &s.step).await? {
                signature_of.insert(s.step.clone(), id);
            }
        }

        // Shared-service readiness (ADR-0058): the current Take's service
        // statuses, for gating opt-in steps below. Cheap when there are none.
        let service_rows = self.db.run_services(run).await?;
        let svc_take = current_service_take(&service_rows);
        let service_status: HashMap<&str, crate::ServiceStatus> = service_rows
            .iter()
            .filter(|r| r.take == svc_take)
            .map(|r| (r.name.as_str(), r.status))
            .collect();
        // Why each failed service of this Take failed, read from the journal
        // the first time a Step fails on one, and at most once per pass.
        let mut service_failures: Option<BTreeMap<String, String>> = None;
        let no_failures = BTreeMap::new();
        // The allowed failures' pass-through, read on the first
        // promotion only.
        let mut through: Option<crate::PassThrough> = None;
        // The journal, for steps waiting for the Data Depot (GH 298): read
        // the first time a step whose last attempt never started comes up,
        // and at most once per pass.
        let mut journal: Option<Vec<EventKind>> = None;
        let pass_at = self.clock.now().await;
        // Each Step's `skip_when`, from the IR: read the first time a Step
        // is reached, and at most once per pass.
        let mut skip_whens: Option<HashMap<StepId, String>> = None;

        for step in &steps {
            if step.status != StepStatus::Pending || step.is_gate() {
                continue;
            }
            // Behind a Fork Run approval gate a Step starts only while every
            // such gate upstream of it has Succeeded, and is Skipped once one
            // was refused, as the shared-service hold reads it. Its own
            // `needs` can be met while such a gate waits again: a Rerun
            // re-arms the gate and the path to its own cascade, not a Step
            // on another branch that has not run yet.
            let hold = holds.fork_hold(&step.step);
            if hold == ForkHold::Refused {
                self.transition_step(
                    run,
                    &step.step,
                    seq,
                    StepStatus::Pending,
                    StepStatus::Skipped,
                )
                .await?;
                continue;
            }
            let gate_waits = hold == ForkHold::Waits;
            if deps_satisfied(step) && !gate_waits {
                // Its `skip_when` first (ADR-0094 §1), once per reach: before
                // the Data Depot wait, the shared-service check and
                // skip-if-unchanged. A condition with no value fails the
                // Step there, with no Attempt.
                let skip_when = match &skip_whens {
                    Some(m) => m,
                    None => skip_whens.insert(crate::render::skip_when_conditions(
                        self.db.run_ir(run).await?.as_ref(),
                    )),
                };
                if let Some(expr) = skip_when.get(&step.step) {
                    match self.reach_skip_when(leader, run, &step.step, expr).await? {
                        SkipWhenStep::Proceeds | SkipWhenStep::AsksAPerson => {}
                        SkipWhenStep::Leaves => continue,
                    }
                }
                // A step waiting for the Data Depot stays Pending until its
                // not-before time (GH 298). The time is in the journal, so
                // a restarted server keeps it; each pass checks it, as a
                // gate's timer is checked.
                let never_started = step.attempts.last().is_some_and(|a| {
                    a.failure
                        == Some(FailureKind::Infra {
                            never_started: true,
                        })
                });
                if never_started {
                    if journal.is_none() {
                        journal = Some(self.db.events(run).await?);
                    }
                    let events = journal.as_deref().unwrap_or_default();
                    if crate::DepotWait::of_step(events, &step.step).holds_at(pass_at) {
                        continue;
                    }
                }
                // Shared-service readiness gate (ADR-0058): a step that `uses:` a
                // service waits until that service is ready — a durable suspend,
                // per-step (never a whole-run suspend like a gate). A step with no
                // `uses:` never waits. Fail-closed: a service that is `Failed` —
                // whether it never came up (startup ready-timeout) or died after
                // being healthy (mid-run death) — fails its opt-in steps with an
                // unbound-dependency diagnostic. So does one of the current Take
                // that was torn down: nothing launches it again in this Take
                // (a Retry whose check ran before the settled Run's teardown
                // landed; only a Rerun births new ones).
                let uses = self
                    .db
                    .step_spec(run, &step.step)
                    .await?
                    .map(|s| s.uses)
                    .unwrap_or_default();
                if !uses.is_empty() {
                    let named = |status: crate::ServiceStatus| {
                        uses.iter()
                            .filter(|n| service_status.get(n.as_str()) == Some(&status))
                            .map(|n| format!("`{n}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let (failed, torn_down) = (
                        named(crate::ServiceStatus::Failed),
                        named(crate::ServiceStatus::TornDown),
                    );
                    if !failed.is_empty() || !torn_down.is_empty() {
                        let mut why = Vec::new();
                        if !failed.is_empty() {
                            // Each failed service with the reason its failure
                            // journalled, read on a failing move only.
                            if service_failures.is_none() {
                                service_failures = Some(shared_service_failures(
                                    &self.db.events(run).await?,
                                    svc_take,
                                ));
                            }
                            let reasons = service_failures.as_ref().unwrap_or(&no_failures);
                            let mut unknown = Vec::new();
                            for n in uses.iter().filter(|n| {
                                service_status.get(n.as_str())
                                    == Some(&crate::ServiceStatus::Failed)
                            }) {
                                match reasons.get(n) {
                                    Some(r) => {
                                        why.push(format!("shared service `{n}` failed: {r}"))
                                    }
                                    None => unknown.push(format!("`{n}`")),
                                }
                            }
                            if !unknown.is_empty() {
                                why.push(format!(
                                    "shared service(s) {} never became ready",
                                    unknown.join(", ")
                                ));
                            }
                        }
                        if !torn_down.is_empty() {
                            why.push(format!(
                                "shared service(s) {torn_down} were torn down; a Rerun starts new ones"
                            ));
                        }
                        let reason = format!("unbound dependency: {}", why.join("; "));
                        self.transition_step_with(
                            run,
                            &step.step,
                            seq,
                            StepStatus::Pending,
                            StepStatus::Failed,
                            vec![EventPayload::StepServicesUnready {
                                step: step.step.clone(),
                                reason,
                            }],
                        )
                        .await?;
                        continue;
                    }
                    let all_ready = uses.iter().all(|n| {
                        matches!(
                            service_status.get(n.as_str()),
                            Some(crate::ServiceStatus::Ready) | Some(crate::ServiceStatus::Running)
                        )
                    });
                    if !all_ready {
                        // Hold the step Pending — the durable readiness suspend.
                        continue;
                    }
                }
                // Skip-if-unchanged (ADR-0027): a re-armed step whose input
                // signature matches the one it last consumed, whose latest
                // Attempt succeeded, and which produced a content-addressed
                // output, is skipped — its prior output is carried forward
                // rather than recomputed, unless that output has expired and
                // must be made again (`must_remake_output`). The explicit restart
                // target has its stored signature cleared, so it always re-runs;
                // a side-effecting step (no output) has no stored output, so it
                // never skips.
                // Signature over the step's *consumed* inputs: its explicit
                // `inputs:` if declared, else all its needs (implicit default) —
                // resolved inside `input_signature`.
                let explicit_inputs = self.db.step_inputs(run, &step.step).await?;
                let through = match &mut through {
                    Some(t) => t,
                    None => through.insert(super::pass_through(self.db, run, &steps).await?),
                };
                let cur = crate::inputs::with_upstream_allowed_failures(
                    crate::input_signature(
                        &step.needs,
                        explicit_inputs.as_deref(),
                        &signature_of,
                        through,
                    ),
                    step,
                    &steps,
                );
                let prev = self.db.step_input(run, &step.step).await?;
                // Only a step whose latest Attempt succeeded: a step whose
                // last run failed (an allowed failure among them) holds the
                // output of an earlier success, which is not what its last
                // run made.
                let last_succeeded = step
                    .attempts
                    .last()
                    .is_some_and(|a| a.outcome == AttemptOutcome::Succeeded);
                let unchanged = last_succeeded
                    && signature_of.contains_key(&step.step)
                    && prev.as_deref() == Some(cur.as_str())
                    && !self.must_remake_output(run, step, &steps, through).await?;
                if let Some(prev) = prev.as_deref().filter(|_| unchanged) {
                    self.skip_unchanged(leader, run, &step.step, seq, prev)
                        .await?;
                } else {
                    // Will run: record the input it consumes and promote, as one
                    // fenced commit. A lost CAS is benign, as in
                    // `transition_step`: nothing is written.
                    let now = self.clock.now().await;
                    let promoted = [event(
                        run,
                        EventPayload::StepTransitioned {
                            step: step.step.clone(),
                            from: StepStatus::Pending,
                            to: StepStatus::Ready,
                        },
                        now,
                    )];
                    match self
                        .db
                        .promote_step(leader, run, &step.step, seq, &cur, &promoted)
                        .await
                    {
                        Ok(()) | Err(DbError::Conflict) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            } else if dep_dead(step) {
                self.transition_step(
                    run,
                    &step.step,
                    seq,
                    StepStatus::Pending,
                    StepStatus::Skipped,
                )
                .await?;
            }
        }

        // Claim ready steps (atomic ready→running) and launch each: its next
        // Attempt, `AttemptStarted` and launch intent commit in the claim's
        // own fenced transaction (git-bug 0f29112), so a leader deposed or
        // stopped here leaves every step `Ready` or fully launched — never
        // `Running` with no Attempt for the next leader to find.
        let now = self.clock.now().await;
        let mint = |claimed: &StepRun| -> Result<StepLaunch, DbError> {
            let n = claimed.attempts.len() + 1;
            let attempt = AttemptId(format!("a{n}"));
            let intent = LaunchIntent {
                run: claimed.run.0.clone(),
                step: claimed.step.0.clone(),
                attempt: attempt.0.clone(),
            };
            let payload = serde_json::to_value(&intent)
                .map_err(|e| DbError::Other(format!("launch intent payload: {e}")))?;
            Ok(StepLaunch {
                attempt: Attempt {
                    id: attempt.clone(),
                    started_at: now,
                    failure: None,
                    failure_detail: None,
                    outcome: AttemptOutcome::Running,
                    exit_code: None,
                    allowed_failure: false,
                },
                events: vec![event(
                    &claimed.run,
                    EventPayload::AttemptStarted {
                        step: claimed.step.clone(),
                        attempt: attempt.clone(),
                    },
                    now,
                )],
                outbox: vec![OutboxMessage {
                    id: crate::OutboxId(0),
                    run: claimed.run.clone(),
                    kind: LAUNCH_STEP.to_string(),
                    payload,
                    idempotency_key: launch_key(&claimed.run, &claimed.step, &attempt),
                    at: now,
                }],
            })
        };
        self.db
            .claim_ready_steps(leader, self.cfg.outbox_batch, &mint)
            .await?;

        // Suspend only when nothing else is runnable (slice b, criterion 3):
        // no step Ready/Running, and every outstanding step is a waiting gate
        // or behind one. Suspended time bills no budget; the next pass reopens
        // the run the moment a gate resolves.
        // `steps` is this pass's snapshot: with no Pending gate in it, nothing
        // can be waiting, so skip the re-read.
        let any_pending_gate = steps
            .iter()
            .any(|s| s.is_gate() && s.status == StepStatus::Pending);
        if !any_pending_gate {
            return Ok(());
        }
        let now_steps = self.db.steps_of_run(run).await?;
        if only_gate_waits(self.db, run, &now_steps, &mut fork_gates).await? {
            // Lost: a peer moved it first, and the next pass decides again.
            self.transition_run(run, RunStatus::Running, RunStatus::Suspended)
                .await?;
        }
        Ok(())
    }

    /// Whether `step`, whose inputs are unchanged, runs again because retention
    /// forgot its output's root (git-bug 12831fc) and there is nothing to carry
    /// forward. Only when that is of use to a step that has yet to run:
    ///
    /// - A step whose workspace nobody takes stays skipped. A deploy at the end
    ///   of a Run must not deploy an old commit again because its output
    ///   expired.
    /// - A step marked `deploy: true` stays skipped whoever takes its workspace.
    ///   A step that needs that workspace then fails before its launch, with the
    ///   deploy's name, and a person decides.
    /// - A step whose own inputs are gone stays skipped: it could not start.
    ///   They are gone because one of these rules skipped their producer. So a
    ///   green Run stays green behind a skipped deploy.
    ///
    /// The workspace is the only part of an output that expires with the root:
    /// results are rows of the step.
    async fn must_remake_output(
        &self,
        run: &RunId,
        step: &StepRun,
        steps: &[StepRun],
        through: &crate::PassThrough,
    ) -> Result<bool, SchedulerError> {
        if self.db.step_output(run, &step.step).await?.is_some() {
            return Ok(false);
        }
        if self.db.deploy_steps_of_run(run).await?.contains(&step.step) {
            return Ok(false);
        }
        let own = self.db.step_inputs(run, &step.step).await?;
        let own = crate::inputs::consumed_steps(&step.needs, own.as_deref(), through);
        let recorded = crate::inputs::RecordedOutputs::read(self.db, run, steps).await?;
        if !recorded.gone_of(&own).is_empty() {
            return Ok(false);
        }
        // A gate takes no workspace, and a step that is not `Pending` behind
        // this one stays skipped for the whole Run.
        for taker in steps
            .iter()
            .filter(|s| s.status == StepStatus::Pending && !s.is_gate())
        {
            let inputs = self.db.step_inputs(run, &taker.step).await?;
            if crate::inputs::consumed_steps(&taker.needs, inputs.as_deref(), through)
                .contains(&step.step)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
