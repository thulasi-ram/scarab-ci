//! `impl RunCreationStore for InMemoryDb`: Run creation, delivery outcomes
//! and refused Runs.

use async_trait::async_trait;
use scarab_engine::stores::RunCreationStore;
use scarab_engine::{DbError, RunId, RunStatus, Timestamp};

use super::{enqueue_outbox_locked, InMemoryDb, InMemoryState};

#[async_trait]
impl RunCreationStore for InMemoryDb {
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
}

/// Whether a redelivery may replace `run` (ADR-0083 §4; the Postgres
/// store's `FOR UPDATE` guard): its creation never finished, it has ended
/// (no try may still finish it), and nothing replaced it yet.
fn replaceable(st: &InMemoryState, run: &RunId) -> bool {
    st.creating.contains(run)
        && st.runs.get(run).is_some_and(|s| *s != RunStatus::Pending)
        && !st.run_replaced_by.contains_key(run)
}

/// A delivery outcome's key in the in-memory state.
fn outcome_key(k: &scarab_engine::DeliveryPipeline) -> (String, String, String) {
    (
        k.connection_id.clone(),
        k.delivery_id.clone(),
        k.pipeline.clone(),
    )
}
