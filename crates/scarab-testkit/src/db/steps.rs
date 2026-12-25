//! `impl StepStore for InMemoryDb`: steps, their Attempts and their
//! transitions.

use std::collections::HashMap;

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::StepStore;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, DbError, EventKind, FailureKind, OutboxMessage, RunId,
    StepId, StepRun, StepSpec, StepStatus, Timestamp,
};

use super::{
    attempt_order_key, mint_step_key, next_status_change, InMemoryDb, InMemoryState, StepRec,
};

impl InMemoryState {
    fn claim_ready_steps(
        &mut self,
        leader: &LeaderTerm,
        limit: u32,
        mint: scarab_engine::ports::MintLaunch<'_>,
    ) -> Result<Vec<StepRun>, DbError> {
        // One lock = the postgres fenced transaction: the fence, the claim and
        // every claimed step's launch (git-bug 0f29112). Every launch is built
        // and checked before the first mutation, so a failure claims nothing.
        self.holds_leader_term(leader)?;
        // Deterministic order for tests.
        let mut keys: Vec<(RunId, StepId)> = self
            .steps
            .iter()
            .filter(|(_, r)| r.status == Some(StepStatus::Ready))
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort_by(|a, b| {
            (a.0 .0.as_str(), a.1 .0.as_str()).cmp(&(b.0 .0.as_str(), b.1 .0.as_str()))
        });
        let mut claimed = Vec::new();
        let mut launches = Vec::new();
        for key in keys.into_iter().take(limit as usize) {
            let rec = &self.steps[&key];
            let mut attempts = rec.attempts.clone();
            attempts.sort_by_key(attempt_order_key);
            let step = StepRun {
                run: key.0.clone(),
                step: key.1.clone(),
                status: StepStatus::Running,
                attempts,
                needs: rec.needs.clone(),
                gate_kind: rec.gate_kind.clone(),
                check_lane: rec.check_lane(),
                key: Some(rec.key.clone()),
            };
            launches.push(mint(&step)?);
            claimed.push(step);
        }
        let events: Vec<EventKind> = launches.iter().flat_map(|l| l.events.clone()).collect();
        self.take_event_append_failure(&events)?;
        for (step, launch) in claimed.iter().zip(launches) {
            let rec = self
                .steps
                .get_mut(&(step.run.clone(), step.step.clone()))
                .expect("read above");
            rec.set_status(StepStatus::Running);
            if !rec.attempts.iter().any(|a| a.id == launch.attempt.id) {
                rec.attempts.push(launch.attempt);
            }
            self.events.extend(launch.events);
            for msg in &launch.outbox {
                self.enqueue_outbox(msg);
            }
        }
        Ok(claimed)
    }

    fn create_step_run(
        &mut self,
        run: &RunId,
        step: &StepId,
        spec: Option<&StepSpec>,
        needs: &[StepId],
        _at: Timestamp,
    ) -> Result<(), DbError> {
        // A step row made again keeps its key, as the row's key never changes.
        let key = match self.steps.get(&(run.clone(), step.clone())) {
            Some(rec) => rec.key.clone(),
            None => mint_step_key(&self.steps, run),
        };
        self.steps.insert(
            (run.clone(), step.clone()),
            StepRec {
                key,
                status: Some(StepStatus::Pending),
                spec: spec.cloned(),
                needs: needs.to_vec(),
                attempts: Vec::new(),
                output: None,
                output_identity: None,
                results: Default::default(),
                input: None,
                gate_kind: None,
                gate_timer_seconds: None,
                explicit_inputs: None,
                evidence_attempt: None,
                gate_releaser: None,
                gate_connections: None,
                status_changed: next_status_change(),
            },
        );
        Ok(())
    }

    fn promote_step(
        &mut self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        // One lock = the postgres fenced transaction.
        self.holds_leader_term(leader)?;
        self.holds_rearm_seq(run, rearm_seq)?;
        self.check_step_transition(run, step, StepStatus::Pending)?;
        self.take_event_append_failure(events)?;
        let rec = self
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above");
        rec.set_status(StepStatus::Ready);
        rec.input = Some(signature.to_string());
        self.events.extend(events.iter().cloned());
        Ok(())
    }

    fn skip_unchanged_step(
        &mut self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        // One lock = the postgres fenced transaction.
        self.holds_leader_term(leader)?;
        self.holds_rearm_seq(run, rearm_seq)?;
        self.check_step_transition(run, step, StepStatus::Pending)?;
        let rec = self
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above");
        if rec.input.as_deref() != Some(signature) {
            return Err(DbError::Conflict);
        }
        self.take_event_append_failure(events)?;
        self.steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above")
            .set_status(StepStatus::Succeeded);
        self.events.extend(events.iter().cloned());
        Ok(())
    }

    pub(super) fn steps_of_run(&self, run: &RunId) -> Result<Vec<StepRun>, DbError> {
        if self.poisoned_runs.contains(run) {
            return Err(DbError::Other(format!(
                "injected: run {} is poisoned (advance leg)",
                run.0
            )));
        }
        let mut out: Vec<StepRun> = self
            .steps
            .iter()
            .filter(|((r, _), _)| r == run)
            .filter_map(|((r, s), rec)| {
                rec.status.map(|status| {
                    let mut attempts = rec.attempts.clone();
                    attempts.sort_by_key(attempt_order_key);
                    StepRun {
                        run: r.clone(),
                        step: s.clone(),
                        status,
                        attempts,
                        needs: rec.needs.clone(),
                        gate_kind: rec.gate_kind.clone(),
                        check_lane: rec.check_lane(),
                        key: Some(rec.key.clone()),
                    }
                })
            })
            .collect();
        out.sort_by(|a, b| a.step.0.cmp(&b.step.0));
        Ok(out)
    }

    fn step_key(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .map(|rec| rec.key.clone()))
    }

    fn step_by_key(&self, run: &RunId, key: &str) -> Result<Option<StepId>, DbError> {
        Ok(self
            .steps
            .iter()
            .find(|((r, _), rec)| r == run && rec.key == key)
            .map(|((_, s), _)| s.clone()))
    }

    fn step_spec(&self, run: &RunId, step: &StepId) -> Result<Option<StepSpec>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.spec.clone())
            .map(|spec| StepSpec {
                org: self.run_tenant.get(run).map(|(org, _)| org.clone()),
                ..spec
            }))
    }

    fn record_step_transition(
        &mut self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
    ) -> Result<(), DbError> {
        self.check_step_transition(run, step, from)?;
        self.steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above")
            .set_status(to);
        Ok(())
    }

    fn commit_step_transition(
        &mut self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
        frontier: scarab_engine::AttemptFrontier<'_>,
        rearm_seq: Option<u64>,
        stamp: Option<(&AttemptId, &scarab_engine::AttemptStamp)>,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        // One lock = the Postgres transaction: every check (including the
        // crash injector) runs before the first mutation, so a failure leaves
        // nothing behind.
        if let Some(seq) = rearm_seq {
            self.holds_rearm_seq(run, seq)?;
        }
        self.check_step_transition(run, step, from)?;
        // The frontier (red team R2-E3) — the Postgres latest-attempt read.
        if let scarab_engine::AttemptFrontier::Is(expected) = frontier {
            let latest = self
                .steps
                .get(&(run.clone(), step.clone()))
                .and_then(|rec| rec.attempts.iter().max_by_key(|a| attempt_order_key(a)))
                .map(|a| a.id.clone());
            if latest.as_ref() != expected {
                return Err(DbError::Conflict);
            }
        }
        self.take_event_append_failure(events)?;
        self.steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above")
            .set_status(to);
        if let Some((attempt, stamp)) = stamp {
            self.stamp_attempt(run, step, attempt, stamp);
        }
        self.events.extend(events.iter().cloned());
        for msg in outbox {
            self.enqueue_outbox(msg);
        }
        Ok(())
    }

    /// [`StepStore::decide_skip_when`] under the caller's lock.
    #[allow(clippy::too_many_arguments)] // the port's arguments
    fn decide_skip_when(
        &mut self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        frontier: Option<&AttemptId>,
        to: StepStatus,
        events: &[EventKind],
    ) -> Result<bool, DbError> {
        // One lock = the Postgres transaction.
        self.holds_leader_term(leader)?;
        if self.rearm_seq(run) != rearm_seq {
            return Ok(false);
        }
        let Some(rec) = self.steps.get(&(run.clone(), step.clone())) else {
            return Ok(false);
        };
        let latest = rec
            .attempts
            .iter()
            .max_by_key(|a| attempt_order_key(a))
            .map(|a| &a.id);
        if rec.status != Some(StepStatus::Pending) || latest != frontier {
            return Ok(false);
        }
        self.take_event_append_failure(events)?;
        if to != StepStatus::Pending {
            self.steps
                .get_mut(&(run.clone(), step.clone()))
                .expect("checked above")
                .set_status(to);
        }
        self.events.extend(events.iter().cloned());
        Ok(true)
    }

    fn record_attempt(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &Attempt,
    ) -> Result<(), DbError> {
        let rec = self.steps.entry((run.clone(), step.clone())).or_default();
        // Idempotent AND non-downgrading on the attempt id (mirrors the postgres
        // `ON CONFLICT ... DO NOTHING`). `record_attempt` mints a FRESH Running
        // row at launch/adoption; a re-drive for an id that already exists must
        // NOT overwrite evidence a later `set_attempt_failure`/
        // `set_attempt_outcome` recorded — overwriting would reset a real
        // Failed/Superseded/Cancelled verdict back to Running/None. The row
        // exists ⇒ keep it untouched.
        if !rec.attempts.iter().any(|a| a.id == attempt.id) {
            rec.attempts.push(attempt.clone());
        }
        Ok(())
    }

    fn attempts_of_step(&self, run: &RunId, step: &StepId) -> Result<Vec<Attempt>, DbError> {
        let mut attempts = self
            .steps
            .get(&(run.clone(), step.clone()))
            .map(|rec| rec.attempts.clone())
            .unwrap_or_default();
        attempts.sort_by_key(attempt_order_key);
        Ok(attempts)
    }

    fn set_attempt_handle(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &str,
    ) -> Result<(), DbError> {
        self.attempt_handles.insert(
            (run.clone(), step.clone(), attempt.clone()),
            handle.to_string(),
        );
        Ok(())
    }

    fn attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        Ok(self
            .attempt_handles
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .cloned())
    }

    fn mark_attempt_execution_started(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        at: Timestamp,
    ) -> Result<Timestamp, DbError> {
        Ok(*self
            .attempt_execution_started
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_insert(at))
    }

    fn attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Timestamp>, DbError> {
        Ok(self
            .attempt_execution_started
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .copied())
    }

    fn set_attempt_failure(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: FailureKind,
        detail: Option<&str>,
        exit_code: Option<i32>,
    ) -> Result<(), DbError> {
        // A self-inflicted teardown `Lost` must not clobber a terminal-by-
        // intent outcome — the guard lives in `InMemoryState::stamp_attempt`.
        self.stamp_attempt(
            run,
            step,
            attempt,
            &scarab_engine::AttemptStamp::Failure {
                kind: failure,
                detail: detail.map(str::to_string),
                exit_code,
                allowed: false,
            },
        );
        Ok(())
    }

    fn set_attempt_outcome(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
    ) -> Result<(), DbError> {
        // Defense in depth (mirrors `set_attempt_failure`): a terminal-by-
        // intent outcome (`Superseded`/`Cancelled`) is never overwritten by a
        // later observation — the guard lives in `InMemoryState::stamp_attempt`.
        self.stamp_attempt(
            run,
            step,
            attempt,
            &scarab_engine::AttemptStamp::Outcome(outcome),
        );
        Ok(())
    }

    fn close_running_attempt(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
        event: Option<&EventKind>,
    ) -> Result<bool, DbError> {
        if matches!(&self.gate_resolve_race, Some((s, _)) if s == step) {
            let (_, at) = self.gate_resolve_race.take().unwrap();
            self.resolve_gate_wait(run, step, &released_at(at));
        }
        let Some(a) = self
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .and_then(|rec| rec.attempts.iter_mut().find(|a| &a.id == attempt))
            .filter(|a| a.outcome == AttemptOutcome::Running)
        else {
            return Ok(false);
        };
        a.outcome = outcome;
        if let Some(e) = event {
            self.events.push(e.clone());
        }
        Ok(true)
    }
}

#[async_trait]
impl StepStore for InMemoryDb {
    async fn claim_ready_steps(
        &self,
        leader: &LeaderTerm,
        limit: u32,
        mint: scarab_engine::ports::MintLaunch<'_>,
    ) -> Result<Vec<StepRun>, DbError> {
        self.state().claim_ready_steps(leader, limit, mint)
    }

    async fn create_step_run(
        &self,
        run: &RunId,
        step: &StepId,
        spec: Option<&StepSpec>,
        needs: &[StepId],
        _at: Timestamp,
    ) -> Result<(), DbError> {
        self.state().create_step_run(run, step, spec, needs, _at)
    }

    async fn promote_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        self.interleave_point("promote_step").await;
        self.state()
            .promote_step(leader, run, step, rearm_seq, signature, events)
    }

    async fn skip_unchanged_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        self.interleave_point("skip_unchanged_step").await;
        self.state()
            .skip_unchanged_step(leader, run, step, rearm_seq, signature, events)
    }

    async fn steps_of_run(&self, run: &RunId) -> Result<Vec<StepRun>, DbError> {
        self.interleave_point("steps_of_run").await;
        self.state().steps_of_run(run)
    }

    async fn steps_with_rearm_seq(&self, run: &RunId) -> Result<(u64, Vec<StepRun>), DbError> {
        self.interleave_point("steps_of_run").await;
        // One lock = the one statement of the Postgres read.
        let state = self.state();
        Ok((state.rearm_seq(run), state.steps_of_run(run)?))
    }

    async fn step_key(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        self.state().step_key(run, step)
    }

    async fn step_by_key(&self, run: &RunId, key: &str) -> Result<Option<StepId>, DbError> {
        self.state().step_by_key(run, key)
    }

    async fn steps_of_runs(&self, runs: &[RunId]) -> Result<HashMap<RunId, Vec<StepRun>>, DbError> {
        let mut out = HashMap::new();
        for run in runs {
            let steps = self.steps_of_run(run).await?;
            if !steps.is_empty() {
                out.insert(run.clone(), steps);
            }
        }
        Ok(out)
    }

    async fn step_spec(&self, run: &RunId, step: &StepId) -> Result<Option<StepSpec>, DbError> {
        *self
            .spec_reads
            .lock()
            .unwrap()
            .entry((run.clone(), step.clone()))
            .or_default() += 1;
        self.state().step_spec(run, step)
    }

    async fn record_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
    ) -> Result<(), DbError> {
        self.state().record_step_transition(run, step, from, to)
    }

    async fn commit_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
        frontier: scarab_engine::AttemptFrontier<'_>,
        rearm_seq: Option<u64>,
        stamp: Option<(&AttemptId, &scarab_engine::AttemptStamp)>,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        self.interleave_point("commit_step_transition").await;
        self.state().commit_step_transition(
            run, step, from, to, frontier, rearm_seq, stamp, events, outbox,
        )
    }

    async fn decide_skip_when(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        frontier: Option<&AttemptId>,
        to: StepStatus,
        events: &[EventKind],
    ) -> Result<bool, DbError> {
        self.state()
            .decide_skip_when(leader, run, step, rearm_seq, frontier, to, events)
    }

    async fn record_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &Attempt,
    ) -> Result<(), DbError> {
        self.state().record_attempt(run, step, attempt)
    }

    async fn attempts_of_step(&self, run: &RunId, step: &StepId) -> Result<Vec<Attempt>, DbError> {
        self.state().attempts_of_step(run, step)
    }

    async fn set_attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &str,
    ) -> Result<(), DbError> {
        self.interleave_point("set_attempt_handle").await;
        self.state().set_attempt_handle(run, step, attempt, handle)
    }

    async fn attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        self.state().attempt_handle(run, step, attempt)
    }

    async fn mark_attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        at: Timestamp,
    ) -> Result<Timestamp, DbError> {
        self.state()
            .mark_attempt_execution_started(run, step, attempt, at)
    }

    async fn attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Timestamp>, DbError> {
        self.state().attempt_execution_started(run, step, attempt)
    }

    async fn set_attempt_failure(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: FailureKind,
        detail: Option<&str>,
        exit_code: Option<i32>,
    ) -> Result<(), DbError> {
        self.state()
            .set_attempt_failure(run, step, attempt, failure, detail, exit_code)
    }

    async fn set_attempt_outcome(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
    ) -> Result<(), DbError> {
        self.state()
            .set_attempt_outcome(run, step, attempt, outcome)
    }

    async fn close_running_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
        event: Option<&EventKind>,
    ) -> Result<bool, DbError> {
        self.state()
            .close_running_attempt(run, step, attempt, outcome, event)
    }
}

/// The release the [`InMemoryDb::arm_gate_resolve_race`] seam lands at `at`:
/// a pass, unfenced.
///
/// [`InMemoryDb::arm_gate_resolve_race`]: super::InMemoryDb::arm_gate_resolve_race
pub(super) fn released_at(at: Timestamp) -> scarab_engine::GateResolution {
    scarab_engine::GateResolution {
        passed: true,
        reason: "released".to_string(),
        expired: false,
        by: None,
        via: None,
        fence: None,
        legacy_started_at: at,
        at,
        outputs: None,
        condition: None,
    }
}
