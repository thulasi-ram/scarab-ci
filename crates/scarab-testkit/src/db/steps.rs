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
    attempt_order_key, check_step_transition_locked, enqueue_outbox_locked, holds_leader_term,
    mint_step_key, next_status_change, resolve_gate_wait_locked, stamp_attempt_locked,
    take_event_append_failure, InMemoryDb, StepRec,
};

#[async_trait]
impl StepStore for InMemoryDb {
    async fn claim_ready_steps(
        &self,
        leader: &LeaderTerm,
        limit: u32,
        mint: scarab_engine::ports::MintLaunch<'_>,
    ) -> Result<Vec<StepRun>, DbError> {
        // One lock = the postgres fenced transaction: the fence, the claim and
        // every claimed step's launch (git-bug 0f29112). Every launch is built
        // and checked before the first mutation, so a failure claims nothing.
        let mut st = self.state.lock().unwrap();
        holds_leader_term(&st, leader)?;
        // Deterministic order for tests.
        let mut keys: Vec<(RunId, StepId)> = st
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
            let rec = &st.steps[&key];
            let mut attempts = rec.attempts.clone();
            attempts.sort_by_key(attempt_order_key);
            let step = StepRun {
                run: key.0.clone(),
                step: key.1.clone(),
                status: StepStatus::Running,
                attempts,
                needs: rec.needs.clone(),
                gate_kind: rec.gate_kind.clone(),
                key: Some(rec.key.clone()),
            };
            launches.push(mint(&step)?);
            claimed.push(step);
        }
        let events: Vec<EventKind> = launches.iter().flat_map(|l| l.events.clone()).collect();
        take_event_append_failure(&mut st, &events)?;
        for (step, launch) in claimed.iter().zip(launches) {
            let rec = st
                .steps
                .get_mut(&(step.run.clone(), step.step.clone()))
                .expect("read above");
            rec.set_status(StepStatus::Running);
            if !rec.attempts.iter().any(|a| a.id == launch.attempt.id) {
                rec.attempts.push(launch.attempt);
            }
            st.events.extend(launch.events);
            for msg in &launch.outbox {
                enqueue_outbox_locked(&mut st, msg);
            }
        }
        Ok(claimed)
    }

    async fn create_step_run(
        &self,
        run: &RunId,
        step: &StepId,
        spec: Option<&StepSpec>,
        needs: &[StepId],
        _at: Timestamp,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        // A step row made again keeps its key, as the row's key never changes.
        let key = match st.steps.get(&(run.clone(), step.clone())) {
            Some(rec) => rec.key.clone(),
            None => mint_step_key(&st.steps, run),
        };
        st.steps.insert(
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
                status_changed: next_status_change(),
            },
        );
        Ok(())
    }

    async fn promote_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        // One lock = the postgres fenced transaction.
        let mut st = self.state.lock().unwrap();
        holds_leader_term(&st, leader)?;
        check_step_transition_locked(&mut st, run, step, StepStatus::Pending)?;
        take_event_append_failure(&mut st, events)?;
        let rec = st
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above");
        rec.set_status(StepStatus::Ready);
        rec.input = Some(signature.to_string());
        st.events.extend(events.iter().cloned());
        Ok(())
    }

    async fn steps_of_run(&self, run: &RunId) -> Result<Vec<StepRun>, DbError> {
        let st = self.state.lock().unwrap();
        if st.poisoned_runs.contains(run) {
            return Err(DbError::Other(format!(
                "injected: run {} is poisoned (advance leg)",
                run.0
            )));
        }
        let mut out: Vec<StepRun> = st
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
                        key: Some(rec.key.clone()),
                    }
                })
            })
            .collect();
        out.sort_by(|a, b| a.step.0.cmp(&b.step.0));
        Ok(out)
    }

    async fn step_key(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .steps
            .get(&(run.clone(), step.clone()))
            .map(|rec| rec.key.clone()))
    }

    async fn step_by_key(&self, run: &RunId, key: &str) -> Result<Option<StepId>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .steps
            .iter()
            .find(|((r, _), rec)| r == run && rec.key == key)
            .map(|((_, s), _)| s.clone()))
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
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.spec.clone()))
    }

    async fn record_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        check_step_transition_locked(&mut st, run, step, from)?;
        st.steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above")
            .set_status(to);
        Ok(())
    }

    async fn commit_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
        frontier: scarab_engine::AttemptFrontier<'_>,
        stamp: Option<(&AttemptId, &scarab_engine::AttemptStamp)>,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        self.interleave_point("commit_step_transition").await;
        // One lock = the Postgres transaction: every check (including the
        // crash injector) runs before the first mutation, so a failure leaves
        // nothing behind.
        let mut st = self.state.lock().unwrap();
        check_step_transition_locked(&mut st, run, step, from)?;
        // The frontier (red team R2-E3) — the Postgres latest-attempt read.
        if let scarab_engine::AttemptFrontier::Is(expected) = frontier {
            let latest = st
                .steps
                .get(&(run.clone(), step.clone()))
                .and_then(|rec| rec.attempts.iter().max_by_key(|a| attempt_order_key(a)))
                .map(|a| a.id.clone());
            if latest.as_ref() != expected {
                return Err(DbError::Conflict);
            }
        }
        take_event_append_failure(&mut st, events)?;
        st.steps
            .get_mut(&(run.clone(), step.clone()))
            .expect("checked above")
            .set_status(to);
        if let Some((attempt, stamp)) = stamp {
            stamp_attempt_locked(&mut st, run, step, attempt, stamp);
        }
        st.events.extend(events.iter().cloned());
        for msg in outbox {
            enqueue_outbox_locked(&mut st, msg);
        }
        Ok(())
    }

    async fn record_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &Attempt,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        let rec = st.steps.entry((run.clone(), step.clone())).or_default();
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

    async fn attempts_of_step(&self, run: &RunId, step: &StepId) -> Result<Vec<Attempt>, DbError> {
        let st = self.state.lock().unwrap();
        let mut attempts = st
            .steps
            .get(&(run.clone(), step.clone()))
            .map(|rec| rec.attempts.clone())
            .unwrap_or_default();
        attempts.sort_by_key(attempt_order_key);
        Ok(attempts)
    }

    async fn set_attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &str,
    ) -> Result<(), DbError> {
        self.state.lock().unwrap().attempt_handles.insert(
            (run.clone(), step.clone(), attempt.clone()),
            handle.to_string(),
        );
        Ok(())
    }

    async fn attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .attempt_handles
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .cloned())
    }

    async fn mark_attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        at: Timestamp,
    ) -> Result<Timestamp, DbError> {
        Ok(*self
            .state
            .lock()
            .unwrap()
            .attempt_execution_started
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_insert(at))
    }

    async fn attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Timestamp>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .attempt_execution_started
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .copied())
    }

    async fn set_attempt_failure(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: FailureKind,
        detail: Option<&str>,
    ) -> Result<(), DbError> {
        // A self-inflicted teardown `Lost` must not clobber a terminal-by-
        // intent outcome — the guard lives in `stamp_attempt_locked`.
        let mut st = self.state.lock().unwrap();
        stamp_attempt_locked(
            &mut st,
            run,
            step,
            attempt,
            &scarab_engine::AttemptStamp::Failure {
                kind: failure,
                detail: detail.map(str::to_string),
            },
        );
        Ok(())
    }

    async fn set_attempt_outcome(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
    ) -> Result<(), DbError> {
        // Defense in depth (mirrors `set_attempt_failure`): a terminal-by-
        // intent outcome (`Superseded`/`Cancelled`) is never overwritten by a
        // later observation — the guard lives in `stamp_attempt_locked`.
        let mut st = self.state.lock().unwrap();
        stamp_attempt_locked(
            &mut st,
            run,
            step,
            attempt,
            &scarab_engine::AttemptStamp::Outcome(outcome),
        );
        Ok(())
    }

    async fn close_running_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
        event: Option<&EventKind>,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        if matches!(&st.gate_resolve_race, Some((s, _)) if s == step) {
            let (_, at) = st.gate_resolve_race.take().unwrap();
            let release = scarab_engine::GateResolution {
                passed: true,
                reason: "released".to_string(),
                expired: false,
                by: None,
                via: None,
                fence: None,
                legacy_started_at: at,
                at,
                outputs: None,
            };
            resolve_gate_wait_locked(&mut st, run, step, &release);
        }
        let Some(a) = st
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .and_then(|rec| rec.attempts.iter_mut().find(|a| &a.id == attempt))
            .filter(|a| a.outcome == AttemptOutcome::Running)
        else {
            return Ok(false);
        };
        a.outcome = outcome;
        if let Some(e) = event {
            st.events.push(e.clone());
        }
        Ok(true)
    }
}
