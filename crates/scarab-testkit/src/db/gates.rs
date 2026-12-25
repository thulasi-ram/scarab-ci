//! `impl GateStore for InMemoryDb`: gate steps, their releasers and their
//! waits.

use std::collections::BTreeMap;

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::GateStore;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, DbError, EventKind, RunId, RunStatus, StepId, StepStatus,
    Timestamp,
};

use super::{attempt_number, attempt_order_key, InMemoryDb, InMemoryState};

impl InMemoryState {
    fn set_step_gate(
        &mut self,
        run: &RunId,
        step: &StepId,
        kind: &str,
        timer_seconds: Option<i64>,
    ) -> Result<(), DbError> {
        if let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) {
            rec.gate_kind = Some(kind.to_string());
            rec.gate_timer_seconds = timer_seconds;
        }
        Ok(())
    }

    fn gate_timer_seconds(&self, run: &RunId, step: &StepId) -> Result<Option<i64>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.gate_timer_seconds))
    }

    fn set_gate_releaser(
        &mut self,
        run: &RunId,
        step: &StepId,
        releaser: &str,
        connections: Option<&BTreeMap<String, String>>,
    ) -> Result<(), DbError> {
        if let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) {
            rec.gate_releaser = Some(releaser.to_string());
            rec.gate_connections = connections.cloned();
        }
        Ok(())
    }

    fn gate_releaser(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.gate_releaser.clone()))
    }

    fn gate_connections(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<BTreeMap<String, String>>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.gate_connections.clone()))
    }

    fn set_gate_wait_inputs(
        &mut self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        inputs: &serde_json::Value,
    ) -> Result<bool, DbError> {
        self.holds_leader_term(leader)?;
        let running = self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.attempts.iter().find(|a| &a.id == attempt))
            .is_some_and(|a| a.outcome == AttemptOutcome::Running);
        let key = (run.clone(), step.clone(), attempt.clone());
        if !running || self.gate_inputs.contains_key(&key) {
            return Ok(false);
        }
        self.gate_inputs.insert(key, inputs.clone());
        Ok(true)
    }

    fn gate_wait_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self
            .gate_inputs
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .cloned())
    }

    fn set_gate_wait_note(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        note: &str,
        at: Timestamp,
    ) -> Result<bool, DbError> {
        let running = self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.attempts.iter().find(|a| &a.id == attempt))
            .is_some_and(|a| a.outcome == AttemptOutcome::Running);
        if running {
            self.gate_notes.insert(
                (run.clone(), step.clone(), attempt.clone()),
                (note.to_string(), at),
            );
        }
        Ok(running)
    }

    fn append_on_open_wait(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        event: &EventKind,
    ) -> Result<bool, DbError> {
        let open = self
            .steps
            .get(&(run.clone(), step.clone()))
            .filter(|r| r.status == Some(StepStatus::Pending))
            .and_then(|r| r.attempts.iter().find(|a| &a.id == attempt))
            .is_some_and(|a| a.outcome == AttemptOutcome::Running);
        if open {
            self.take_event_append_failure(std::slice::from_ref(event))?;
            self.events.push(event.clone());
        }
        Ok(open)
    }

    fn gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<(String, Timestamp)>, DbError> {
        Ok(self
            .gate_notes
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .cloned())
    }

    fn pending_plugin_gates(
        &self,
        org: &str,
        releaser: &str,
        after: Option<&scarab_engine::PendingGateKey>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PendingGateWait>, DbError> {
        let mut out: Vec<scarab_engine::PendingGateWait> = Vec::new();
        for ((run, step), rec) in &self.steps {
            if self.run_tenant.get(run).map(|(o, _)| o.as_str()) != Some(org)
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
                let Some(inputs) = self
                    .gate_inputs
                    .get(&(run.clone(), step.clone(), a.id.clone()))
                else {
                    continue;
                };
                out.push(scarab_engine::PendingGateWait {
                    run: run.clone(),
                    project: self.run_tenant.get(run).map(|(_, project)| project.clone()),
                    step: step.clone(),
                    attempt: a.id.clone(),
                    started_at: a.started_at,
                    inputs: inputs.clone(),
                    connections: rec.gate_connections.clone(),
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

    /// The label of `run` as the gate lists name it, when it is tenanted.
    fn gate_run_label(&self, run: &RunId) -> Option<scarab_engine::GateRunLabel> {
        let (org, project) = self.run_tenant.get(run)?.clone();
        Some(scarab_engine::GateRunLabel {
            org,
            project,
            run_number: self.run_number.get(run).copied(),
            pipeline: self.run_pipeline.get(run).cloned(),
            title: self.run_trigger_title.get(run).cloned(),
            actor: self.run_origin.get(run).and_then(|o| o.1.clone()),
            environment: self.run_deploy.get(run).map(|d| d.environment.clone()),
        })
    }

    fn open_gate_waits(
        &self,
        tenants: &scarab_engine::TenantScope,
        after: Option<&scarab_engine::GateWaitCursor>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::GateWait>, DbError> {
        let mut out: Vec<scarab_engine::GateWait> = Vec::new();
        for ((run, step), rec) in &self.steps {
            let (Some(kind), Some(StepStatus::Pending)) = (&rec.gate_kind, rec.status) else {
                continue;
            };
            if kind != "manual" {
                continue;
            }
            if !matches!(
                self.runs.get(run),
                Some(RunStatus::Running | RunStatus::Suspended)
            ) {
                continue;
            }
            let Some(label) = self.gate_run_label(run) else {
                continue;
            };
            if !tenants.holds(&label.org, &label.project) {
                continue;
            }
            // The open wait is the step's last Attempt while it runs.
            let Some(open) = rec
                .attempts
                .iter()
                .max_by_key(|a| attempt_order_key(a))
                .filter(|a| a.outcome == AttemptOutcome::Running)
            else {
                continue;
            };
            out.push(scarab_engine::GateWait {
                run: run.clone(),
                step: step.clone(),
                key: rec.key.clone(),
                gate_kind: kind.clone(),
                releaser: rec.gate_releaser.clone(),
                attempt: open.id.clone(),
                started_at: open.started_at,
                label,
            });
        }
        out.sort_by(|a, b| a.cursor().order().cmp(&b.cursor().order()));
        Ok(out
            .into_iter()
            .filter(|w| after.is_none_or(|c| w.cursor().order() > c.order()))
            .take(limit as usize)
            .collect())
    }

    fn gate_wait_approvers(&self, run: &RunId, step: &StepId) -> Vec<String> {
        let events: Vec<EventKind> = self
            .events
            .iter()
            .filter(|e| &e.run == run)
            .cloned()
            .collect();
        scarab_engine::gate_approvers(&events, step)
    }

    fn gate_failures_since(
        &self,
        tenants: &scarab_engine::TenantScope,
        since: Timestamp,
        limit: u32,
    ) -> Result<Vec<scarab_engine::GateFailure>, DbError> {
        let mut out: Vec<scarab_engine::GateFailure> = Vec::new();
        for e in &self.events {
            let scarab_engine::EventPayload::GateResolved {
                step,
                attempt,
                passed: false,
                reason,
                by,
                via,
                ..
            } = &e.kind
            else {
                continue;
            };
            if e.at.0 < since.0 {
                continue;
            }
            let Some(label) = self.gate_run_label(&e.run) else {
                continue;
            };
            if !tenants.holds(&label.org, &label.project) {
                continue;
            }
            let rec = self.steps.get(&(e.run.clone(), step.clone()));
            let expired = self.events.iter().any(|x| {
                x.run == e.run
                    && x.at == e.at
                    && matches!(&x.kind, scarab_engine::EventPayload::GateExpired { step: s } if s == step)
            });
            out.push(scarab_engine::GateFailure {
                run: e.run.clone(),
                step: step.clone(),
                key: rec.map(|r| r.key.clone()),
                gate_kind: rec.and_then(|r| r.gate_kind.clone()),
                attempt: attempt.clone(),
                at: e.at,
                reason: reason.clone(),
                by: by.clone(),
                via: via.clone(),
                expired,
                label,
            });
        }
        out.sort_by(|a, b| {
            b.at.0
                .cmp(&a.at.0)
                .then_with(|| a.run.0.cmp(&b.run.0))
                .then_with(|| a.step.0.cmp(&b.step.0))
                .then_with(|| a.attempt.0.cmp(&b.attempt.0))
        });
        out.truncate(limit as usize);
        Ok(out)
    }

    fn open_gate_wait(
        &mut self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        started_at: Timestamp,
        at: Timestamp,
    ) -> Result<Option<Attempt>, DbError> {
        // One lock = the Postgres transaction with the step row locked.
        self.holds_leader_term(leader)?;
        if self.rearm_seq(run) != rearm_seq {
            return Ok(None);
        }
        let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) else {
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
        let n = rec
            .attempts
            .iter()
            .filter_map(attempt_number)
            .max()
            .unwrap_or(0)
            + 1;
        let attempt = Attempt {
            id: AttemptId(format!("a{n}")),
            started_at: Timestamp(started_at.0.min(at.0)),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        };
        rec.attempts.push(attempt.clone());
        self.events.push(EventKind {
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

    /// [`GateStore::decide_gate_reach`] under the caller's lock.
    #[allow(clippy::too_many_arguments)] // the port's arguments
    fn decide_gate_reach(
        &mut self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        started_at: Timestamp,
        at: Timestamp,
        reach: &scarab_engine::GateReach,
    ) -> Result<Option<Attempt>, DbError> {
        // One lock = the Postgres transaction.
        self.holds_leader_term(leader)?;
        if self.rearm_seq(run) != rearm_seq {
            return Ok(None);
        }
        let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) else {
            return Ok(None);
        };
        rec.attempts.sort_by_key(attempt_order_key);
        if rec.status != Some(StepStatus::Pending)
            || rec
                .attempts
                .last()
                .is_some_and(|a| a.outcome == AttemptOutcome::Running)
        {
            return Ok(None);
        }
        match reach {
            scarab_engine::GateReach::Approved(res) => {
                let res = scarab_engine::GateResolution {
                    fence: None,
                    legacy_started_at: started_at,
                    at,
                    ..res.clone()
                };
                let Some(id) = self.resolve_gate_wait(run, step, &res) else {
                    return Ok(None);
                };
                Ok(self
                    .steps
                    .get(&(run.clone(), step.clone()))
                    .and_then(|r| r.attempts.iter().find(|a| a.id == id).cloned()))
            }
            scarab_engine::GateReach::Waits(decided) => {
                let opened = self.open_gate_wait(leader, run, step, rearm_seq, started_at, at)?;
                if opened.is_some() {
                    self.events.push(EventKind {
                        version: scarab_engine::EVENT_VERSION,
                        run: run.clone(),
                        kind: decided.clone(),
                        at,
                    });
                }
                Ok(opened)
            }
        }
    }
}

#[async_trait]
impl GateStore for InMemoryDb {
    async fn set_step_gate(
        &self,
        run: &RunId,
        step: &StepId,
        kind: &str,
        timer_seconds: Option<i64>,
    ) -> Result<(), DbError> {
        self.state().set_step_gate(run, step, kind, timer_seconds)
    }

    async fn gate_timer_seconds(&self, run: &RunId, step: &StepId) -> Result<Option<i64>, DbError> {
        self.state().gate_timer_seconds(run, step)
    }

    async fn set_gate_releaser(
        &self,
        run: &RunId,
        step: &StepId,
        releaser: &str,
        connections: Option<&BTreeMap<String, String>>,
    ) -> Result<(), DbError> {
        self.state()
            .set_gate_releaser(run, step, releaser, connections)
    }

    async fn gate_releaser(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        self.state().gate_releaser(run, step)
    }

    async fn gate_connections(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<BTreeMap<String, String>>, DbError> {
        self.state().gate_connections(run, step)
    }

    async fn set_gate_wait_inputs(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        inputs: &serde_json::Value,
    ) -> Result<bool, DbError> {
        self.state()
            .set_gate_wait_inputs(leader, run, step, attempt, inputs)
    }

    async fn gate_wait_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<serde_json::Value>, DbError> {
        self.state().gate_wait_inputs(run, step, attempt)
    }

    async fn set_gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        note: &str,
        at: Timestamp,
    ) -> Result<bool, DbError> {
        self.state()
            .set_gate_wait_note(run, step, attempt, note, at)
    }

    async fn gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<(String, Timestamp)>, DbError> {
        self.state().gate_wait_note(run, step, attempt)
    }

    async fn append_on_open_wait(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        event: &EventKind,
    ) -> Result<bool, DbError> {
        self.interleave_point("append_on_open_wait").await;
        self.state().append_on_open_wait(run, step, attempt, event)
    }

    async fn pending_plugin_gates(
        &self,
        org: &str,
        releaser: &str,
        after: Option<&scarab_engine::PendingGateKey>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PendingGateWait>, DbError> {
        self.state()
            .pending_plugin_gates(org, releaser, after, limit)
    }

    async fn open_gate_waits(
        &self,
        tenants: &scarab_engine::TenantScope,
        after: Option<&scarab_engine::GateWaitCursor>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::GateWait>, DbError> {
        self.state().open_gate_waits(tenants, after, limit)
    }

    async fn gate_wait_approvers(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Vec<String>, DbError> {
        Ok(self.state().gate_wait_approvers(run, step))
    }

    async fn gate_failures_since(
        &self,
        tenants: &scarab_engine::TenantScope,
        since: Timestamp,
        limit: u32,
    ) -> Result<Vec<scarab_engine::GateFailure>, DbError> {
        self.state().gate_failures_since(tenants, since, limit)
    }

    async fn open_gate_wait(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        started_at: Timestamp,
        at: Timestamp,
    ) -> Result<Option<Attempt>, DbError> {
        self.state()
            .open_gate_wait(leader, run, step, rearm_seq, started_at, at)
    }

    async fn resolve_gate_wait(
        &self,
        run: &RunId,
        step: &StepId,
        res: &scarab_engine::GateResolution,
    ) -> Result<Option<AttemptId>, DbError> {
        Ok(self.state().resolve_gate_wait(run, step, res))
    }

    async fn decide_gate_reach(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        started_at: Timestamp,
        at: Timestamp,
        reach: &scarab_engine::GateReach,
        policy_decision: Option<&serde_json::Value>,
    ) -> Result<Option<Attempt>, DbError> {
        let attempt = self
            .state()
            .decide_gate_reach(leader, run, step, rearm_seq, started_at, at, reach)?;
        // Only a written reach records its decision, as in the Postgres
        // store's one transaction.
        let log = self.policy_log.lock().unwrap().clone();
        if let (Some(_), Some(decision), Some(log)) = (&attempt, policy_decision, log) {
            let record = serde_json::from_value(decision.clone())
                .map_err(|e| DbError::Other(format!("a gate.resolve decision: {e}")))?;
            log.record_decision(&record)
                .await
                .map_err(|e| DbError::Other(format!("policy store: {e}")))?;
        }
        Ok(attempt)
    }
}
