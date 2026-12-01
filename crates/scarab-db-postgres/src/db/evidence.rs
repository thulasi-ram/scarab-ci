//! `impl EvidenceStore for PostgresDb`: step and Attempt evidence: outputs,
//! results, inputs and artifacts.

use scarab_engine::stores::EvidenceStore;

use crate::*;

#[async_trait]
impl EvidenceStore for PostgresDb {
    async fn set_step_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        snapshot: &str,
        identity: Option<&str>,
    ) -> Result<(), DbError> {
        // One transaction (ADR-0056): the attempt's immutable evidence copy
        // and the step's latest-evidence denormalization (+ its provenance
        // stamp) move together or not at all. The identity travels in the same
        // statement as the root it describes — a row with one and not the other
        // would be a snapshot whose content nobody can compare (ADR-0061 s8).
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query(
            "UPDATE step_runs
             SET output_snapshot = $3,
                 output_identity = $5,
                 evidence_attempt = $4,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(snapshot)
        .bind(&attempt.0)
        .bind(identity)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sqlx::query(
            "UPDATE attempts
             SET output_snapshot = $4, output_identity = $5
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(snapshot)
        .bind(identity)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn step_output_identity(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<String>, DbError> {
        // COALESCE is the fallback the port documents, in SQL: a row written
        // before ADR-0061 s8 has no identity, and comparing by its root is the
        // pre-identity behaviour — it cascades where it might have skipped.
        let row = sqlx::query(
            "SELECT COALESCE(output_identity, output_snapshot) AS cmp
             FROM step_runs WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("cmp")))
    }

    async fn step_output(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        let row =
            sqlx::query("SELECT output_snapshot FROM step_runs WHERE run_id = $1 AND step_id = $2")
                .bind(&run.0)
                .bind(&step.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("output_snapshot")))
    }

    async fn attempt_output(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        let row = sqlx::query(
            "SELECT output_snapshot FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("output_snapshot")))
    }

    async fn set_step_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let json = serde_json::to_value(results).map_err(|e| DbError::Other(e.to_string()))?;
        // One transaction (ADR-0056) — see `set_step_output`.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query(
            "UPDATE step_runs
             SET results = $3,
                 evidence_attempt = $4,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&json)
        .bind(&attempt.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sqlx::query(
            "UPDATE attempts SET results = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(&json)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn ingest_attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        results: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let json = serde_json::to_value(results).map_err(|e| DbError::Other(e.to_string()))?;
        // One transaction with the step row locked: a finalize's status CAS
        // (which locks the same row) either committed first — the step is no
        // longer `running` here — or waits for this write. An early return
        // drops `tx`, which rolls it back.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM step_runs WHERE run_id = $1 AND step_id = $2 FOR UPDATE",
        )
        .bind(&run.0)
        .bind(&step.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        if status.as_deref() != Some(step_status_str(StepStatus::Running)) {
            return Err(DbError::Conflict);
        }
        let frontier = attempts_on(&mut *tx, run, step).await?;
        if frontier.last().map(|a| &a.id) != Some(attempt) {
            return Err(DbError::Conflict);
        }
        sqlx::query(
            "UPDATE step_runs
             SET results = $3,
                 evidence_attempt = $4,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&json)
        .bind(&attempt.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sqlx::query(
            "UPDATE attempts SET results = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(&json)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn step_results(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        let row = sqlx::query("SELECT results FROM step_runs WHERE run_id = $1 AND step_id = $2")
            .bind(&run.0)
            .bind(&step.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        match row.and_then(|r| r.get::<Option<Value>, _>("results")) {
            Some(v) => serde_json::from_value(v).map_err(|e| DbError::Other(e.to_string())),
            None => Ok(std::collections::BTreeMap::new()),
        }
    }

    async fn attempt_results(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        let row = sqlx::query(
            "SELECT results FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        match row.and_then(|r| r.get::<Option<Value>, _>("results")) {
            Some(v) => serde_json::from_value(v).map_err(|e| DbError::Other(e.to_string())),
            None => Ok(std::collections::BTreeMap::new()),
        }
    }

    async fn step_evidence_attempt(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<AttemptId>, DbError> {
        let row = sqlx::query(
            "SELECT evidence_attempt FROM step_runs WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row
            .and_then(|r| r.get::<Option<String>, _>("evidence_attempt"))
            .map(AttemptId))
    }

    async fn set_attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        consumed: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), DbError> {
        let json = serde_json::to_value(consumed).map_err(|e| DbError::Other(e.to_string()))?;
        sqlx::query(
            "UPDATE attempts SET consumed = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(json)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn attempt_consumed(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<std::collections::BTreeMap<String, String>, DbError> {
        let row = sqlx::query(
            "SELECT consumed FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        match row.and_then(|r| r.get::<Option<Value>, _>("consumed")) {
            Some(v) => serde_json::from_value(v).map_err(|e| DbError::Other(e.to_string())),
            None => Ok(std::collections::BTreeMap::new()),
        }
    }

    async fn set_attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        steps: &[StepId],
    ) -> Result<(), DbError> {
        let ids: Vec<&str> = steps.iter().map(|s| s.0.as_str()).collect();
        let json = serde_json::to_value(ids).map_err(|e| DbError::Other(e.to_string()))?;
        sqlx::query(
            "UPDATE attempts SET workspace_input_steps = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(json)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn attempt_workspace_input_steps(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        let row = sqlx::query(
            "SELECT workspace_input_steps FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        match row.and_then(|r| r.get::<Option<Value>, _>("workspace_input_steps")) {
            Some(v) => serde_json::from_value::<Vec<String>>(v)
                .map(|ids| Some(ids.into_iter().map(StepId).collect()))
                .map_err(|e| DbError::Other(e.to_string())),
            None => Ok(None),
        }
    }

    async fn set_step_input(
        &self,
        run: &RunId,
        step: &StepId,
        signature: Option<&str>,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE step_runs
             SET input_signature = $3,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(signature)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn step_input(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        let row =
            sqlx::query("SELECT input_signature FROM step_runs WHERE run_id = $1 AND step_id = $2")
                .bind(&run.0)
                .bind(&step.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("input_signature")))
    }

    async fn set_step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        inputs: &[StepId],
    ) -> Result<(), DbError> {
        let ids: Vec<&str> = inputs.iter().map(|s| s.0.as_str()).collect();
        let json = serde_json::to_value(&ids).map_err(|e| DbError::Other(e.to_string()))?;
        sqlx::query(
            "UPDATE step_runs
             SET explicit_inputs = $3,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(json)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn step_inputs(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<Vec<StepId>>, DbError> {
        let row =
            sqlx::query("SELECT explicit_inputs FROM step_runs WHERE run_id = $1 AND step_id = $2")
                .bind(&run.0)
                .bind(&step.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        let Some(value) = row.and_then(|r| r.get::<Option<Value>, _>("explicit_inputs")) else {
            return Ok(None);
        };
        let ids: Vec<String> =
            serde_json::from_value(value).map_err(|e| DbError::Other(e.to_string()))?;
        Ok(Some(ids.into_iter().map(StepId).collect()))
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
        for a in artifacts {
            // Immutable per attempt (ADR-0056): the conflict target includes
            // the attempt, so only a re-drive of the SAME fenced attempt
            // overwrites (deterministic — same bytes); a new attempt writes a
            // new version and prior evidence survives.
            sqlx::query(
                "INSERT INTO artifacts
                     (run_id, name, step_id, attempt_id, succeeded, size, content_type,
                      object_key, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
                 ON CONFLICT (run_id, name, step_id, attempt_id) DO UPDATE SET
                     succeeded = EXCLUDED.succeeded,
                     size = EXCLUDED.size,
                     content_type = EXCLUDED.content_type,
                     object_key = EXCLUDED.object_key",
            )
            .bind(&run.0)
            .bind(&a.name)
            .bind(&step.0)
            .bind(&attempt.0)
            .bind(succeeded)
            .bind(a.size as i64)
            .bind(&a.content_type)
            .bind(&a.object_key)
            .bind(at.0)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        }
        Ok(())
    }

    async fn artifacts_of_run(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::ArtifactRecord>, DbError> {
        let rows = sqlx::query(
            "SELECT name, step_id, attempt_id, succeeded, size, content_type, object_key,
                    created_at
             FROM artifacts
             WHERE run_id = $1 ORDER BY name, created_at, attempt_id",
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| scarab_engine::ArtifactRecord {
                meta: scarab_engine::ArtifactMeta {
                    name: r.get::<String, _>("name"),
                    size: r.get::<i64, _>("size") as u64,
                    content_type: r.get::<String, _>("content_type"),
                    object_key: r.get::<String, _>("object_key"),
                },
                step: StepId(r.get::<String, _>("step_id")),
                attempt: AttemptId(r.get::<String, _>("attempt_id")),
                succeeded: r.get::<bool, _>("succeeded"),
                created_at: Timestamp(r.get::<i64, _>("created_at")),
            })
            .collect())
    }
}
