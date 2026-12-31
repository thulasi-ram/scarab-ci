//! `impl SecretInputStore for PostgresDb`: the `run_secret_inputs` rows
//! (migration 0185).

use scarab_engine::ports::{
    NewSecretInput, RetentionPeriods, SealedSecretInput, SecretInput, SecretInputStore,
};

use crate::*;

const UNIQUE_VIOLATION: &str = "23505";

#[async_trait]
impl SecretInputStore for PostgresDb {
    async fn insert_secret_inputs(
        &self,
        run: &RunId,
        rows: &[NewSecretInput],
        now: Timestamp,
    ) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        let shown: Vec<&str> = rows.iter().map(|r| r.shown.as_str()).collect();
        let sealed: Vec<&[u8]> = rows.iter().map(|r| r.sealed.as_slice()).collect();
        // One statement: every row or none.
        sqlx::query(
            "INSERT INTO run_secret_inputs (run_id, name, shown, sealed, created_at)
             SELECT $1, t.name, t.shown, t.sealed, $5
             FROM UNNEST($2::TEXT[], $3::TEXT[], $4::BYTEA[]) AS t(name, shown, sealed)",
        )
        .bind(&run.0)
        .bind(&names)
        .bind(&shown)
        .bind(&sealed)
        .bind(now.0)
        .execute(self.pool())
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.code().as_deref() == Some(UNIQUE_VIOLATION) => {
                DbError::Conflict
            }
            other => db_err(other),
        })?;
        Ok(())
    }

    async fn secret_inputs(&self, run: &RunId) -> Result<Vec<SecretInput>, DbError> {
        let rows = sqlx::query(
            r#"SELECT name, shown, sealed IS NOT NULL AS stored FROM run_secret_inputs
               WHERE run_id = $1 ORDER BY name COLLATE "C""#,
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .iter()
            .map(|r| SecretInput {
                name: r.get("name"),
                shown: r.get("shown"),
                stored: r.get("stored"),
            })
            .collect())
    }

    async fn sealed_secret_inputs(&self, run: &RunId) -> Result<Vec<(String, Vec<u8>)>, DbError> {
        sqlx::query_as(
            r#"SELECT name, sealed FROM run_secret_inputs
               WHERE run_id = $1 AND sealed IS NOT NULL ORDER BY name COLLATE "C""#,
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    async fn runs_with_due_secret_inputs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        self.runs_due(sql::retention::SECRET_INPUTS_DUE, now, periods, limit)
            .await
    }

    async fn delete_due_secret_inputs(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<u64, DbError> {
        let unfinished = sqlx::query(sql::retention::DELETE_SECRET_INPUTS_OF_UNFINISHED)
            .bind(&run.0)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        if unfinished.rows_affected() > 0 {
            return Ok(unfinished.rows_affected());
        }
        let Some((mut tx, _)) = self.begin_if_due(run, now, periods).await? else {
            return Ok(0);
        };
        // The pin is read again too: the lock is held, so one that has
        // answered is seen here, and a later one waits.
        let done = sqlx::query(
            "UPDATE run_secret_inputs SET sealed = NULL
             WHERE run_id = $1 AND sealed IS NOT NULL
               AND EXISTS (SELECT 1 FROM runs WHERE id = $1 AND snapshots_pinned_at IS NULL)",
        )
        .bind(&run.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(done.rows_affected())
    }

    async fn secret_inputs_not_sealed_with(
        &self,
        seal_prefix: &[u8],
        after: Option<(&RunId, &str)>,
        limit: u32,
    ) -> Result<Vec<SealedSecretInput>, DbError> {
        let (run, name) = after.map_or(("", ""), |(run, name)| (run.0.as_str(), name));
        let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
            r#"SELECT run_id, name, sealed FROM run_secret_inputs
               WHERE sealed IS NOT NULL
                 AND substring(sealed FROM 1 FOR $2) IS DISTINCT FROM $1
                 AND (run_id COLLATE "C", name COLLATE "C") > ($3, $4)
               ORDER BY run_id COLLATE "C", name COLLATE "C"
               LIMIT $5"#,
        )
        .bind(seal_prefix)
        .bind(seal_prefix.len() as i32)
        .bind(run)
        .bind(name)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|(run, name, sealed)| SealedSecretInput {
                run: RunId(run),
                name,
                sealed,
            })
            .collect())
    }

    async fn reseal_secret_input(
        &self,
        old: &SealedSecretInput,
        sealed: &[u8],
    ) -> Result<bool, DbError> {
        let done = sqlx::query(
            "UPDATE run_secret_inputs SET sealed = $4
             WHERE run_id = $1 AND name = $2 AND sealed = $3",
        )
        .bind(&old.run.0)
        .bind(&old.name)
        .bind(&old.sealed)
        .bind(sealed)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(done.rows_affected() == 1)
    }
}
