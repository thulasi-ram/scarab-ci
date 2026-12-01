//! `impl EvidenceStore for InMemoryDb`: step and Attempt evidence: outputs,
//! results, inputs and artifacts.

use async_trait::async_trait;
use scarab_engine::stores::EvidenceStore;
use scarab_engine::{AttemptId, DbError, RunId, StepId, StepStatus, Timestamp};

use super::{attempt_order_key, InMemoryDb};

#[async_trait]
impl EvidenceStore for InMemoryDb {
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
}
