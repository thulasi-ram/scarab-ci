//! `impl Db for PostgresDb`: the engine's `Db` port on Postgres. One trait
//! impl is one block, so the whole port's SQL lives here; the shared helpers
//! it calls stay in the crate root and in `delivery`.

mod admission;
mod cache;
mod evidence;
mod gates;
mod journal;
mod leases;
mod logs;
mod retention;
mod run_creation;
mod run_facts;
mod steps;

use super::*;

#[async_trait]
impl Db for PostgresDb {
    async fn create_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // Idempotent on {run, take, name} (ADR-0058): a re-tick / crash resume
        // never provisions a second instance.
        let mut tx = self.begin_maybe_fenced(leader).await?;
        sqlx::query(
            "INSERT INTO run_services (run_id, take, name, status, created_at, updated_at)
             VALUES ($1, $2, $3, 'starting', $4, $4)
             ON CONFLICT (run_id, take, name) DO NOTHING",
        )
        .bind(&run.0)
        .bind(take)
        .bind(name)
        .bind(at.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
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
        // COALESCE keeps a previously-recorded handle when this update omits one.
        let mut tx = self.begin_maybe_fenced(leader).await?;
        sqlx::query(
            "UPDATE run_services
                SET status = $4, handle = COALESCE($5, handle),
                    updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND take = $2 AND name = $3",
        )
        .bind(&run.0)
        .bind(take)
        .bind(name)
        .bind(status.as_str())
        .bind(handle)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError> {
        let rows = sqlx::query(
            "SELECT run_id, take, name, status, handle, created_at
             FROM run_services WHERE run_id = $1 ORDER BY name, take",
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        rows.into_iter()
            .map(|r| {
                let status = r.get::<String, _>("status");
                Ok(RunService {
                    run: RunId(r.get::<String, _>("run_id")),
                    take: r.get::<i64, _>("take"),
                    name: r.get::<String, _>("name"),
                    status: ServiceStatus::from_str(&status).ok_or_else(|| {
                        DbError::Other(format!("unknown run_service status `{status}`"))
                    })?,
                    handle: r.get::<Option<String>, _>("handle"),
                    created_at: Timestamp(r.get::<i64, _>("created_at")),
                })
            })
            .collect()
    }

    async fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        let row = sqlx::query("SELECT status FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        row.map(|r| run_status_from_str(r.get::<String, _>("status")))
            .transpose()
    }

    async fn run_reopen_generation(&self, run: &RunId) -> Result<u64, DbError> {
        let row = sqlx::query("SELECT reopen_generation FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.map_or(0, |r| r.get::<i64, _>("reopen_generation") as u64))
    }

    async fn active_runs(&self) -> Result<Vec<RunId>, DbError> {
        // Priority order (higher first, then oldest) so the admission pass hands
        // scarce capacity to higher-priority work before lower (ADR-0011, 0032).
        let rows = sqlx::query(
            "SELECT id FROM runs WHERE status IN ('pending', 'running', 'suspended')
               AND NOT creating
             ORDER BY priority DESC, created_at",
        )
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| RunId(r.get::<String, _>("id")))
            .collect())
    }

    async fn list_runs(&self, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let rows = sqlx::query(&run_summaries_sql(
            "SELECT * FROM runs
             ORDER BY created_at DESC, id DESC
             LIMIT $1",
        ))
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        rows.into_iter().map(run_summary_from_row).collect()
    }

    async fn list_runs_for_org(&self, org: &str, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        // `runs_tenant_idx` leads with `tenant_org`.
        let rows = sqlx::query(&run_summaries_sql(
            "SELECT * FROM runs
             WHERE tenant_org = $1
             ORDER BY created_at DESC, id DESC
             LIMIT $2",
        ))
        .bind(org)
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        rows.into_iter().map(run_summary_from_row).collect()
    }

    async fn list_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        filter: &scarab_engine::RunListFilter,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        // A NULL parameter disengages its filter. Both apply in the WHERE,
        // before the LIMIT, so a filtered page is the newest matches.
        let rows = sqlx::query(&run_summaries_sql(
            "SELECT * FROM runs
             WHERE tenant_org = $1 AND tenant_project = $2
               AND ($3::text IS NULL OR deploy_environment = $3)
               AND ($4::boolean IS NULL OR is_deploy_run = $4)
             ORDER BY created_at DESC, id DESC
             LIMIT $5",
        ))
        .bind(org)
        .bind(project)
        .bind(filter.environment.as_deref())
        .bind(filter.deploy)
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        rows.into_iter().map(run_summary_from_row).collect()
    }

    async fn projects_with_runs_in(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<String>, DbError> {
        sqlx::query_scalar(
            "SELECT deploy_project FROM runs
             WHERE deploy_org = $1 AND deploy_environment = $2 AND deploy_project IS NOT NULL
             GROUP BY deploy_project
             ORDER BY deploy_project COLLATE \"C\"",
        )
        .bind(org)
        .bind(environment)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    async fn record_transition(
        &self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<(), DbError> {
        // Optimistic concurrency: the UPDATE only fires if the row is still in
        // `from`. Zero rows affected means a concurrent/duplicate writer already
        // moved it (e.g. a crashed worker re-driving) → Conflict, not a second
        // advance. This is the state-table guard behind exactly-once admission.
        if !cas_run_status(self.pool(), run, from, to, None).await? {
            return Err(DbError::Conflict);
        }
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
        // ONE transaction: the CAS takes the run row's lock first, so a
        // competing CAS waits and then sees the committed status (Conflict).
        // An early return drops `tx`, which rolls everything back. A leader's
        // transition is fenced on its term in this same transaction.
        let mut tx = self.begin_maybe_fenced(leader).await?;
        if !cas_run_status(&mut *tx, run, from, to, Some(generation)).await? {
            tx.rollback().await.map_err(db_err)?;
            return Err(DbError::Conflict);
        }
        for event in events {
            insert_event(&mut *tx, event).await?;
        }
        for msg in outbox {
            insert_outbox(&mut *tx, msg).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError> {
        let rows = sqlx::query("SELECT status, count(*) AS n FROM runs GROUP BY status")
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get::<String, _>("status"), r.get::<i64, _>("n") as u64))
            .collect())
    }
}
