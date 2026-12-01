//! `impl EvidenceStore for InMemoryDb`: step and Attempt evidence: outputs,
//! results, inputs and artifacts.

use async_trait::async_trait;
use scarab_engine::stores::EvidenceStore;
use scarab_engine::{AttemptId, DbError, RunId, StepId, StepStatus, Timestamp};

use super::{attempt_order_key, InMemoryDb, InMemoryState};

impl InMemoryState {
    fn set_step_output(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        snapshot: &str,
        identity: Option<&str>,
    ) -> Result<(), DbError> {
        let rec = self
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .ok_or(DbError::Conflict)?;
        rec.output = Some(snapshot.to_string());
        rec.output_identity = identity.map(str::to_string);
        rec.evidence_attempt = Some(attempt.clone());
        self.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .output = Some(snapshot.to_string());
        Ok(())
    }

    fn attempt_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        Ok(self
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .and_then(|e| e.output.clone()))
    }

    fn step_output(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.output.clone()))
    }

    fn step_output_identity(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        // Same fallback the Postgres adapter does with COALESCE: no recorded
        // identity means compare by the root (ADR-0061 s8).
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.output_identity.clone().or_else(|| r.output.clone())))
    }

    fn set_step_results(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let rec = self
            .steps
            .get_mut(&(run.clone(), step.clone()))
            .ok_or(DbError::Conflict)?;
        rec.results = results.clone();
        rec.evidence_attempt = Some(attempt.clone());
        self.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .results = results.clone();
        Ok(())
    }

    fn ingest_attempt_results(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let rec = self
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
        self.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .results = results.clone();
        Ok(())
    }

    fn attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .map(|e| e.results.clone())
            .unwrap_or_default())
    }

    fn step_evidence_attempt(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<AttemptId>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.evidence_attempt.clone()))
    }

    fn set_attempt_consumed(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        consumed: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), DbError> {
        self.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .consumed = consumed.clone();
        Ok(())
    }

    fn attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, String>, DbError> {
        Ok(self
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .map(|e| e.consumed.clone())
            .unwrap_or_default())
    }

    fn set_attempt_workspace_input_steps(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        steps: &[StepId],
    ) -> Result<(), DbError> {
        self.attempt_evidence
            .entry((run.clone(), step.clone(), attempt.clone()))
            .or_default()
            .workspace_input_steps = Some(steps.to_vec());
        Ok(())
    }

    fn attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        Ok(self
            .attempt_evidence
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .and_then(|e| e.workspace_input_steps.clone()))
    }

    fn step_results(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .map(|r| r.results.clone())
            .unwrap_or_default())
    }

    fn set_step_input(
        &mut self,
        run: &RunId,
        step: &StepId,
        signature: Option<&str>,
    ) -> Result<(), DbError> {
        if let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) {
            rec.input = signature.map(|s| s.to_string());
        }
        Ok(())
    }

    fn step_input(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.input.clone()))
    }

    fn set_step_inputs(
        &mut self,
        run: &RunId,
        step: &StepId,
        inputs: &[StepId],
    ) -> Result<(), DbError> {
        if let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) {
            rec.explicit_inputs = Some(inputs.to_vec());
        }
        Ok(())
    }

    fn step_inputs(&self, run: &RunId, step: &StepId) -> Result<Option<Vec<StepId>>, DbError> {
        Ok(self
            .steps
            .get(&(run.clone(), step.clone()))
            .and_then(|r| r.explicit_inputs.clone()))
    }

    fn put_artifacts(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        succeeded: bool,
        artifacts: &[scarab_engine::ArtifactMeta],
        at: Timestamp,
    ) -> Result<(), DbError> {
        for a in artifacts {
            self.artifacts.insert(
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

    fn artifacts_of_run(&self, run: &RunId) -> Result<Vec<scarab_engine::ArtifactRecord>, DbError> {
        let mut out: Vec<_> = self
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
        self.state()
            .set_step_output(run, step, attempt, snapshot, identity)
    }

    async fn attempt_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        self.state().attempt_output(run, step, attempt)
    }

    async fn step_output(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        self.state().step_output(run, step)
    }

    async fn step_output_identity(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<String>, DbError> {
        self.state().step_output_identity(run, step)
    }

    async fn set_step_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.state().set_step_results(run, step, attempt, results)
    }

    async fn ingest_attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.state()
            .ingest_attempt_results(run, step, attempt, results)
    }

    async fn attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        self.state().attempt_results(run, step, attempt)
    }

    async fn step_evidence_attempt(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<AttemptId>, DbError> {
        self.state().step_evidence_attempt(run, step)
    }

    async fn set_attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        consumed: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), DbError> {
        self.state()
            .set_attempt_consumed(run, step, attempt, consumed)
    }

    async fn attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, String>, DbError> {
        self.state().attempt_consumed(run, step, attempt)
    }

    async fn set_attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        steps: &[StepId],
    ) -> Result<(), DbError> {
        self.state()
            .set_attempt_workspace_input_steps(run, step, attempt, steps)
    }

    async fn attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        self.state()
            .attempt_workspace_input_steps(run, step, attempt)
    }

    async fn step_results(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        self.state().step_results(run, step)
    }

    async fn set_step_input(
        &self,
        run: &RunId,
        step: &StepId,
        signature: Option<&str>,
    ) -> Result<(), DbError> {
        self.state().set_step_input(run, step, signature)
    }

    async fn step_input(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        self.state().step_input(run, step)
    }

    async fn set_step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        inputs: &[StepId],
    ) -> Result<(), DbError> {
        self.state().set_step_inputs(run, step, inputs)
    }

    async fn step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        self.state().step_inputs(run, step)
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
        self.state()
            .put_artifacts(run, step, attempt, succeeded, artifacts, at)
    }

    async fn artifacts_of_run(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::ArtifactRecord>, DbError> {
        self.state().artifacts_of_run(run)
    }
}
