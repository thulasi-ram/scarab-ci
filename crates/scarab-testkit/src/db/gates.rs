//! `impl GateStore for InMemoryDb`: gate steps, their releasers and their
//! waits.

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::GateStore;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, DbError, EventKind, RunId, StepId, StepStatus, Timestamp,
};

use super::{
    attempt_number, attempt_order_key, holds_leader_term, resolve_gate_wait_locked, InMemoryDb,
};

#[async_trait]
impl GateStore for InMemoryDb {
    async fn set_step_gate(
        &self,
        run: &RunId,
        step: &StepId,
        kind: &str,
        timer_seconds: Option<i64>,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) {
            rec.gate_kind = Some(kind.to_string());
            rec.gate_timer_seconds = timer_seconds;
        }
        Ok(())
    }

    async fn gate_timer_seconds(&self, run: &RunId, step: &StepId) -> Result<Option<i64>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.gate_timer_seconds))
    }

    async fn set_gate_releaser(
        &self,
        run: &RunId,
        step: &StepId,
        releaser: &str,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) {
            rec.gate_releaser = Some(releaser.to_string());
        }
        Ok(())
    }

    async fn gate_releaser(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.gate_releaser.clone()))
    }

    async fn set_gate_wait_inputs(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        inputs: &serde_json::Value,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        holds_leader_term(&st, leader)?;
        let running = st
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.attempts.iter().find(|a| &a.id == attempt))
            .is_some_and(|a| a.outcome == AttemptOutcome::Running);
        let key = (run.clone(), step.clone(), attempt.clone());
        if !running || st.gate_inputs.contains_key(&key) {
            return Ok(false);
        }
        st.gate_inputs.insert(key, inputs.clone());
        Ok(true)
    }

    async fn gate_wait_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .gate_inputs
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .cloned())
    }

    async fn set_gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        note: &str,
        at: Timestamp,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        let running = st
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.attempts.iter().find(|a| &a.id == attempt))
            .is_some_and(|a| a.outcome == AttemptOutcome::Running);
        if running {
            st.gate_notes.insert(
                (run.clone(), step.clone(), attempt.clone()),
                (note.to_string(), at),
            );
        }
        Ok(running)
    }

    async fn gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<(String, Timestamp)>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .gate_notes
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .cloned())
    }

    async fn pending_plugin_gates(
        &self,
        org: &str,
        releaser: &str,
        after: Option<&scarab_engine::PendingGateKey>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PendingGateWait>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<scarab_engine::PendingGateWait> = Vec::new();
        for ((run, step), rec) in &st.steps {
            if st.run_tenant.get(run).map(|(o, _)| o.as_str()) != Some(org)
                || rec.gate_kind.as_deref() != Some("plugin")
                || rec.gate_releaser.as_deref() != Some(releaser)
                || rec.status != Some(StepStatus::Pending)
            {
                continue;
            }
            for a in rec
                .attempts
                .iter()
                .filter(|a| a.outcome == AttemptOutcome::Running)
            {
                let Some(inputs) = st
                    .gate_inputs
                    .get(&(run.clone(), step.clone(), a.id.clone()))
                else {
                    continue;
                };
                out.push(scarab_engine::PendingGateWait {
                    run: run.clone(),
                    step: step.clone(),
                    attempt: a.id.clone(),
                    started_at: a.started_at,
                    inputs: inputs.clone(),
                });
            }
        }
        out.sort_by_key(|w| w.key());
        Ok(out
            .into_iter()
            .filter(|w| after.is_none_or(|k| &w.key() > k))
            .take(limit as usize)
            .collect())
    }

    async fn open_gate_wait(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        started_at: Timestamp,
        at: Timestamp,
    ) -> Result<Option<Attempt>, DbError> {
        // One lock = the Postgres transaction with the step row locked.
        let mut st = self.state.lock().unwrap();
        holds_leader_term(&st, leader)?;
        let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) else {
            return Ok(None);
        };
        if rec.status != Some(StepStatus::Pending) {
            return Ok(None);
        }
        rec.attempts.sort_by_key(attempt_order_key);
        if let Some(open) = rec
            .attempts
            .last()
            .filter(|a| a.outcome == AttemptOutcome::Running)
        {
            return Ok(Some(open.clone()));
        }
        let n = rec.attempts.iter().map(attempt_number).max().unwrap_or(0) + 1;
        let attempt = Attempt {
            id: AttemptId(format!("a{n}")),
            started_at: Timestamp(started_at.0.min(at.0)),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
        };
        rec.attempts.push(attempt.clone());
        st.events.push(EventKind {
            version: scarab_engine::EVENT_VERSION,
            run: run.clone(),
            kind: scarab_engine::EventPayload::AttemptStarted {
                step: step.clone(),
                attempt: attempt.id.clone(),
            },
            at,
        });
        Ok(Some(attempt))
    }

    async fn resolve_gate_wait(
        &self,
        run: &RunId,
        step: &StepId,
        res: &scarab_engine::GateResolution,
    ) -> Result<Option<AttemptId>, DbError> {
        let mut st = self.state.lock().unwrap();
        Ok(resolve_gate_wait_locked(&mut st, run, step, res))
    }
}
