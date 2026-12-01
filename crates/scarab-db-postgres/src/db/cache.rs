//! `impl CacheStore for PostgresDb`: keyed-cache rows and each Run's cache
//! scope.

use scarab_engine::stores::CacheStore;

use crate::*;

#[async_trait]
impl CacheStore for PostgresDb {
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
        sqlx::query(
            "INSERT INTO cache_entries
                 (project, key, dir, tree_root, saved_at, run_id, step_id, attempt)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (project, key, dir) DO UPDATE SET
                 tree_root = EXCLUDED.tree_root,
                 saved_at = EXCLUDED.saved_at,
                 run_id = EXCLUDED.run_id,
                 step_id = EXCLUDED.step_id,
                 attempt = EXCLUDED.attempt",
        )
        .bind(project)
        .bind(key)
        .bind(dir)
        .bind(tree_root)
        .bind(now.0)
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn set_run_cache_scope(
        &self,
        run: &RunId,
        scope: &scarab_engine::CacheScope,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET cache_scope = $2, cache_fallback_scope = $3, \
             cache_environment_scope = $4 WHERE id = $1",
        )
        .bind(&run.0)
        .bind(scope.own.as_deref())
        .bind(scope.fallback.as_deref())
        .bind(scope.environment.as_deref())
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_cache_scope(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::CacheScope>, DbError> {
        let row = sqlx::query(
            "SELECT cache_scope, cache_fallback_scope, cache_environment_scope \
             FROM runs WHERE id = $1",
        )
        .bind(&run.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| {
            let mut own = r.get::<Option<String>, _>("cache_scope");
            let mut environment = r.get::<Option<String>, _>("cache_environment_scope");
            // A Run stored before 0083 kept `env:<name>` as its only scope:
            // its Steps before the gate get no Cache rather than that scope.
            if environment.is_none() && own.as_deref().is_some_and(|o| o.starts_with("env:")) {
                environment = own.take();
            }
            if own.is_none() && environment.is_none() {
                return None;
            }
            Some(scarab_engine::CacheScope {
                own,
                fallback: r.get::<Option<String>, _>("cache_fallback_scope"),
                environment,
            })
        }))
    }

    async fn cache_lookup(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Vec<(String, String)>, DbError> {
        let rows = sqlx::query(
            "SELECT dir, tree_root FROM cache_entries
             WHERE project = $1 AND key = $2 ORDER BY dir",
        )
        .bind(project)
        .bind(key)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get::<String, _>("dir"), r.get::<String, _>("tree_root")))
            .collect())
    }
}
