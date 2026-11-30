//! The InMemoryDb's `Db` impl.

use std::collections::HashMap;

use async_trait::async_trait;
use scarab_engine::lease::{LeaderTerm, Lease};
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, ConcurrencyPolicy, Db, DbError, EventKind, FailureKind,
    LogChunkMeta, OutboxId, OutboxMessage, RunId, RunService, RunStatus, RunSummary, ServiceStatus,
    StepId, StepRun, StepSpec, StepStatus, Timestamp,
};

use super::state::{
    attempt_number, attempt_order_key, bump_reopen_generation_locked, check_step_transition_locked,
    enqueue_outbox_locked, fake_run_summary, holds_leader_term, holds_leader_term_if, log_key,
    mem_open_stream_row, mem_stream_row, mem_unit_running, mem_unit_streams, mint_step_key,
    next_status_change, outcome_key, replaceable, resolve_gate_wait_locked, stamp_attempt_locked,
    take_event_append_failure, InMemoryDb, StepRec,
};

#[async_trait]
impl Db for InMemoryDb {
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

    async fn create_run(
        &self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        st.runs.insert(run.clone(), RunStatus::Pending);
        st.run_created.insert(run.clone(), at);
        Ok(())
    }

    async fn begin_run_creation(
        &self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.interleave_point("begin_run_creation").await;
        // One lock: the run is never visible without its `creating` mark.
        let mut st = self.state.lock().unwrap();
        st.runs.insert(run.clone(), RunStatus::Pending);
        st.run_created.insert(run.clone(), at);
        st.creating.insert(run.clone());
        Ok(())
    }

    async fn finish_run_creation(&self, run: &RunId) -> Result<bool, DbError> {
        self.interleave_point("finish_run_creation").await;
        let mut st = self.state.lock().unwrap();
        let open = st.creating.contains(run)
            && st.runs.get(run) == Some(&RunStatus::Pending)
            && !st.run_replaced_by.contains_key(run);
        if open {
            st.creating.remove(run);
        }
        Ok(open)
    }

    async fn begin_delivery_run_creation(
        &self,
        run: &RunId,
        _ir_version: u32,
        _event_schema_version: u32,
        claim: &scarab_engine::DeliveryRunClaim,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        self.interleave_point("begin_run_creation").await;
        // One lock: the outcome, the first row and the replacement mark.
        let mut st = self.state.lock().unwrap();
        let k = outcome_key(&claim.key);
        let current = st.delivery_outcomes.get(&k).map(|(_, o)| o.clone());
        let free = match (&claim.replaces, &current) {
            (None, None) => true,
            (Some(old), Some(o)) => {
                o.outcome == scarab_engine::DeliveryOutcomeKind::Run
                    && o.run_id.as_ref() == Some(old)
                    && replaceable(&st, old)
            }
            _ => false,
        };
        if !free {
            return Ok(scarab_engine::OutcomeWrite::Claimed(current));
        }
        let at = current.as_ref().map_or(claim.at, |o| o.at);
        st.delivery_outcomes.insert(
            k,
            (
                claim.key.forge.clone(),
                scarab_engine::DeliveryOutcome {
                    pipeline: claim.key.pipeline.clone(),
                    outcome: scarab_engine::DeliveryOutcomeKind::Run,
                    reason_kind: None,
                    run_id: Some(run.clone()),
                    refused_run_id: None,
                    at,
                },
            ),
        );
        if let Some(old) = &claim.replaces {
            st.run_replaced_by.insert(old.clone(), run.clone());
        }
        st.runs.insert(run.clone(), RunStatus::Pending);
        st.run_created.insert(run.clone(), claim.at);
        st.creating.insert(run.clone());
        Ok(scarab_engine::OutcomeWrite::Written)
    }

    async fn run_creation_state(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunCreationState>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .runs
            .get(run)
            .map(|status| scarab_engine::RunCreationState {
                status: *status,
                creating: st.creating.contains(run),
                created_at: st.run_created.get(run).copied().unwrap_or(Timestamp(0)),
                replaced_by: st.run_replaced_by.get(run).cloned(),
            }))
    }

    async fn record_delivery_refusal(
        &self,
        key: &scarab_engine::DeliveryPipeline,
        refusal: &scarab_engine::DeliveryRefusal,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        self.interleave_point("record_delivery_refusal").await;
        // One lock: the outcome, the refused row and the status.
        let mut st = self.state.lock().unwrap();
        if std::mem::take(&mut st.delivery_refusal_failure) {
            return Err(DbError::Other("injected delivery refusal failure".into()));
        }
        let k = outcome_key(key);
        let current = st.delivery_outcomes.get(&k).map(|(_, o)| o.clone());
        let free = match (&refusal.replaces, &current) {
            (None, None) => true,
            (Some(old), Some(o)) => {
                o.outcome == scarab_engine::DeliveryOutcomeKind::Run
                    && o.run_id.as_ref() == Some(old)
                    && replaceable(&st, old)
            }
            _ => false,
        };
        if !free {
            return Ok(scarab_engine::OutcomeWrite::Claimed(current));
        }
        let refused_run_id = refusal.refused.as_ref().map(|r| {
            let mut r = r.clone();
            r.id = st.refused_runs.len() as i64 + 1;
            let id = r.id;
            st.refused_runs.push(r);
            id
        });
        if let Some(status) = &refusal.status {
            enqueue_outbox_locked(&mut st, status);
        }
        let at = current.as_ref().map_or(refusal.at, |o| o.at);
        st.delivery_outcomes.insert(
            k,
            (
                key.forge.clone(),
                scarab_engine::DeliveryOutcome {
                    pipeline: key.pipeline.clone(),
                    outcome: refusal.outcome,
                    reason_kind: Some(refusal.reason_kind.clone()),
                    run_id: None,
                    refused_run_id,
                    at,
                },
            ),
        );
        Ok(scarab_engine::OutcomeWrite::Written)
    }

    async fn record_delivery_outcome(
        &self,
        key: &scarab_engine::DeliveryPipeline,
        outcome: scarab_engine::DeliveryOutcomeKind,
        at: Timestamp,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        let mut st = self.state.lock().unwrap();
        let k = outcome_key(key);
        if let Some((_, o)) = st.delivery_outcomes.get(&k) {
            return Ok(scarab_engine::OutcomeWrite::Claimed(Some(o.clone())));
        }
        st.delivery_outcomes.insert(
            k,
            (
                key.forge.clone(),
                scarab_engine::DeliveryOutcome {
                    pipeline: key.pipeline.clone(),
                    outcome,
                    reason_kind: None,
                    run_id: None,
                    refused_run_id: None,
                    at,
                },
            ),
        );
        Ok(scarab_engine::OutcomeWrite::Written)
    }

    async fn delivery_outcomes(
        &self,
        connection_id: &str,
        delivery_id: &str,
    ) -> Result<Vec<scarab_engine::DeliveryOutcome>, DbError> {
        self.interleave_point("delivery_outcomes").await;
        let st = self.state.lock().unwrap();
        Ok(st
            .delivery_outcomes
            .iter()
            .filter(|((c, d, _), _)| c == connection_id && d == delivery_id)
            .map(|(_, (_, o))| o.clone())
            .collect())
    }

    async fn head_moved(&self, q: &scarab_engine::HeadQuery) -> Result<bool, DbError> {
        let st = self.state.lock().unwrap();
        let scope = q.scope.key(&q.org, &q.project);
        Ok(st.webhook_deliveries.values().any(|row| {
            row.at > q.after.0
                && row.pins.as_ref().is_some_and(|p| {
                    p.head_scope.as_deref() == Some(scope.as_str())
                        && p.head_sha.as_deref().is_some_and(|s| s != q.head_sha)
                })
        }))
    }

    async fn prune_webhook_deliveries(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<u64, DbError> {
        let now = self.store_now();
        let mut st = self.state.lock().unwrap();
        let mut gone: Vec<((String, String), i64)> = st
            .webhook_deliveries
            .iter()
            // A delivery a try holds stays (ADR-0083 §8).
            .filter(|(_, row)| row.at < before.0 && row.try_until.is_none_or(|u| u < now))
            .map(|(k, row)| (k.clone(), row.at))
            .collect();
        gone.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        gone.truncate(limit as usize);
        for ((forge, id), _) in &gone {
            st.webhook_deliveries.remove(&(forge.clone(), id.clone()));
            st.delivery_outcomes
                .retain(|(_, d, _), (f, _)| !(d == id && f == forge));
        }
        Ok(gone.len() as u64)
    }

    async fn run_creation_unfinished(&self, run: &RunId) -> Result<bool, DbError> {
        Ok(self.state.lock().unwrap().creating.contains(run))
    }

    async fn unfinished_creations_before(
        &self,
        created_before: Timestamp,
    ) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        let mut stale: Vec<(Timestamp, RunId)> = st
            .creating
            .iter()
            .filter(|r| st.runs.get(*r) == Some(&RunStatus::Pending))
            .filter_map(|r| {
                let at = *st.run_created.get(r)?;
                (at < created_before).then(|| (at, r.clone()))
            })
            .collect();
        stale.sort_by(|a, b| (a.0, &a.1 .0).cmp(&(b.0, &b.1 .0)));
        Ok(stale.into_iter().map(|(_, r)| r).collect())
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

    async fn set_step_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        snapshot: &str,
        identity: Option<&str>,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        let rec = st
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .ok_or(DbError::Conflict)?;
        rec.output = Some(snapshot.to_string());
        rec.output_identity = identity.map(str::to_string);
        rec.evidence_attempt = Some(attempt.clone());
        st.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .output = Some(snapshot.to_string());
        Ok(())
    }

    async fn attempt_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .and_then(|e| e.output.clone()))
    }

    async fn step_output(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.output.clone()))
    }

    async fn step_output_identity(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<String>, DbError> {
        // Same fallback the Postgres adapter does with COALESCE: no recorded
        // identity means compare by the root (ADR-0061 s8).
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.output_identity.clone().or_else(|| r.output.clone())))
    }

    async fn set_step_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        let rec = st
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .ok_or(DbError::Conflict)?;
        rec.results = results.clone();
        rec.evidence_attempt = Some(attempt.clone());
        st.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .results = results.clone();
        Ok(())
    }

    async fn ingest_attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        let rec = st
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .ok_or(DbError::Conflict)?;
        // The frontier is the highest `a{n}`, as Postgres orders it — not the
        // insertion-order last (red team A8': twin drift).
        let frontier = rec.attempts.iter().max_by_key(|a| attempt_order_key(a));
        if rec.status != Some(StepStatus::Running) || frontier.map(|a| &a.id) != Some(attempt) {
            return Err(DbError::Conflict);
        }
        rec.results = results.clone();
        rec.evidence_attempt = Some(attempt.clone());
        st.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .results = results.clone();
        Ok(())
    }

    async fn attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .map(|e| e.results.clone())
            .unwrap_or_default())
    }

    async fn step_evidence_attempt(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<AttemptId>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.evidence_attempt.clone()))
    }

    async fn set_attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        consumed: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .consumed = consumed.clone();
        Ok(())
    }

    async fn attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .map(|e| e.consumed.clone())
            .unwrap_or_default())
    }

    async fn set_attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        steps: &[StepId],
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .workspace_input_steps = Some(steps.to_vec());
        Ok(())
    }

    async fn attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .and_then(|e| e.workspace_input_steps.clone()))
    }

    async fn step_results(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .map(|r| r.results.clone())
            .unwrap_or_default())
    }

    async fn set_step_input(
        &self,
        run: &RunId,
        step: &StepId,
        signature: Option<&str>,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) {
            rec.input = signature.map(|s| s.to_string());
        }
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

    async fn step_input(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.input.clone()))
    }

    async fn set_step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        inputs: &[StepId],
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(rec) = st.steps.get_mut(&(run.clone(), step.clone())) {
            rec.explicit_inputs = Some(inputs.to_vec());
        }
        Ok(())
    }

    async fn step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.explicit_inputs.clone()))
    }

    async fn set_run_concurrency(
        &self,
        run: &RunId,
        group: &str,
        policy: ConcurrencyPolicy,
    ) -> Result<(), DbError> {
        self.interleave_point("set_run_concurrency").await;
        self.state
            .lock()
            .unwrap()
            .concurrency
            .insert(run.clone(), (group.to_string(), policy));
        Ok(())
    }

    async fn run_concurrency(
        &self,
        run: &RunId,
    ) -> Result<Option<(String, ConcurrencyPolicy)>, DbError> {
        Ok(self.state.lock().unwrap().concurrency.get(run).cloned())
    }

    async fn acquire_slot(
        &self,
        leader: &LeaderTerm,
        group: &str,
        run: &RunId,
    ) -> Result<Option<RunId>, DbError> {
        let mut st = self.state.lock().unwrap();
        holds_leader_term(&st, leader)?;
        match st.slots.get(group).cloned() {
            None => {
                st.slots.insert(group.to_string(), run.clone());
                Ok(None)
            }
            Some(h) if &h == run => Ok(None),
            Some(h) => {
                // Reclaim if the current holder has settled (or vanished).
                let terminal = st.runs.get(&h).map(|s| s.is_terminal()).unwrap_or(true);
                if terminal {
                    st.slots.insert(group.to_string(), run.clone());
                    Ok(None)
                } else {
                    Ok(Some(h))
                }
            }
        }
    }

    async fn release_slot(&self, group: &str, run: &RunId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if st.slots.get(group) == Some(run) {
            st.slots.remove(group);
        }
        Ok(())
    }

    async fn set_supersede_key(&self, run: &RunId, key: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .supersede_keys
            .insert(run.clone(), key.to_string());
        Ok(())
    }

    async fn set_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        self.interleave_point("set_run_superseded_by").await;
        self.state
            .lock()
            .unwrap()
            .run_superseded_by
            .entry(run.clone())
            .or_insert_with(|| by.clone());
        Ok(())
    }

    async fn clear_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if st.run_superseded_by.get(run) == Some(by) {
            st.run_superseded_by.remove(run);
        }
        Ok(())
    }

    async fn superseded_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        if st.poisoned_runs.contains(run) {
            return Err(DbError::Other(format!(
                "injected: run {} is poisoned (admit leg)",
                run.0
            )));
        }
        let Some(key) = st.supersede_keys.get(run) else {
            return Ok(Vec::new());
        };
        let my_created = st.run_created.get(run).copied().unwrap_or(Timestamp(0));
        let mut older: Vec<RunId> = st
            .supersede_keys
            .iter()
            .filter(|(r, k)| *r != run && *k == key)
            .filter(|(r, _)| st.run_created.get(*r).copied().unwrap_or(Timestamp(0)) < my_created)
            .filter(|(r, _)| st.runs.get(*r).map(|s| !s.is_terminal()).unwrap_or(false))
            .map(|(r, _)| r.clone())
            .collect();
        older.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(older)
    }

    async fn set_run_scheduling(
        &self,
        run: &RunId,
        project: &str,
        priority: i32,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        st.run_project.insert(run.clone(), project.to_string());
        st.run_priority.insert(run.clone(), priority);
        Ok(())
    }

    async fn run_project(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st.run_project.get(run).cloned())
    }

    async fn set_run_tenant(&self, run: &RunId, org: &str, project: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_tenant
            .insert(run.clone(), (org.to_string(), project.to_string()));
        Ok(())
    }

    async fn run_tenant(&self, run: &RunId) -> Result<Option<(String, String)>, DbError> {
        Ok(self.state.lock().unwrap().run_tenant.get(run).cloned())
    }

    async fn run_tenants(
        &self,
        runs: &[RunId],
    ) -> Result<HashMap<RunId, (String, String)>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(runs
            .iter()
            .filter_map(|run| Some((run.clone(), st.run_tenant.get(run)?.clone())))
            .collect())
    }

    async fn allocate_run_number(
        &self,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<i64, DbError> {
        let mut st = self.state.lock().unwrap();
        let key = (org.to_string(), project.to_string());
        let n = st.repo_run_counters.get(&key).copied().unwrap_or(0) + 1;
        st.repo_run_counters.insert(key, n);
        st.run_number.insert(run.clone(), n);
        Ok(n)
    }

    async fn run_number(&self, run: &RunId) -> Result<Option<i64>, DbError> {
        Ok(self.state.lock().unwrap().run_number.get(run).copied())
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_run_origin(
        &self,
        run: &RunId,
        trigger_kind: &str,
        actor: Option<&str>,
        git_ref: Option<&str>,
        sha: Option<&str>,
        pr_number: Option<i64>,
        pr_base: Option<&str>,
        pr_head: Option<&str>,
    ) -> Result<(), DbError> {
        self.state.lock().unwrap().run_origin.insert(
            run.clone(),
            (
                trigger_kind.to_string(),
                actor.map(str::to_string),
                git_ref.map(str::to_string),
                sha.map(str::to_string),
                pr_number,
                pr_base.map(str::to_string),
                pr_head.map(str::to_string),
            ),
        );
        Ok(())
    }

    async fn run_pr_base(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_origin
            .get(run)
            .and_then(|o| o.5.clone()))
    }

    async fn run_pr_head(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_origin
            .get(run)
            .and_then(|o| o.6.clone()))
    }

    async fn set_run_cache_scope(
        &self,
        run: &RunId,
        scope: &scarab_engine::CacheScope,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_cache_scope
            .insert(run.clone(), scope.clone());
        Ok(())
    }

    async fn run_cache_scope(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::CacheScope>, DbError> {
        Ok(self.state.lock().unwrap().run_cache_scope.get(run).cloned())
    }

    async fn cache_record(
        &self,
        project: &str,
        key: &str,
        dir: &str,
        tree_root: &str,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        self.state.lock().unwrap().cache_entries.insert(
            (project.to_string(), key.to_string(), dir.to_string()),
            (
                tree_root.to_string(),
                now,
                run.clone(),
                step.clone(),
                attempt.clone(),
            ),
        );
        Ok(())
    }

    async fn cache_lookup(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Vec<(String, String)>, DbError> {
        let st = self.state.lock().unwrap();
        let mut rows: Vec<(String, String)> = st
            .cache_entries
            .iter()
            .filter(|((p, k, _), _)| p == project && k == key)
            .map(|((_, _, dir), (root, ..))| (dir.clone(), root.clone()))
            .collect();
        rows.sort();
        Ok(rows)
    }

    async fn set_run_pipeline(&self, run: &RunId, pipeline: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_pipeline
            .insert(run.clone(), pipeline.to_string());
        Ok(())
    }

    async fn run_pipeline(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.state.lock().unwrap().run_pipeline.get(run).cloned())
    }

    async fn set_run_pipeline_source(
        &self,
        run: &RunId,
        source: &scarab_engine::RunPipelineSource,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_pipeline_source
            .insert(run.clone(), source.clone());
        Ok(())
    }

    async fn run_pipeline_source(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunPipelineSource>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_pipeline_source
            .get(run)
            .cloned())
    }

    async fn record_refused_run(&self, r: &scarab_engine::RefusedRun) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        let mut r = r.clone();
        r.id = st.refused_runs.len() as i64 + 1;
        st.refused_runs.push(r);
        Ok(())
    }

    async fn refused_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::RefusedRun>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<_> = st
            .refused_runs
            .iter()
            .filter(|r| r.org == org && r.project == project)
            .cloned()
            .collect();
        out.sort_by(|a, b| (b.created_at.0, b.id).cmp(&(a.created_at.0, a.id)));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn set_run_trigger_title(&self, run: &RunId, title: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_trigger_title
            .insert(run.clone(), title.to_string());
        Ok(())
    }

    async fn run_trigger_title(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_trigger_title
            .get(run)
            .cloned())
    }

    async fn set_run_origin_via(
        &self,
        run: &RunId,
        via: &scarab_engine::DelegationTrail,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_origin_via
            .insert(run.clone(), via.clone());
        Ok(())
    }

    async fn run_origin_via(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DelegationTrail>, DbError> {
        Ok(self.state.lock().unwrap().run_origin_via.get(run).cloned())
    }

    async fn count_in_flight_runs(&self, project: Option<&str>) -> Result<u32, DbError> {
        let st = self.state.lock().unwrap();
        let n = st
            .runs
            .iter()
            .filter(|(_, s)| matches!(s, RunStatus::Running | RunStatus::Suspended))
            .filter(|(r, _)| {
                project.is_none_or(|p| st.run_project.get(*r).map(String::as_str) == Some(p))
            })
            .count();
        Ok(n as u32)
    }

    async fn count_running_runs(&self, project: &str) -> Result<u32, DbError> {
        let st = self.state.lock().unwrap();
        let n = st
            .runs
            .iter()
            .filter(|(_, s)| matches!(s, RunStatus::Running))
            .filter(|(r, _)| st.run_project.get(*r).map(String::as_str) == Some(project))
            .count();
        Ok(n as u32)
    }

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

    async fn create_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // Idempotent on {run, take, name}: an existing row is left untouched.
        let mut st = self.state.lock().unwrap();
        holds_leader_term_if(&st, leader)?;
        st.run_services
            .entry((run.clone(), take, name.to_string()))
            .or_insert((ServiceStatus::Starting, None, at));
        Ok(())
    }

    async fn set_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        status: ServiceStatus,
        handle: Option<&str>,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        holds_leader_term_if(&st, leader)?;
        if let Some(rec) = st
            .run_services
            .get_mut(&(run.clone(), take, name.to_string()))
        {
            rec.0 = status;
            // Preserve an already-recorded handle if this update carries none.
            if let Some(h) = handle {
                rec.1 = Some(h.to_string());
            }
        }
        Ok(())
    }

    async fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunService> = st
            .run_services
            .iter()
            .filter(|((r, _, _), _)| r == run)
            .map(|((r, take, name), (status, handle, created))| RunService {
                run: r.clone(),
                take: *take,
                name: name.clone(),
                status: *status,
                handle: handle.clone(),
                created_at: *created,
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.take.cmp(&b.take)));
        Ok(out)
    }

    async fn store_run_ir(&self, run: &RunId, ir: &serde_json::Value) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_ir
            .insert(run.clone(), ir.clone());
        Ok(())
    }

    async fn run_ir(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self.state.lock().unwrap().run_ir.get(run).cloned())
    }

    async fn set_run_event_facts(
        &self,
        run: &RunId,
        facts: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_event_facts
            .insert(run.clone(), facts.clone());
        Ok(())
    }

    async fn run_event_facts(
        &self,
        run: &RunId,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_event_facts
            .get(run)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_run_params(
        &self,
        run: &RunId,
        params: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.interleave_point("set_run_params").await;
        self.state
            .lock()
            .unwrap()
            .run_params
            .insert(run.clone(), params.clone());
        Ok(())
    }

    async fn run_params(
        &self,
        run: &RunId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_params
            .get(run)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_run_deploy_context(
        &self,
        run: &RunId,
        ctx: &scarab_engine::DeployContext,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_deploy
            .insert(run.clone(), ctx.clone());
        Ok(())
    }

    async fn run_deploy_context(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DeployContext>, DbError> {
        Ok(self.state.lock().unwrap().run_deploy.get(run).cloned())
    }

    async fn mark_deploy_run(&self, run: &RunId, steps: &[StepId]) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .deploy_runs
            .insert(run.clone(), steps.to_vec());
        Ok(())
    }

    async fn deploy_steps_of_run(&self, run: &RunId) -> Result<Vec<StepId>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st.deploy_runs.get(run).cloned().unwrap_or_default())
    }

    async fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        Ok(self.state.lock().unwrap().runs.get(run).copied())
    }

    async fn run_reopen_generation(&self, run: &RunId) -> Result<u64, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st.run_reopen_generations.get(run).copied().unwrap_or(0))
    }

    async fn active_runs(&self) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunId> = st
            .runs
            .iter()
            .filter(|(r, s)| !s.is_terminal() && !st.creating.contains(*r))
            .map(|(r, _)| r.clone())
            .collect();
        // Priority desc, then creation order, then id — matches the adapter so
        // admission hands capacity to higher-priority runs first.
        out.sort_by(|a, b| {
            let pa = st.run_priority.get(a).copied().unwrap_or(0);
            let pb = st.run_priority.get(b).copied().unwrap_or(0);
            let ca = st.run_created.get(a).copied().unwrap_or(Timestamp(0));
            let cb = st.run_created.get(b).copied().unwrap_or(Timestamp(0));
            pb.cmp(&pa).then(ca.cmp(&cb)).then(a.0.cmp(&b.0))
        });
        Ok(out)
    }

    async fn list_runs(&self, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunSummary> = st
            .runs
            .iter()
            .map(|(run, status)| fake_run_summary(&st, run, *status))
            .collect();
        // Newest first, then id — matches the adapter's ORDER BY.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn list_runs_for_org(&self, org: &str, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunSummary> = st
            .runs
            .iter()
            .filter(|(run, _)| st.run_tenant.get(*run).is_some_and(|(o, _)| o == org))
            .map(|(run, status)| fake_run_summary(&st, run, *status))
            .collect();
        // Newest first, then id — matches the adapter's ORDER BY.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn list_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        filter: &scarab_engine::RunListFilter,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        let want = (org.to_string(), project.to_string());
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunSummary> = st
            .runs
            .iter()
            .filter(|(run, _)| st.run_tenant.get(*run) == Some(&want))
            .map(|(run, status)| fake_run_summary(&st, run, *status))
            .filter(|s| {
                filter
                    .environment
                    .as_ref()
                    .is_none_or(|e| s.environment.as_ref() == Some(e))
                    && filter.deploy.is_none_or(|d| s.deploy == d)
            })
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn projects_with_runs_in(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<String>, DbError> {
        let st = self.state.lock().unwrap();
        let mut projects: Vec<String> = st
            .run_deploy
            .values()
            .filter(|d| d.org == org && d.environment == environment)
            .map(|d| d.project.clone())
            .collect();
        projects.sort();
        projects.dedup();
        Ok(projects)
    }

    async fn events(&self, run: &RunId) -> Result<Vec<EventKind>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| &e.run == run)
            .cloned()
            .collect())
    }

    async fn run_trigger_record(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|e| &e.run == run)
            .find_map(|e| match &e.kind {
                scarab_engine::EventPayload::Raw(v) if v["trigger"]["event"].is_object() => {
                    Some(v.clone())
                }
                _ => None,
            }))
    }

    async fn append_log_row(
        &self,
        stream: &scarab_engine::LogStreamId,
        row: &scarab_engine::NewLogRow,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<LogChunkMeta, scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        let mut st = self.state.lock().unwrap();
        if holds_leader_term(&st, &writer.fence(stream)).is_err() {
            return Err(LogAppendError::NotWriter);
        }
        let key = log_key(stream);
        let Some(s) = mem_open_stream_row(&mut st, &key, now) else {
            return Err(LogAppendError::Closed);
        };
        if s.state != scarab_engine::LogStreamState::Open {
            return Err(LogAppendError::Closed);
        }
        if row.kind == scarab_engine::LogRowKind::Output {
            let unit = stream.unit();
            match st.log_units.get(&log_key(&unit)) {
                None => return Err(LogAppendError::NoLedger),
                Some(u) if u.purged => return Err(LogAppendError::LedgerPurged),
                Some(u) if row.values_gen != Some(u.gen) => {
                    return Err(LogAppendError::ValuesChanged { gen: u.gen })
                }
                Some(_) => {}
            }
        }
        let meta = LogChunkMeta {
            seq: s.next_seq,
            byte_offset: s.byte_len,
            len: row.body.as_ref().map_or(0, |b| b.len),
            object_key: row.body.as_ref().map(|b| b.object_key.clone()),
            kind: row.kind,
            reason: row.reason,
            digest: row.body.as_ref().map(|b| b.sha256.clone()),
        };
        let chunks = st.logs.entry(key.clone()).or_default();
        if chunks.iter().any(|c| c.seq == meta.seq) {
            return Err(LogAppendError::Db(DbError::Other(format!(
                "log row {} exists",
                meta.seq
            ))));
        }
        chunks.push(meta.clone());
        let s = st.log_streams.get_mut(&key).expect("created above");
        s.next_seq += 1;
        s.byte_len += meta.len;
        if row.kind == scarab_engine::LogRowKind::SourceRestarted {
            s.part_start_seq = s.next_seq;
        }
        if let Some(then) = row.then {
            s.state = then;
        }
        Ok(meta)
    }

    async fn set_log_stream_state(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        state: scarab_engine::LogStreamState,
        now: Timestamp,
    ) -> Result<(), scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        let mut st = self.state.lock().unwrap();
        if holds_leader_term(&st, &writer.fence(stream)).is_err() {
            return Err(LogAppendError::NotWriter);
        }
        let key = log_key(stream);
        let Some(s) = mem_open_stream_row(&mut st, &key, now) else {
            return Err(LogAppendError::Closed);
        };
        if s.state != scarab_engine::LogStreamState::Open {
            return Err(LogAppendError::Closed);
        }
        st.log_streams.get_mut(&key).expect("created above").state = state;
        Ok(())
    }

    async fn start_log_final_budget(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<i64, scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        let mut st = self.state.lock().unwrap();
        if holds_leader_term(&st, &writer.fence(stream)).is_err() {
            return Err(LogAppendError::NotWriter);
        }
        let key = log_key(stream);
        let Some(s) = mem_open_stream_row(&mut st, &key, now) else {
            return Err(LogAppendError::Closed);
        };
        if s.state != scarab_engine::LogStreamState::Open {
            return Err(LogAppendError::Closed);
        }
        let s = st.log_streams.get_mut(&key).expect("created above");
        Ok(*s.final_since.get_or_insert(now.0))
    }

    async fn log_stream_row(
        &self,
        stream: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogStreamRow>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .log_streams
            .get(&log_key(stream))
            .cloned())
    }

    async fn log_chunks_from(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        from_seq: u64,
    ) -> Result<Vec<LogChunkMeta>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .logs
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .map(|chunks| {
                chunks
                    .iter()
                    .filter(|c| c.seq >= from_seq)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn write_log_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
        handle: Option<&str>,
        expected_gen: i64,
        sealed: Option<&[u8]>,
        now: Timestamp,
    ) -> Result<i64, DbError> {
        let mut st = self.state.lock().unwrap();
        let key = log_key(unit);
        let u = st
            .log_units
            .entry(key.clone())
            .or_insert_with(|| scarab_engine::LogUnitRow {
                gen: 0,
                handle: None,
                started_at: None,
                settled_at: None,
                revoke_attempted_at: None,
                purged: false,
                created_at: now.0,
                stream_count: 1,
                revoke_failures: 0,
                revoke_retry_at: None,
            });
        if let Some(h) = handle {
            u.handle = Some(h.to_string());
        }
        if u.purged {
            return Err(DbError::Conflict);
        }
        let Some(sealed) = sealed else {
            return Ok(u.gen);
        };
        if u.gen != expected_gen {
            return Err(DbError::Conflict);
        }
        u.gen += 1;
        // A new generation holds tokens no revocation has seen.
        u.revoke_attempted_at = None;
        let gen = u.gen;
        st.log_unit_values
            .entry(key)
            .or_default()
            .push(scarab_engine::SealedGeneration {
                gen,
                sealed: sealed.to_vec(),
                created_at: now.0,
                revoked_at: None,
            });
        Ok(gen)
    }

    async fn log_unit_ledger(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogLedgerRows>, DbError> {
        let st = self.state.lock().unwrap();
        let key = log_key(unit);
        Ok(st
            .log_units
            .get(&key)
            .map(|u| scarab_engine::LogLedgerRows {
                unit: u.clone(),
                generations: st.log_unit_values.get(&key).cloned().unwrap_or_default(),
            }))
    }

    async fn log_unit_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<scarab_engine::LogStreamId>, DbError> {
        let st = self.state.lock().unwrap();
        // The newest row, as Postgres orders it.
        let found = st
            .log_units
            .iter()
            .filter(|(_, u)| u.handle.as_deref() == Some(handle))
            .max_by(|(ka, a), (kb, b)| {
                (a.created_at, &ka.0 .0, &ka.1 .0, &ka.2 .0).cmp(&(
                    b.created_at,
                    &kb.0 .0,
                    &kb.1 .0,
                    &kb.2 .0,
                ))
            })
            .map(|(k, _)| k);
        Ok(found.map(|(r, s, a)| scarab_engine::LogStreamId::new(r, s, a)))
    }

    async fn mark_log_unit_started(
        &self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        if let Some(u) = self.state.lock().unwrap().log_units.get_mut(&log_key(unit)) {
            u.started_at.get_or_insert(at.0);
        }
        Ok(())
    }

    async fn count_log_values_not_sealed_with(&self, seal_prefix: &[u8]) -> Result<u64, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .log_unit_values
            .values()
            .flatten()
            .filter(|g| !g.sealed.starts_with(seal_prefix))
            .count() as u64)
    }

    async fn mark_log_generation_revoked(
        &self,
        unit: &scarab_engine::LogStreamId,
        gen: i64,
        at: Timestamp,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(g) = st
            .log_unit_values
            .get_mut(&log_key(unit))
            .and_then(|gens| gens.iter_mut().find(|g| g.gen == gen))
        {
            g.revoked_at.get_or_insert(at.0);
        }
        Ok(())
    }

    async fn record_log_unit_revoke_failure(
        &self,
        unit: &scarab_engine::LogStreamId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        if let Some(u) = self.state.lock().unwrap().log_units.get_mut(&log_key(unit)) {
            u.revoke_failures += 1;
            u.revoke_retry_at =
                Some(now.0 + scarab_engine::ledger_revoke_backoff_ms(u.revoke_failures));
        }
        Ok(())
    }

    async fn mark_log_unit_revoked(
        &self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // Only while every generation is marked revoked (as Postgres).
        let mut st = self.state.lock().unwrap();
        let key = log_key(unit);
        let revoked = st.log_unit_values.get(&key).map_or(0, |gens| {
            gens.iter().filter(|g| g.revoked_at.is_some()).count()
        });
        if let Some(u) = st.log_units.get_mut(&key) {
            if u.gen == revoked as i64 {
                u.revoke_attempted_at.get_or_insert(at.0);
            }
        }
        Ok(())
    }

    async fn settle_log_units(&self, now: Timestamp) -> Result<u64, DbError> {
        let mut st = self.state.lock().unwrap();
        let settled: Vec<(RunId, StepId, AttemptId)> = st
            .log_units
            .iter()
            .filter(|(k, u)| u.settled_at.is_none() && !mem_unit_running(&st, k))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &settled {
            st.log_units.get_mut(k).expect("listed above").settled_at = Some(now.0);
        }
        Ok(settled.len() as u64)
    }

    async fn purge_log_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
        through_gen: i64,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        let key = log_key(unit);
        // Only at the generation the caller decided on (as Postgres).
        match st.log_units.get_mut(&key) {
            Some(u) if !u.purged && u.gen == through_gen => u.purged = true,
            _ => return Ok(false),
        }
        st.log_unit_values.remove(&key);
        Ok(true)
    }

    async fn set_log_unit_stream_count(
        &self,
        unit: &scarab_engine::LogStreamId,
        count: i32,
    ) -> Result<(), DbError> {
        if let Some(u) = self.state.lock().unwrap().log_units.get_mut(&log_key(unit)) {
            u.stream_count = count;
        }
        Ok(())
    }

    async fn log_unit_streams_all_terminal(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<bool, DbError> {
        let st = self.state.lock().unwrap();
        let Some(u) = st.log_units.get(&log_key(unit)) else {
            return Ok(false);
        };
        let (terminal, open) = mem_unit_streams(&st, &log_key(unit));
        Ok(terminal >= u.stream_count as usize && open == 0)
    }

    async fn log_units_to_purge(
        &self,
        now: Timestamp,
        hard_cap_ms: i64,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PurgeCandidate>, DbError> {
        let st = self.state.lock().unwrap();
        let keep = scarab_engine::LEDGER_SETTLED_KEEP_MS;
        let mut out = Vec::new();
        for (k, u) in &st.log_units {
            if u.purged {
                continue;
            }
            let running = mem_unit_running(&st, k);
            let oldest = st
                .log_unit_values
                .get(k)
                .and_then(|g| g.iter().map(|g| g.created_at).min());
            let past_cap = !running && oldest.is_some_and(|o| o < now.0 - hard_cap_ms);
            let run_ended = st
                .runs
                .get(&k.0)
                .filter(|s| s.is_terminal())
                .map(|_| st.run_created.get(&k.0).copied().unwrap_or(Timestamp(0)).0);
            let due = u.settled_at.is_some_and(|s| s < now.0 - keep)
                || run_ended.is_some_and(|e| e < now.0 - keep)
                || past_cap;
            let backing_off = u.revoke_retry_at.is_some_and(|at| at > now.0);
            if due && (!backing_off || past_cap) {
                out.push(scarab_engine::PurgeCandidate {
                    unit: scarab_engine::LogStreamId::new(&k.0, &k.1, &k.2),
                    row: u.clone(),
                    past_cap,
                });
            }
        }
        // Oldest first, as Postgres orders them.
        out.sort_by(|a, b| {
            (
                a.row.settled_at.unwrap_or(0),
                &a.unit.run.0,
                &a.unit.step.0,
                &a.unit.attempt.0,
            )
                .cmp(&(
                    b.row.settled_at.unwrap_or(0),
                    &b.unit.run.0,
                    &b.unit.step.0,
                    &b.unit.attempt.0,
                ))
        });
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn pending_final_reads(
        &self,
        now: Timestamp,
        cursor: &scarab_engine::PendingReadCursor,
        limit: u32,
    ) -> Result<scarab_engine::PendingReads, DbError> {
        type Key = (RunId, StepId, AttemptId);
        let st = self.state.lock().unwrap();
        let after = |k: &Key, c: &Option<scarab_engine::LogStreamId>| {
            c.as_ref()
                .is_none_or(|c| (&k.0 .0, &k.1 .0, &k.2 .0) > (&c.run.0, &c.step.0, &c.attempt.0))
        };
        let id = |k: &Key| scarab_engine::LogStreamId::new(&k.0, &k.1, &k.2);
        let open = |k: &Key| {
            st.log_streams
                .get(k)
                .is_none_or(|s| s.state == scarab_engine::LogStreamState::Open)
        };
        let has_chunks = |k: &Key| st.logs.get(k).is_some_and(|c| !c.is_empty());
        let mut out = scarab_engine::PendingReads::default();

        let mut ledger: Vec<(&Key, &scarab_engine::LogUnitRow)> = st
            .log_units
            .iter()
            .filter(|(k, u)| {
                u.settled_at.is_some()
                    && !u.purged
                    && after(k, &cursor.ledger)
                    && mem_unit_streams(&st, k).0 < u.stream_count as usize
                    && !st.log_prune_pending.contains_key(&k.0)
            })
            .collect();
        ledger.sort_by(|a, b| {
            (&a.0 .0 .0, &a.0 .1 .0, &a.0 .2 .0).cmp(&(&b.0 .0 .0, &b.0 .1 .0, &b.0 .2 .0))
        });
        ledger.truncate(limit as usize);
        out.next.ledger = (ledger.len() as u32 >= limit)
            .then(|| ledger.last().map(|(k, _)| id(k)))
            .flatten();
        for (k, u) in ledger {
            out.reads.push(scarab_engine::PendingFinalRead {
                unit: id(k),
                handle: u
                    .handle
                    .clone()
                    .or_else(|| st.attempt_handles.get(k).cloned()),
                has_ledger: true,
                started: u.started_at.is_some(),
                stream_count: u.stream_count,
            });
        }

        let mut legacy: Vec<&Key> = st
            .log_legacy_units
            .iter()
            .filter(|k| {
                after(k, &cursor.legacy)
                    && !st.log_units.contains_key(*k)
                    && !st.log_prune_pending.contains_key(&k.0)
                    && !mem_unit_running(&st, k)
            })
            .collect();
        legacy.sort_by(|a, b| (&a.0 .0, &a.1 .0, &a.2 .0).cmp(&(&b.0 .0, &b.1 .0, &b.2 .0)));
        legacy.truncate(limit as usize);
        out.next.legacy = (legacy.len() as u32 >= limit)
            .then(|| legacy.last().map(|k| id(k)))
            .flatten();
        for k in legacy {
            out.reads.push(scarab_engine::PendingFinalRead {
                unit: id(k),
                handle: st.attempt_handles.get(k).cloned(),
                has_ledger: false,
                started: st.attempt_execution_started.contains_key(k) || has_chunks(k),
                stream_count: 1,
            });
        }

        let floor = (st.log_store_epoch - scarab_engine::PENDING_EPOCH_SKEW_MS)
            .max(now.0 - scarab_engine::PENDING_RECENT_WINDOW_MS);
        let mut recent: Vec<(i64, Key)> = Vec::new();
        for ((run, step), rec) in &st.steps {
            for a in &rec.attempts {
                let k = (run.clone(), step.clone(), a.id.clone());
                let at = a.started_at.0;
                let past = cursor.recent.as_ref().is_none_or(|(c_at, c)| {
                    (at, &run.0, &step.0, &a.id.0) > (*c_at, &c.run.0, &c.step.0, &c.attempt.0)
                });
                if at >= floor
                    && past
                    && a.outcome != scarab_engine::AttemptOutcome::Running
                    && open(&k)
                    && !st.log_units.contains_key(&k)
                    && !st.log_legacy_units.contains(&k)
                    && !st.log_prune_pending.contains_key(run)
                {
                    recent.push((at, k));
                }
            }
        }
        recent.sort_by(|a, b| {
            (a.0, &a.1 .0 .0, &a.1 .1 .0, &a.1 .2 .0)
                .cmp(&(b.0, &b.1 .0 .0, &b.1 .1 .0, &b.1 .2 .0))
        });
        recent.truncate(limit as usize);
        out.next.recent = (recent.len() as u32 >= limit)
            .then(|| recent.last().map(|(at, k)| (*at, id(k))))
            .flatten();
        for (_, k) in &recent {
            out.reads.push(scarab_engine::PendingFinalRead {
                unit: id(k),
                handle: st.attempt_handles.get(k).cloned(),
                has_ledger: false,
                started: st.attempt_execution_started.contains_key(k) || has_chunks(k),
                stream_count: 1,
            });
        }
        Ok(out)
    }

    async fn forget_log_legacy_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .log_legacy_units
            .remove(&log_key(unit));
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

    async fn record_transition(
        &self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        // A run first seen here is assumed `Pending`; the recorded `from` must
        // match the current status or the transition is a stale/duplicate write
        // (e.g. a crashed worker re-driving) and is rejected as a conflict.
        let current = st.runs.get(run).copied().unwrap_or(RunStatus::Pending);
        if current != from {
            return Err(DbError::Conflict);
        }
        st.runs.insert(run.clone(), to);
        bump_reopen_generation_locked(&mut st, run, from);
        Ok(())
    }

    async fn commit_run_transition(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
        generation: u64,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        // One lock = the Postgres transaction: every check (including the
        // leader fence and the crash injector) runs before the first mutation.
        let mut st = self.state.lock().unwrap();
        holds_leader_term_if(&st, leader)?;
        let current = st.runs.get(run).copied().unwrap_or(RunStatus::Pending);
        // The Postgres CAS's generation guard: a run reopened since the
        // caller read `generation` is a miss, never an ABA hit.
        let current_generation = st.run_reopen_generations.get(run).copied().unwrap_or(0);
        if current != from || current_generation != generation {
            return Err(DbError::Conflict);
        }
        take_event_append_failure(&mut st, events)?;
        st.runs.insert(run.clone(), to);
        bump_reopen_generation_locked(&mut st, run, from);
        st.events.extend(events.iter().cloned());
        for msg in outbox {
            enqueue_outbox_locked(&mut st, msg);
        }
        Ok(())
    }

    async fn append_event(&self, event: &EventKind) -> Result<(), DbError> {
        self.interleave_point("append_event").await;
        let mut st = self.state.lock().unwrap();
        take_event_append_failure(&mut st, std::slice::from_ref(event))?;
        st.events.push(event.clone());
        Ok(())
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

    async fn enqueue_outbox(&self, msg: &OutboxMessage) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        enqueue_outbox_locked(&mut st, msg);
        Ok(())
    }

    async fn claim_outbox(
        &self,
        owner: &str,
        kind: Option<&str>,
        limit: u32,
        visibility_ms: i64,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        let mut st = self.state.lock().unwrap();
        let mut out = Vec::new();
        // Claim-lease expiry is a property of the STORED claim (mirrors the
        // postgres `claimed_until` column), not of the reclaiming call: a
        // message claimed with a positive visibility window is hidden from
        // every drainer until that instant; a zero (or negative) window
        // writes an already-expired claim, so the message is immediately
        // reclaimable — how tests drive crash/restart re-polls of in-flight
        // work (ADR-0047).
        let now = std::time::Instant::now();
        for entry in st.outbox.iter_mut() {
            if out.len() as u32 >= limit {
                break;
            }
            let kind_ok = kind.is_none_or(|k| entry.msg.kind == k);
            let claim_free = entry.claimed_until.is_none_or(|until| now >= until);
            if !entry.dispatched && !entry.dead_lettered && claim_free && kind_ok {
                entry.claimed_until =
                    Some(now + std::time::Duration::from_millis(visibility_ms.max(0) as u64));
                entry.claimed_by = Some(owner.to_string());
                out.push(entry.msg.clone());
            }
        }
        Ok(out)
    }

    async fn renew_outbox_claim(
        &self,
        id: OutboxId,
        owner: &str,
        visibility_ms: i64,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        let Some(e) = st.outbox.iter_mut().find(|e| e.msg.id == id) else {
            return Ok(false);
        };
        if e.dispatched || e.dead_lettered || e.claimed_by.as_deref() != Some(owner) {
            return Ok(false);
        }
        e.claimed_until = Some(
            std::time::Instant::now()
                + std::time::Duration::from_millis(visibility_ms.max(0) as u64),
        );
        Ok(true)
    }

    async fn mark_dispatched(&self, id: OutboxId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(e) = st.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.dispatched = true;
        }
        Ok(())
    }

    async fn outbox_key_pending(&self, idempotency_key: &str) -> Result<bool, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .outbox
            .iter()
            .any(|e| e.msg.idempotency_key == idempotency_key && !e.dispatched && !e.dead_lettered))
    }

    async fn record_outbox_failure(&self, id: OutboxId) -> Result<u32, DbError> {
        let mut st = self.state.lock().unwrap();
        Ok(st
            .outbox
            .iter_mut()
            .find(|e| e.msg.id == id)
            .map(|e| {
                e.delivery_attempts += 1;
                e.delivery_attempts
            })
            .unwrap_or(0))
    }

    async fn dead_letter_outbox(&self, id: OutboxId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some(e) = st.outbox.iter_mut().find(|e| e.msg.id == id) {
            e.dead_lettered = true;
        }
        Ok(())
    }

    async fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError> {
        let st = self.state.lock().unwrap();
        let mut counts: HashMap<String, u64> = HashMap::new();
        for status in st.runs.values() {
            *counts
                .entry(format!("{status:?}").to_lowercase())
                .or_default() += 1;
        }
        let mut out: Vec<_> = counts.into_iter().collect();
        out.sort();
        Ok(out)
    }

    async fn outbox_depth(&self) -> Result<u64, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st
            .outbox
            .iter()
            .filter(|e| !e.dispatched && !e.dead_lettered)
            .count() as u64)
    }

    async fn put_artifacts(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        succeeded: bool,
        artifacts: &[scarab_engine::ArtifactMeta],
        at: Timestamp,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        for a in artifacts {
            st.artifacts.insert(
                (run.clone(), a.name.clone(), step.clone(), attempt.clone()),
                scarab_engine::ArtifactRecord {
                    meta: a.clone(),
                    step: step.clone(),
                    attempt: attempt.clone(),
                    succeeded,
                    created_at: at,
                },
            );
        }
        Ok(())
    }

    async fn artifacts_of_run(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::ArtifactRecord>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<_> = st
            .artifacts
            .iter()
            .filter(|((r, _, _, _), _)| r == run)
            .map(|(_, a)| a.clone())
            .collect();
        out.sort_by(|a, b| {
            (&a.meta.name, a.created_at.0, &a.attempt.0).cmp(&(
                &b.meta.name,
                b.created_at.0,
                &b.attempt.0,
            ))
        });
        Ok(out)
    }

    async fn prunable_artifact_runs(
        &self,
        cutoff: Timestamp,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunId> = st
            .runs
            .iter()
            .filter(|(run, status)| {
                status.is_terminal()
                    && st.run_created.get(*run).copied().unwrap_or(Timestamp(0)).0 < cutoff.0
                    && st.artifacts.keys().any(|(r, _, _, _)| r == *run)
            })
            .map(|(run, _)| run.clone())
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn delete_artifacts_of_run(&self, run: &RunId) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .artifacts
            .retain(|(r, _, _, _), _| r != run);
        Ok(())
    }

    async fn prunable_log_runs(
        &self,
        cutoff: Timestamp,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunId> = st
            .runs
            .iter()
            .filter(|(run, status)| {
                status.is_terminal()
                    && st.run_created.get(*run).copied().unwrap_or(Timestamp(0)).0 < cutoff.0
                    && st.logs.keys().any(|(r, _, _)| r == *run)
            })
            .map(|(run, _)| run.clone())
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn run_settlements(
        &self,
        runs: &[RunId],
    ) -> Result<Vec<scarab_engine::RunSettlement>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(runs
            .iter()
            .filter_map(|run| {
                let status = *st.runs.get(run)?;
                Some(scarab_engine::RunSettlement {
                    run: run.clone(),
                    status,
                    // The fake tracks only creation time; the retention
                    // sweeps above use it as the settle clock too.
                    settled_at: st.run_created.get(run).copied().unwrap_or(Timestamp(0)),
                })
            })
            .collect())
    }

    async fn prune_log_run(&self, run: &RunId, now: Timestamp) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        let keys: Vec<(RunId, StepId, AttemptId)> = st
            .logs
            .keys()
            .filter(|(r, _, _)| r == run)
            .cloned()
            .collect();
        for k in keys {
            mem_stream_row(&mut st, &k, now);
        }
        for ((r, _, _), s) in st.log_streams.iter_mut() {
            if r == run {
                s.state = scarab_engine::LogStreamState::Closed;
                s.pruned = true;
            }
        }
        st.log_unit_values.retain(|(r, _, _), _| r != run);
        st.log_units.retain(|(r, _, _), _| r != run);
        st.log_legacy_units.retain(|(r, _, _)| r != run);
        st.logs.retain(|(r, _, _), _| r != run);
        st.log_prune_pending.insert(run.clone(), now);
        Ok(())
    }

    async fn log_runs_to_redelete(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunId> = st
            .log_prune_pending
            .iter()
            .filter(|(_, at)| at.0 < before.0)
            .map(|(r, _)| r.clone())
            .collect();
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn forget_log_run_redelete(&self, run: &RunId) -> Result<(), DbError> {
        self.state.lock().unwrap().log_prune_pending.remove(run);
        Ok(())
    }

    async fn gc_workspace_roots(
        &self,
        terminal_cutoff: Timestamp,
    ) -> Result<Vec<(String, Timestamp)>, DbError> {
        let st = self.state.lock().unwrap();
        // Third disjunct, matching the Postgres mark query (ADR-0061 s5): a
        // PINNED run's roots are marked unconditionally, so its whole transitive
        // tree survives the sweep.
        let run_live = |run: &RunId| {
            st.runs.get(run).is_some_and(|status| {
                !status.is_terminal()
                    || st.run_created.get(run).copied().unwrap_or(Timestamp(0)).0
                        >= terminal_cutoff.0
                    || st.snapshot_pins.contains_key(run)
            })
        };
        // The pair's second half is the root's RECORDING clock — the sweeper's
        // torn-cold suppression window. The fake keeps no per-row write stamp,
        // so it reports run creation time, the same clock its TTL arm above
        // already uses; earliest wins when several runs share a root, matching
        // the Postgres `MIN` (one old recording proves the flush had time).
        let recorded = |run: &RunId| st.run_created.get(run).copied().unwrap_or(Timestamp(0));
        // Latest denorm roots + EVERY attempt's root (ADR-0056): an old
        // Take's workspace must never race the sweeper.
        let mut roots: std::collections::BTreeMap<String, Timestamp> =
            std::collections::BTreeMap::new();
        let mut note = |root: &String, at: Timestamp| {
            roots
                .entry(root.clone())
                .and_modify(|t| {
                    if at.0 < t.0 {
                        *t = at;
                    }
                })
                .or_insert(at);
        };
        for ((run, _), rec) in &st.steps {
            if let Some(root) = &rec.output {
                if run_live(run) {
                    note(root, recorded(run));
                }
            }
        }
        for ((run, _, _), e) in &st.attempt_evidence {
            if let Some(root) = &e.output {
                if run_live(run) {
                    note(root, recorded(run));
                }
            }
        }
        Ok(roots.into_iter().collect())
    }

    async fn pin_run_snapshots(
        &self,
        run: &RunId,
        by: Option<&str>,
        at: Timestamp,
    ) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        if !st.runs.contains_key(run) {
            return Ok(false);
        }
        st.snapshot_pins
            .insert(run.clone(), (by.map(str::to_string), at));
        Ok(true)
    }

    async fn unpin_run_snapshots(&self, run: &RunId) -> Result<bool, DbError> {
        let mut st = self.state.lock().unwrap();
        if !st.runs.contains_key(run) {
            return Ok(false);
        }
        st.snapshot_pins.remove(run);
        Ok(true)
    }

    async fn run_snapshot_retention(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::SnapshotRetention>, DbError> {
        let st = self.state.lock().unwrap();
        let Some(status) = st.runs.get(run).copied() else {
            return Ok(None);
        };
        let pin = st.snapshot_pins.get(run).cloned();
        Ok(Some(scarab_engine::SnapshotRetention {
            terminal: status.is_terminal(),
            // The fake tracks only creation time, and `gc_workspace_roots` above
            // already uses it as the TTL clock — so the two agree here too. The
            // real adapter uses `updated_at` (the settle instant).
            settled_at: st.run_created.get(run).copied().unwrap_or(Timestamp(0)),
            pinned_at: pin.as_ref().map(|(_, at)| *at),
            pinned_by: pin.and_then(|(by, _)| by),
        }))
    }

    async fn forget_workspace_root(&self, root: &str) -> Result<u32, DbError> {
        let mut st = self.state.lock().unwrap();
        let mut cleared = 0u32;
        for rec in st.steps.values_mut() {
            if rec.output.as_deref() == Some(root) {
                rec.output = None;
                cleared += 1;
            }
        }
        for e in st.attempt_evidence.values_mut() {
            if e.output.as_deref() == Some(root) {
                e.output = None;
                cleared += 1;
            }
        }
        Ok(cleared)
    }

    async fn release_lease(&self, resource: &str, owner: &str) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some((holder, expires, _)) = st.leases.get_mut(resource) {
            if holder == owner {
                *expires = std::time::Instant::now();
            }
        }
        Ok(())
    }

    async fn live_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError> {
        let st = self.state.lock().unwrap();
        let now = std::time::Instant::now();
        Ok(resources
            .iter()
            .filter(|r| {
                st.leases
                    .get(*r)
                    .is_some_and(|(_, expires, _)| now < *expires)
            })
            .cloned()
            .collect())
    }

    async fn lease(&self, resource: &str, owner: &str, ttl_ms: i64) -> Result<Lease, DbError> {
        // Real lease semantics (the PG adapter's contract): the holder renews
        // and keeps its term; a peer only takes over an EXPIRED lease, and the
        // takeover starts the next term (git-bug aaf4e3e). Wall-clock via
        // Instant — a process-local fake needs no injected clock for expiry.
        // Under the state lock, so a takeover is ordered before or after any
        // fenced write, never inside one.
        let mut st = self.state.lock().unwrap();
        let now = std::time::Instant::now();
        let ttl = std::time::Duration::from_millis(ttl_ms.max(0) as u64);
        let current = st.leases.get(resource).cloned();
        let (holder, term) = match current {
            None => (owner.to_string(), 1),
            Some((holder, _, term)) if holder == owner => (holder, term),
            Some((holder, expires, term)) if now < expires => {
                return Ok(Lease {
                    owner: holder,
                    expires_at: Timestamp(ttl_ms),
                    term,
                })
            }
            Some((_, _, term)) => (owner.to_string(), term + 1),
        };
        st.leases
            .insert(resource.to_string(), (holder.clone(), now + ttl, term));
        Ok(Lease {
            owner: holder,
            expires_at: Timestamp(ttl_ms),
            term,
        })
    }
}
