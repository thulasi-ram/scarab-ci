//! `impl RunStore for PostgresDb`: Run status, transitions, lists and
//! shared services.

use scarab_engine::stores::RunStore;
use scarab_engine::{
    ending_outbox_message, InterventionWrite, ProjectCommit, RunGuard, RunIntervention,
    StatusClaim, StepChange,
};

use crate::*;

#[async_trait]
impl RunStore for PostgresDb {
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
        // COALESCE keeps a previously-recorded handle when this update omits
        // one. A torn-down row stays torn down (see the port).
        let mut tx = self.begin_maybe_fenced(leader).await?;
        sqlx::query(
            "UPDATE run_services
                SET status = CASE WHEN status = 'torn-down' THEN status ELSE $4 END,
                    handle = COALESCE($5, handle),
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

    async fn record_service_handle(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        handle: &str,
        teardown: &OutboxMessage,
    ) -> Result<bool, DbError> {
        // The run row first, FOR SHARE, as every writer that ends a Run
        // locks it (ADR-0087's order: run, then its rows): an ending that
        // commits first is seen here as a terminal Run, and one that
        // commits after waits for this write and its teardown then reads
        // the handle (see the port).
        let mut tx = self.begin_maybe_fenced(leader).await?;
        let run_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM runs WHERE id = $1 FOR SHARE")
                .bind(&run.0)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let status: Option<String> = sqlx::query_scalar(
            "UPDATE run_services
                SET handle = $4,
                    updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND take = $2 AND name = $3
             RETURNING status",
        )
        .bind(&run.0)
        .bind(take)
        .bind(name)
        .bind(handle)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(status) = status else {
            tx.commit().await.map_err(db_err)?;
            return Ok(false);
        };
        let service_live = ServiceStatus::parse(&status).is_some_and(|s| !s.is_terminal());
        let run_live = match run_status {
            Some(s) => !run_status_from_str(s)?.is_terminal(),
            None => false,
        };
        let live = service_live && run_live;
        if !live {
            insert_outbox(&mut *tx, teardown).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(live)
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
                    status: ServiceStatus::parse(&status).ok_or_else(|| {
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
        let rows = sqlx::query(sql::runs::ACTIVE)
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

    async fn list_runs_in(
        &self,
        tenants: &scarab_engine::TenantScope,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        // The scope is in the WHERE, before the LIMIT, so another tenant's
        // newer Runs cannot push the scope's own off the page.
        let (every, orgs, p_orgs, p_names) = tenants.as_arrays();
        // One whole org (`GET /v1/runs?org=`): the plain predicate, which
        // the planner serves from `runs_tenant_idx`; the general one's OR
        // over a subquery is a filter on a scan of every Run. Same rows.
        if let ([org], false, true) = (orgs.as_slice(), every, p_orgs.is_empty()) {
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
            return rows.into_iter().map(run_summary_from_row).collect();
        }
        let rows = sqlx::query(&run_summaries_sql(&format!(
            "SELECT * FROM runs r
             WHERE {TENANT_SCOPE_CONDITION}
             ORDER BY created_at DESC, id DESC
             LIMIT $5"
        )))
        .bind(every)
        .bind(orgs)
        .bind(p_orgs)
        .bind(p_names)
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
        // before the LIMIT, so a filtered page is the newest matches. The
        // Project name is compared ignoring ASCII case, as a role on it is
        // (pre-release review 0.14.0 A2), written as
        // `runs_tenant_project_key_idx` (migration 0132) has it.
        let rows = sqlx::query(&run_summaries_sql(
            "SELECT * FROM runs
             WHERE tenant_org = $1
               AND lower(tenant_project COLLATE \"C\") = lower($2 COLLATE \"C\")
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

    async fn recent_runs_by_pipeline(
        &self,
        org: &str,
        project: &str,
        after: &str,
        pipelines: u32,
        runs: u32,
    ) -> Result<Vec<scarab_engine::PipelineRecentRuns>, DbError> {
        // Postgres has no skip scan, so `names` is one written out: each
        // round is one descent of `runs_pipeline_recent_idx` (0187) to the
        // next name, and the LIMIT over it stops the rounds. Then the newest
        // Runs of each name, from the same index. `length(…) <= 200` is the
        // index's own predicate, repeated so the planner uses it: a Run is
        // stamped with at most that many characters.
        const OF_PROJECT: &str = "r.tenant_org = $1
               AND lower(r.tenant_project COLLATE \"C\") = lower($2 COLLATE \"C\")
               AND length(r.pipeline) <= 200";
        let rows = sqlx::query(&format!(
            "WITH RECURSIVE names AS (
                 (SELECT r.pipeline FROM runs r
                  WHERE {OF_PROJECT} AND r.pipeline > $5
                  ORDER BY r.pipeline LIMIT 1)
                 UNION ALL
                 SELECT (SELECT r.pipeline FROM runs r
                         WHERE {OF_PROJECT} AND r.pipeline > n.pipeline
                         ORDER BY r.pipeline LIMIT 1)
                 FROM names n WHERE n.pipeline IS NOT NULL
             )
             SELECT n.pipeline, l.id, l.run_number, l.status, l.created_at, l.updated_at
             FROM (SELECT pipeline FROM names WHERE pipeline IS NOT NULL LIMIT $3) n
             CROSS JOIN LATERAL (
                 SELECT r.id, r.run_number, r.status, r.created_at, r.updated_at
                 FROM runs r
                 WHERE {OF_PROJECT} AND r.pipeline = n.pipeline
                 ORDER BY r.created_at DESC, r.id DESC
                 LIMIT $4
             ) l
             ORDER BY n.pipeline, l.created_at DESC, l.id DESC"
        ))
        .bind(org)
        .bind(project)
        .bind(pipelines as i64)
        .bind(runs as i64)
        .bind(after)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        let mut out: Vec<scarab_engine::PipelineRecentRuns> = Vec::new();
        for r in rows {
            let pipeline: String = r.get("pipeline");
            let run = scarab_engine::PipelineRecentRun {
                run: RunId(r.get("id")),
                run_number: r.get("run_number"),
                status: run_status_from_str(r.get("status"))?,
                created_at: Timestamp(r.get("created_at")),
                updated_at: Timestamp(r.get("updated_at")),
            };
            match out.last_mut().filter(|p| p.pipeline == pipeline) {
                Some(p) => p.runs.push(run),
                None => out.push(scarab_engine::PipelineRecentRuns {
                    pipeline,
                    runs: vec![run],
                }),
            }
        }
        Ok(out)
    }

    async fn runs_started_by_hand(
        &self,
        org: &str,
        project: &str,
        actor: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::HandStartedRun>, DbError> {
        // `runs_started_by_hand_idx` (0188).
        let rows = sqlx::query(
            "SELECT id, pipeline, origin_ref, created_at FROM runs
             WHERE tenant_org = $1
               AND lower(tenant_project COLLATE \"C\") = lower($2 COLLATE \"C\")
               AND origin_trigger_kind = 'manual'
               AND origin_actor = $3
             ORDER BY created_at DESC, id DESC
             LIMIT $4",
        )
        .bind(org)
        .bind(project)
        .bind(actor)
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| scarab_engine::HandStartedRun {
                run: RunId(r.get("id")),
                pipeline: r.get("pipeline"),
                git_ref: r.get("origin_ref"),
                created_at: Timestamp(r.get("created_at")),
            })
            .collect())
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

    async fn run_guard(&self, run: &RunId) -> Result<Option<RunGuard>, DbError> {
        let row =
            sqlx::query("SELECT status, reopen_generation, rearm_seq FROM runs WHERE id = $1")
                .bind(&run.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        row.map(|r| run_guard_from_row(&r)).transpose()
    }

    async fn status_claims(
        &self,
        run: &RunId,
        commit: ProjectCommit<'_>,
        after: Option<&StatusClaim>,
        limit: u32,
    ) -> Result<Vec<StatusClaim>, DbError> {
        // `named` finds the Runs through `runs_origin_sha_idx` (0172); an OR
        // over both ways to be in it could read the whole table. A claim is
        // NULL only for a Run created before 0171, or by a server older than
        // it. The journal is read for those alone, and only with an
        // intervention on them: a cancel is one too, and leaves no request.
        let rows = sqlx::query(
            "WITH me AS (
                 SELECT id, tenant_org, tenant_project, forge_repo_id FROM runs WHERE id = $1
                 UNION ALL
                 SELECT NULL, $6, $7,
                        (SELECT forge_repo_id FROM forge_repos WHERE owner = $6 AND name = $7)
                 WHERE NOT EXISTS (SELECT 1 FROM runs WHERE id = $1)
             ), named AS (
                 SELECT me.id FROM me
                 UNION
                 SELECT r.id FROM runs r, me
                 WHERE r.origin_sha = $2
                   AND r.tenant_org = me.tenant_org
                   AND (r.tenant_project = me.tenant_project
                        OR r.forge_repo_id = me.forge_repo_id)
                   AND NOT (r.creating AND r.status = 'pending')
             ), claims AS (
                 SELECT r.id, r.pipeline, COALESCE(
                     r.status_claimed_at,
                     CASE WHEN r.rearm_seq > 0 THEN (
                         SELECT e.at FROM events e
                         WHERE e.run_id = r.id
                           AND e.payload ?| ARRAY['RunRerunRequested', 'RunRestartRequested',
                                                  'StepRetryRequested']
                         ORDER BY e.seq DESC LIMIT 1
                     ) END,
                     r.created_at) AS claimed_at
                 FROM named JOIN runs r ON r.id = named.id
                 WHERE r.replaced_by IS NULL
             )
             SELECT id, pipeline, claimed_at FROM claims
             WHERE $3::BIGINT IS NULL OR claimed_at < $3
                OR (claimed_at = $3 AND id COLLATE \"C\" < $4::TEXT)
             ORDER BY claimed_at DESC, id COLLATE \"C\" DESC
             LIMIT $5",
        )
        .bind(&run.0)
        .bind(commit.sha)
        .bind(after.map(|a| a.at.0))
        .bind(after.map(|a| a.run.0.as_str()))
        .bind(i64::from(limit))
        .bind(commit.org)
        .bind(commit.project)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| StatusClaim {
                run: RunId(r.get("id")),
                pipeline: r.get("pipeline"),
                at: Timestamp(r.get("claimed_at")),
            })
            .collect())
    }

    async fn commit_run_transition(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        guard: &RunGuard,
        to: RunStatus,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        // ONE transaction: the CAS takes the run row's lock first, so a
        // competing CAS waits and then sees the committed status (Conflict).
        // An early return drops `tx`, which rolls everything back. A leader's
        // transition is fenced on its term in this same transaction.
        let mut tx = self.begin_maybe_fenced(leader).await?;
        if !cas_run_status(&mut *tx, run, guard.status, to, Some(guard)).await? {
            tx.rollback().await.map_err(db_err)?;
            return Err(DbError::Conflict);
        }
        if to.is_terminal() {
            retire_run_services(&mut *tx, run).await?;
        }
        for event in events {
            insert_event(&mut *tx, event).await?;
        }
        for msg in outbox {
            insert_outbox(&mut *tx, msg).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn commit_intervention(
        &self,
        leader: Option<&LeaderTerm>,
        intervention: &RunIntervention,
    ) -> Result<(), DbError> {
        let mut tx = self.begin_maybe_fenced(leader).await?;
        // An early return drops `tx`, which rolls every write back.
        match apply_intervention(&mut tx, intervention).await {
            Ok(true) => tx.commit().await.map_err(db_err),
            Ok(false) => {
                tx.rollback().await.map_err(db_err)?;
                Err(DbError::Conflict)
            }
            Err(e) => Err(e),
        }
    }

    async fn retire_run_services(
        &self,
        run: &RunId,
        guard: &RunGuard,
    ) -> Result<Option<i64>, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        // FOR SHARE: an intervention's FOR NO KEY UPDATE waits for this
        // check and the marks, or this waits for it and sees its count.
        let row = sqlx::query(
            "SELECT status, reopen_generation, rearm_seq FROM runs WHERE id = $1 FOR SHARE",
        )
        .bind(&run.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let holds = match row {
            Some(r) => run_guard_from_row(&r)? == *guard && guard.status.is_terminal(),
            None => false,
        };
        if !holds {
            return Ok(None);
        }
        retire_run_services(&mut *tx, run).await?;
        let through: Option<i64> =
            sqlx::query_scalar("SELECT max(take) FROM run_services WHERE run_id = $1")
                .bind(&run.0)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(through.unwrap_or(1)))
    }

    async fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError> {
        let rows = sqlx::query(sql::runs::COUNT_BY_STATUS)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get::<String, _>("status"), r.get::<i64, _>("n") as u64))
            .collect())
    }
}

/// A [`RunGuard`] from a `runs` row with `status`, `reopen_generation` and
/// `rearm_seq`.
fn run_guard_from_row(r: &sqlx::postgres::PgRow) -> Result<RunGuard, DbError> {
    Ok(RunGuard {
        status: run_status_from_str(r.get::<String, _>("status"))?,
        generation: r.get::<i64, _>("reopen_generation") as u64,
        rearm_seq: r.get::<i64, _>("rearm_seq") as u64,
    })
}

/// Every write of `iv` in `tx`, in the lock order the port names: the run
/// row, then the named Steps' rows by step id, then their Attempts. `false`
/// on the first precondition that misses: the caller rolls back.
async fn apply_intervention(
    tx: &mut sqlx::PgConnection,
    iv: &RunIntervention,
) -> Result<bool, DbError> {
    let run = &iv.run;
    // FOR NO KEY UPDATE, not FOR UPDATE: the foreign keys of `step_runs`,
    // `run_services`, `concurrency_slots` and `deployment_requests` take
    // KEY SHARE on this row, which FOR UPDATE would block.
    let row = sqlx::query(
        "SELECT status, reopen_generation, rearm_seq FROM runs WHERE id = $1 FOR NO KEY UPDATE",
    )
    .bind(&run.0)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_err)?;
    let Some(row) = row else {
        return Ok(false);
    };
    if run_guard_from_row(&row)? != iv.guard {
        return Ok(false);
    }
    let steps: Vec<&str> = iv.steps().into_iter().map(|s| s.0.as_str()).collect();
    if !steps.is_empty() {
        // FOR NO KEY UPDATE for the same reason as the run row: an Attempt
        // insert takes KEY SHARE on its Step's row through the foreign key.
        sqlx::query(
            "SELECT step_id FROM step_runs WHERE run_id = $1 AND step_id = ANY($2)
             ORDER BY step_id FOR NO KEY UPDATE",
        )
        .bind(&run.0)
        .bind(&steps)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
    }
    for write in &iv.writes {
        match write {
            InterventionWrite::Journal(event) => insert_event(&mut *tx, event).await?,
            InterventionWrite::Step(change) => {
                if !apply_step_change(tx, run, change).await? {
                    return Ok(false);
                }
            }
            InterventionWrite::CloseWait {
                step,
                attempt,
                outcome,
                event,
            } => {
                if !close_attempt_on(tx, run, step, attempt, *outcome, None, None).await? {
                    return Ok(false);
                }
                if let Some(e) = event {
                    insert_event(&mut *tx, e).await?;
                }
            }
            InterventionWrite::ClearInput(step) => {
                sqlx::query(
                    "UPDATE step_runs SET input_signature = NULL
                     WHERE run_id = $1 AND step_id = $2",
                )
                .bind(&run.0)
                .bind(&step.0)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            }
            InterventionWrite::BirthService { take, name } => {
                let born = sqlx::query(
                    "INSERT INTO run_services (run_id, take, name, status, created_at, updated_at)
                     VALUES ($1, $2, $3, 'starting', $4, $4)
                     ON CONFLICT (run_id, take, name) DO NOTHING",
                )
                .bind(&run.0)
                .bind(take)
                .bind(name)
                .bind(iv.at.0)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?
                .rows_affected();
                if born == 0 {
                    return Ok(false);
                }
            }
            InterventionWrite::ClaimStatusName(message) => {
                sqlx::query("UPDATE runs SET status_claimed_at = $2 WHERE id = $1")
                    .bind(&run.0)
                    .bind(iv.at.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                insert_outbox(&mut *tx, message).await?;
            }
            InterventionWrite::Run { to, events, outbox } => {
                if !cas_run_status(&mut *tx, run, iv.guard.status, *to, Some(&iv.guard)).await? {
                    return Ok(false);
                }
                // The newest Take in this commit names the Takes the ending
                // stopped (`ending_outbox_message`): a Take born after it
                // comes with an intervention, which waits on this one's
                // lock on the run row.
                let newest: Option<i64> = if to.is_terminal() {
                    retire_run_services(&mut *tx, run).await?;
                    sqlx::query_scalar("SELECT max(take) FROM run_services WHERE run_id = $1")
                        .bind(&run.0)
                        .fetch_one(&mut *tx)
                        .await
                        .map_err(db_err)?
                } else {
                    None
                };
                for e in events {
                    insert_event(&mut *tx, e).await?;
                }
                for m in outbox {
                    if to.is_terminal() {
                        insert_outbox(&mut *tx, &ending_outbox_message(m, newest)).await?;
                    } else {
                        insert_outbox(&mut *tx, m).await?;
                    }
                }
            }
        }
    }
    sqlx::query("UPDATE runs SET rearm_seq = rearm_seq + 1 WHERE id = $1")
        .bind(&run.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
    Ok(true)
}

/// One [`StepChange`] in `tx`, its row already locked. `false` when the
/// Step is not in `from` or its latest Attempt is not `frontier`.
async fn apply_step_change(
    tx: &mut sqlx::PgConnection,
    run: &RunId,
    c: &StepChange,
) -> Result<bool, DbError> {
    let moved = if c.from != c.to {
        cas_step_status(&mut *tx, run, &c.step, c.from, c.to).await?
    } else {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM step_runs WHERE run_id = $1 AND step_id = $2")
                .bind(&run.0)
                .bind(&c.step.0)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        status.as_deref() == Some(step_status_str(c.from))
    };
    if !moved {
        return Ok(false);
    }
    let latest = latest_attempt_on(tx, run, &c.step).await?;
    if latest.as_deref() != c.frontier.as_ref().map(|a| a.0.as_str()) {
        return Ok(false);
    }
    if let Some((attempt, stamp)) = &c.stamp {
        apply_attempt_stamp(tx, run, &c.step, attempt, stamp).await?;
    }
    for e in &c.events {
        insert_event(&mut *tx, e).await?;
    }
    for m in &c.outbox {
        insert_outbox(&mut *tx, m).await?;
    }
    Ok(true)
}
