//! `impl RunFactStore for PostgresDb`: the facts a Run is created with.

use scarab_engine::stores::RunFactStore;

use crate::*;

#[async_trait]
impl RunFactStore for PostgresDb {
    async fn store_run_ir(&self, run: &RunId, ir: &serde_json::Value) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs
             SET ir = $2, updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(ir)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_ir(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        let row = sqlx::query("SELECT ir FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        // `ir` is itself nullable, so unwrap both the missing-row and NULL cases.
        Ok(row.and_then(|r| r.get::<Option<Value>, _>("ir")))
    }

    async fn run_ir_and_org(
        &self,
        run: &RunId,
    ) -> Result<Option<(serde_json::Value, Option<String>)>, DbError> {
        let row = sqlx::query("SELECT ir, tenant_org FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| Some((r.get::<Option<Value>, _>("ir")?, r.get("tenant_org")))))
    }

    async fn set_run_params(
        &self,
        run: &RunId,
        params: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        let json = serde_json::to_value(params).map_err(|e| DbError::Other(e.to_string()))?;
        sqlx::query(
            "UPDATE runs
             SET params = $2, updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(json)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_params(
        &self,
        run: &RunId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        let row = sqlx::query("SELECT params FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        match row.and_then(|r| r.get::<Option<Value>, _>("params")) {
            Some(v) => serde_json::from_value(v).map_err(|e| DbError::Other(e.to_string())),
            None => Ok(std::collections::BTreeMap::new()),
        }
    }

    async fn set_run_event_facts(
        &self,
        run: &RunId,
        facts: &serde_json::Map<String, Value>,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs
             SET event_facts = $2, updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(Value::Object(facts.clone()))
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_event_facts(
        &self,
        run: &RunId,
    ) -> Result<serde_json::Map<String, Value>, DbError> {
        let row = sqlx::query("SELECT event_facts FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        match row.and_then(|r| r.get::<Option<Value>, _>("event_facts")) {
            Some(Value::Object(m)) => Ok(m),
            Some(other) => Err(DbError::Other(format!(
                "runs.event_facts is not an object: {other}"
            ))),
            None => Ok(serde_json::Map::new()),
        }
    }

    async fn set_run_deploy_context(
        &self,
        run: &RunId,
        ctx: &scarab_engine::DeployContext,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET deploy_org = $2, deploy_project = $3, deploy_environment = $4,
                 deploy_git_ref = $5, deploy_locked_out = $6, deploy_environment_id = $7,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(&ctx.org)
        .bind(&ctx.project)
        .bind(&ctx.environment)
        .bind(&ctx.git_ref)
        .bind(ctx.locked_out)
        .bind(&ctx.environment_id)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_deploy_context(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DeployContext>, DbError> {
        let row = sqlx::query(
            "SELECT deploy_org, deploy_project, deploy_environment, deploy_git_ref, deploy_locked_out,
                    deploy_environment_id
             FROM runs WHERE id = $1",
        )
        .bind(&run.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| {
            // The four scope columns are set together (or all NULL for a
            // non-deploy run); `deploy_locked_out` defaults false.
            match (
                r.get::<Option<String>, _>("deploy_org"),
                r.get::<Option<String>, _>("deploy_project"),
                r.get::<Option<String>, _>("deploy_environment"),
                r.get::<Option<String>, _>("deploy_git_ref"),
            ) {
                (Some(org), Some(project), Some(environment), Some(git_ref)) => {
                    Some(scarab_engine::DeployContext {
                        org,
                        project,
                        environment,
                        git_ref,
                        locked_out: r.get::<bool, _>("deploy_locked_out"),
                        environment_id: r.get::<Option<String>, _>("deploy_environment_id"),
                    })
                }
                _ => None,
            }
        }))
    }

    async fn mark_deploy_run(&self, run: &RunId, steps: &[StepId]) -> Result<(), DbError> {
        let steps: Vec<&str> = steps.iter().map(|s| s.0.as_str()).collect();
        sqlx::query("UPDATE runs SET is_deploy_run = TRUE, deploy_steps = $2 WHERE id = $1")
            .bind(&run.0)
            .bind(&steps)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn deploy_steps_of_run(&self, run: &RunId) -> Result<Vec<StepId>, DbError> {
        let row = sqlx::query("SELECT deploy_steps FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row
            .map(|r| r.get::<Vec<String>, _>("deploy_steps"))
            .unwrap_or_default()
            .into_iter()
            .map(StepId)
            .collect())
    }

    async fn set_run_tenant(&self, run: &RunId, org: &str, project: &str) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET tenant_org = $2, tenant_project = $3,
                 forge_repo_id = (SELECT r.forge_repo_id FROM forge_repos r
                                  WHERE r.owner = $2 AND r.name = $3),
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(org)
        .bind(project)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_tenant(&self, run: &RunId) -> Result<Option<(String, String)>, DbError> {
        let row = sqlx::query("SELECT tenant_org, tenant_project FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| {
            match (
                r.get::<Option<String>, _>("tenant_org"),
                r.get::<Option<String>, _>("tenant_project"),
            ) {
                (Some(o), Some(p)) => Some((o, p)),
                _ => None,
            }
        }))
    }

    async fn run_repository_id(&self, run: &RunId) -> Result<Option<u64>, DbError> {
        let id: Option<Option<i64>> =
            sqlx::query_scalar("SELECT forge_repo_id FROM runs WHERE id = $1")
                .bind(&run.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        id.flatten()
            .map(u64::try_from)
            .transpose()
            .map_err(|_| DbError::Other(format!("run {} holds a negative repository id", run.0)))
    }

    async fn run_tenants(
        &self,
        runs: &[RunId],
    ) -> Result<std::collections::HashMap<RunId, (String, String)>, DbError> {
        if runs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let ids: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
        let rows = sqlx::query(
            "SELECT id, tenant_org, tenant_project FROM runs
             WHERE id = ANY($1)
               AND tenant_org IS NOT NULL AND tenant_project IS NOT NULL",
        )
        .bind(&ids)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    RunId(r.get::<String, _>("id")),
                    (
                        r.get::<String, _>("tenant_org"),
                        r.get::<String, _>("tenant_project"),
                    ),
                )
            })
            .collect())
    }

    async fn allocate_run_number(
        &self,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<i64, DbError> {
        // One transaction: the Run's row is locked first, so a Run that
        // already has a number gets it back and the counter is not bumped,
        // and a crash between the two writes leaves neither. The counter
        // upsert serializes concurrent creations for the same repo on its
        // row rather than racing a MAX+1 scan.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let existing = sqlx::query("SELECT run_number FROM runs WHERE id = $1 FOR UPDATE")
            .bind(&run.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        let Some(existing) = existing else {
            return Err(DbError::Other(format!(
                "allocate_run_number: no run {}",
                run.0
            )));
        };
        if let Some(n) = existing.get::<Option<i64>, _>("run_number") {
            return Ok(n);
        }
        let row = sqlx::query(
            "INSERT INTO repo_run_counters (org, project, last_number) VALUES ($1, $2, 1)
             ON CONFLICT (org, project)
                 DO UPDATE SET last_number = repo_run_counters.last_number + 1
             RETURNING last_number",
        )
        .bind(org)
        .bind(project)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let n = row.get::<i64, _>("last_number");
        sqlx::query(
            "UPDATE runs SET run_number = $2,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(n)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(n)
    }

    async fn run_number(&self, run: &RunId) -> Result<Option<i64>, DbError> {
        let row = sqlx::query("SELECT run_number FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<i64>, _>("run_number")))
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
        sqlx::query(
            "UPDATE runs SET origin_trigger_kind = $2, origin_actor = $3,
                 origin_ref = $4, origin_sha = $5, origin_pr_number = $6,
                 origin_pr_base = $7, origin_pr_head = $8,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(trigger_kind)
        .bind(actor)
        .bind(git_ref)
        .bind(sha)
        .bind(pr_number)
        .bind(pr_base)
        .bind(pr_head)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_pr_base(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT origin_pr_base FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("origin_pr_base")))
    }

    async fn run_pr_head(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT origin_pr_head FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("origin_pr_head")))
    }

    async fn set_run_pipeline(&self, run: &RunId, pipeline: &str) -> Result<(), DbError> {
        sqlx::query("UPDATE runs SET pipeline = $2 WHERE id = $1")
            .bind(&run.0)
            .bind(pipeline)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn run_pipeline(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT pipeline FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("pipeline")))
    }

    async fn set_run_pipeline_source(
        &self,
        run: &RunId,
        source: &scarab_engine::RunPipelineSource,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET pipeline_path = $2, pipeline_source = $3, pipeline_source_sha = $4
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(&source.path)
        .bind(&source.source)
        .bind(source.sha.as_deref())
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_pipeline_source(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunPipelineSource>, DbError> {
        let row = sqlx::query(
            "SELECT pipeline_path, pipeline_source, pipeline_source_sha FROM runs
             WHERE id = $1 AND pipeline_path IS NOT NULL AND pipeline_source IS NOT NULL",
        )
        .bind(&run.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.map(|r| scarab_engine::RunPipelineSource {
            path: r.get("pipeline_path"),
            source: r.get("pipeline_source"),
            sha: r.get("pipeline_source_sha"),
        }))
    }

    async fn set_run_trigger_title(&self, run: &RunId, title: &str) -> Result<(), DbError> {
        sqlx::query("UPDATE runs SET trigger_title = $2 WHERE id = $1")
            .bind(&run.0)
            .bind(title)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn run_trigger_title(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT trigger_title FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("trigger_title")))
    }

    async fn set_run_origin_via(
        &self,
        run: &RunId,
        via: &scarab_engine::DelegationTrail,
    ) -> Result<(), DbError> {
        let via = serde_json::to_value(via).map_err(|e| DbError::Other(e.to_string()))?;
        sqlx::query("UPDATE runs SET origin_via = $2 WHERE id = $1")
            .bind(&run.0)
            .bind(via)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn run_origin_via(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DelegationTrail>, DbError> {
        let row = sqlx::query("SELECT origin_via FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        // A value that does not read as a trail is reported, not dropped: it
        // is the record of who started the Run.
        match row.and_then(|r| r.get::<Option<serde_json::Value>, _>("origin_via")) {
            None => Ok(None),
            Some(v) => serde_json::from_value(v)
                .map(Some)
                .map_err(|e| DbError::Other(format!("runs.origin_via: {e}"))),
        }
    }
}
