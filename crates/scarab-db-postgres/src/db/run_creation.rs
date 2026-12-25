//! `impl RunCreationStore for PostgresDb`: Run creation, delivery outcomes
//! and refused Runs.

use scarab_engine::stores::RunCreationStore;

use crate::*;

#[async_trait]
impl RunCreationStore for PostgresDb {
    async fn create_run(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        sqlx::query(
            "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at,
                               status_claimed_at)
             VALUES ($1, $2, $3, $4, $5, $5, $5)",
        )
        .bind(&run.0)
        .bind(run_status_str(RunStatus::Pending))
        .bind(ir_version as i32)
        .bind(event_schema_version as i32)
        .bind(at.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn begin_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        at: Timestamp,
    ) -> Result<(), DbError> {
        let mut conn = self.pool().acquire().await.map_err(db_err)?;
        insert_creating_run(
            &mut conn,
            &run.0,
            ir_version,
            event_schema_version,
            None,
            at.0,
        )
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn begin_keyed_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        start: &scarab_engine::RunStartKey,
        at: Timestamp,
    ) -> Result<scarab_engine::KeyedRunWrite, DbError> {
        let row = StartKeyRow {
            key: &start.key,
            request: &start.request,
        };
        let mut conn = self.pool().acquire().await.map_err(db_err)?;
        let inserted = insert_creating_run(
            &mut conn,
            &run.0,
            ir_version,
            event_schema_version,
            Some(row),
            at.0,
        )
        .await
        .map_err(db_err)?;
        match inserted {
            RunRowInsert::Written => Ok(scarab_engine::KeyedRunWrite::Written),
            RunRowInsert::KeyHeld => Ok(scarab_engine::KeyedRunWrite::Held),
            RunRowInsert::KeysUnenforced => Err(DbError::StartKeysUnenforced),
        }
    }

    async fn start_key_holder(
        &self,
        key: &str,
    ) -> Result<Option<scarab_engine::StartKeyHolder>, DbError> {
        // Read again after a key was taken from an ended Run: another request
        // may have it by then.
        loop {
            let row = sqlx::query(
                "SELECT id, start_request, status, creating, created_at FROM runs
                 WHERE start_key = $1",
            )
            .bind(key)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
            let Some(r) = row else {
                return Ok(None);
            };
            let holder = scarab_engine::StartKeyHolder {
                run: RunId(r.get("id")),
                request: r.get("start_request"),
                status: run_status_from_str(r.get("status"))?,
                creating: r.get("creating"),
                created_at: Timestamp(r.get("created_at")),
            };
            if !holder.creating || holder.status == RunStatus::Pending {
                return Ok(Some(holder));
            }
            release_ended_start_key(self.pool(), key)
                .await
                .map_err(db_err)?;
        }
    }

    async fn finish_run_creation(&self, run: &RunId) -> Result<bool, DbError> {
        // A compare-and-set (ADR-0083 §4): a run the sweep or a failed write
        // ended, or a redelivery replaced, while it was being written stays
        // as it is.
        let done = sqlx::query(
            "UPDATE runs SET creating = FALSE
             WHERE id = $1 AND creating AND status = 'pending' AND replaced_by IS NULL",
        )
        .bind(&run.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(done.rows_affected() == 1)
    }

    async fn begin_delivery_run_creation(
        &self,
        run: &RunId,
        ir_version: u32,
        event_schema_version: u32,
        claim: &scarab_engine::DeliveryRunClaim,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        delivery::begin_delivery_run_creation(
            self.pool(),
            run,
            ir_version,
            event_schema_version,
            claim,
        )
        .await
    }

    async fn run_creation_state(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunCreationState>, DbError> {
        delivery::run_creation_state(self.pool(), run).await
    }

    async fn record_delivery_refusal(
        &self,
        key: &scarab_engine::DeliveryPipeline,
        refusal: &scarab_engine::DeliveryRefusal,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        delivery::record_delivery_refusal(self.pool(), key, refusal).await
    }

    async fn record_delivery_outcome(
        &self,
        key: &scarab_engine::DeliveryPipeline,
        outcome: scarab_engine::DeliveryOutcomeKind,
        at: Timestamp,
    ) -> Result<scarab_engine::OutcomeWrite, DbError> {
        delivery::record_delivery_outcome(self.pool(), key, outcome, at).await
    }

    async fn delivery_outcomes(
        &self,
        connection_id: &str,
        delivery_id: &str,
    ) -> Result<Vec<scarab_engine::DeliveryOutcome>, DbError> {
        delivery::delivery_outcomes(self.pool(), connection_id, delivery_id).await
    }

    async fn head_moved(&self, q: &scarab_engine::HeadQuery) -> Result<bool, DbError> {
        delivery::head_moved(self.pool(), q).await
    }

    async fn run_creation_unfinished(&self, run: &RunId) -> Result<bool, DbError> {
        let row = sqlx::query("SELECT creating FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.is_some_and(|r| r.get::<bool, _>("creating")))
    }

    async fn unfinished_creations_before(
        &self,
        created_before: Timestamp,
    ) -> Result<Vec<RunId>, DbError> {
        let rows = sqlx::query(
            "SELECT id FROM runs WHERE creating AND status = 'pending' AND created_at < $1
             ORDER BY created_at",
        )
        .bind(created_before.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| RunId(r.get::<String, _>("id")))
            .collect())
    }

    async fn record_refused_run(&self, r: &scarab_engine::RefusedRun) -> Result<(), DbError> {
        delivery::insert_refused_run(self.pool(), r)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    /// The Project name is compared ignoring ASCII case, as a role on it is
    /// (pre-release review 0.14.0 A2).
    async fn refused_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::RefusedRun>, DbError> {
        let rows = sqlx::query(
            "SELECT id, org, project, pipeline, trigger_kind, actor, git_ref, sha, title,
                    reason_kind, message, errors, created_at
             FROM refused_runs
             WHERE org = $1
               AND lower(project COLLATE \"C\") = lower($2 COLLATE \"C\")
             ORDER BY created_at DESC, id DESC
             LIMIT $3",
        )
        .bind(org)
        .bind(project)
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| scarab_engine::RefusedRun {
                id: r.get("id"),
                org: r.get("org"),
                project: r.get("project"),
                pipeline: r.get("pipeline"),
                trigger_kind: r.get("trigger_kind"),
                actor: r.get("actor"),
                git_ref: r.get("git_ref"),
                sha: r.get("sha"),
                title: r.get("title"),
                reason_kind: r.get("reason_kind"),
                message: r.get("message"),
                errors: r.get("errors"),
                created_at: Timestamp(r.get("created_at")),
            })
            .collect())
    }
}
