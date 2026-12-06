//! `impl AdmissionStore for PostgresDb`: concurrency slots, supersede marks
//! and fairness counts.

use scarab_engine::stores::AdmissionStore;

use crate::*;

#[async_trait]
impl AdmissionStore for PostgresDb {
    async fn set_run_concurrency(
        &self,
        run: &RunId,
        group: &str,
        policy: ConcurrencyPolicy,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET concurrency_group = $2, concurrency_policy = $3,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(group)
        .bind(policy.as_str())
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_concurrency(
        &self,
        run: &RunId,
    ) -> Result<Option<(String, ConcurrencyPolicy)>, DbError> {
        let row =
            sqlx::query("SELECT concurrency_group, concurrency_policy FROM runs WHERE id = $1")
                .bind(&run.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row.and_then(|r| {
            let group: Option<String> = r.get("concurrency_group");
            let policy: Option<String> = r.get("concurrency_policy");
            group.map(|g| {
                (
                    g,
                    ConcurrencyPolicy::from_wire(policy.as_deref().unwrap_or("queue")),
                )
            })
        }))
    }

    async fn acquire_slot(
        &self,
        leader: &LeaderTerm,
        group: &str,
        run: &RunId,
    ) -> Result<Option<RunId>, DbError> {
        // Serialize acquirers on this group with a row lock, so exactly one wins.
        let mut tx = self.begin_fenced(leader).await?;
        let holder: Option<String> =
            sqlx::query("SELECT holder FROM concurrency_slots WHERE group_key = $1 FOR UPDATE")
                .bind(group)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?
                .map(|r| r.get::<String, _>("holder"));

        let result = match holder {
            None => {
                sqlx::query("INSERT INTO concurrency_slots (group_key, holder) VALUES ($1, $2)")
                    .bind(group)
                    .bind(&run.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                None
            }
            Some(h) if h == run.0 => None, // already ours (idempotent)
            Some(h) => {
                // Reclaim the slot if the current holder has settled (or vanished).
                let holder_terminal = sqlx::query("SELECT status FROM runs WHERE id = $1")
                    .bind(&h)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?
                    .map(|r| run_status_from_str(r.get::<String, _>("status")))
                    .transpose()?
                    .map(|s| s.is_terminal())
                    .unwrap_or(true);
                if holder_terminal {
                    sqlx::query("UPDATE concurrency_slots SET holder = $2 WHERE group_key = $1")
                        .bind(group)
                        .bind(&run.0)
                        .execute(&mut *tx)
                        .await
                        .map_err(db_err)?;
                    None
                } else {
                    Some(RunId(h))
                }
            }
        };
        tx.commit().await.map_err(db_err)?;
        Ok(result)
    }

    async fn release_slot(&self, group: &str, run: &RunId) -> Result<(), DbError> {
        sqlx::query("DELETE FROM concurrency_slots WHERE group_key = $1 AND holder = $2")
            .bind(group)
            .bind(&run.0)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_supersede_key(&self, run: &RunId, key: &str) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET supersede_key = $2,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(key)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn superseded_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        // Older non-terminal runs sharing this run's key. If the run has no key,
        // the `= (subquery)` is NULL for every row → empty result.
        let rows = sqlx::query(
            "SELECT id FROM runs
             WHERE supersede_key IS NOT NULL
               AND supersede_key = (SELECT supersede_key FROM runs WHERE id = $1)
               AND id <> $1
               AND created_at < (SELECT created_at FROM runs WHERE id = $1)
               AND status NOT IN ('succeeded', 'failed', 'cancelled', 'dead_lettered')
             ORDER BY created_at",
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| RunId(r.get::<String, _>("id")))
            .collect())
    }

    async fn set_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        sqlx::query("UPDATE runs SET superseded_by = $2 WHERE id = $1 AND superseded_by IS NULL")
            .bind(&run.0)
            .bind(&by.0)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn clear_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        sqlx::query("UPDATE runs SET superseded_by = NULL WHERE id = $1 AND superseded_by = $2")
            .bind(&run.0)
            .bind(&by.0)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn set_run_scheduling(
        &self,
        run: &RunId,
        project: &str,
        priority: i32,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE runs SET project = $2, priority = $3,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(&run.0)
        .bind(project)
        .bind(priority)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn run_project(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT project FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("project")))
    }

    /// `project` is `owner/name`: the owner is compared as written and the
    /// name ignoring ASCII case, so a Project's Runs recorded under two
    /// spellings of its name share its cap (pre-release review 0.14.0 A2).
    /// An owner has no `/`, so the first part of each is the owner.
    async fn count_in_flight_runs(&self, project: Option<&str>) -> Result<u32, DbError> {
        let row = sqlx::query(
            "SELECT count(*) AS n FROM runs
             WHERE status IN ('running', 'suspended')
               AND ($1::text IS NULL
                    OR (split_part(project, '/', 1) = split_part($1, '/', 1)
                        AND lower(project COLLATE \"C\") = lower($1 COLLATE \"C\")))",
        )
        .bind(project)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.get::<i64, _>("n") as u32)
    }

    /// `project` is compared as [`count_in_flight_runs`](Self::count_in_flight_runs)
    /// compares it.
    async fn count_running_runs(&self, project: &str) -> Result<u32, DbError> {
        let row = sqlx::query(
            "SELECT count(*) AS n FROM runs
             WHERE status = 'running'
               AND split_part(project, '/', 1) = split_part($1, '/', 1)
               AND lower(project COLLATE \"C\") = lower($1 COLLATE \"C\")",
        )
        .bind(project)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.get::<i64, _>("n") as u32)
    }
}
