//! `impl UploadStore for PostgresDb`: the `uploads` rows (migration 0144);
//! and `impl RunFileStore`: the `run_file_inputs` rows (migration 0145).

use scarab_engine::ports::{
    Claim, Inserted, RunFileRoot, RunFileStore, SignedInVia, Upload, UploadOwner, UploadStore,
    UploadTotals,
};

use crate::*;

const UPLOAD_COLUMNS: &str = "id, org, project, object_key, sha256, size, filename, uploader, \
     signed_in_via, api_token_id, created_at, expires_at, claimed_by_run";

const UNIQUE_VIOLATION: &str = "23505";

fn upload_from_row(row: &sqlx::postgres::PgRow) -> Result<Upload, DbError> {
    let via: String = row.get("signed_in_via");
    let signed_in_via = SignedInVia::parse(&via)
        .ok_or_else(|| DbError::Other(format!("upload: unknown signed_in_via `{via}`")))?;
    Ok(Upload {
        id: row.get("id"),
        org: row.get("org"),
        project: row.get("project"),
        object_key: row.get("object_key"),
        sha256: row.get("sha256"),
        size: row.get::<i64, _>("size").max(0) as u64,
        filename: row.get("filename"),
        uploader: row.get("uploader"),
        signed_in_via,
        api_token_id: row.get("api_token_id"),
        created_at: Timestamp(row.get("created_at")),
        expires_at: Timestamp(row.get("expires_at")),
        claimed_by_run: row.get::<Option<String>, _>("claimed_by_run").map(RunId),
    })
}

#[async_trait]
impl UploadStore for PostgresDb {
    async fn insert_upload(&self, u: &Upload, limit: UploadTotals) -> Result<Inserted, DbError> {
        let size = i64::try_from(u.size)
            .map_err(|_| DbError::Other(format!("upload {}: size out of range", u.id)))?;
        let cap = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        // One uploader's inserts take turns, so the count below sees every
        // row another one committed.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("uploads:{}", u.uploader))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let done = sqlx::query(
            "INSERT INTO uploads (id, org, project, object_key, sha256, size, filename, uploader,
                                  signed_in_via, api_token_id, created_at, expires_at,
                                  claimed_by_run)
             SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13
             WHERE (SELECT COUNT(*) < $14 AND COALESCE(SUM(size), 0) + $6 <= $15
                    FROM uploads
                    WHERE uploader = $8 AND claimed_by_run IS NULL AND expires_at > $11)",
        )
        .bind(&u.id)
        .bind(&u.org)
        .bind(&u.project)
        .bind(&u.object_key)
        .bind(&u.sha256)
        .bind(size)
        .bind(&u.filename)
        .bind(&u.uploader)
        .bind(u.signed_in_via.as_str())
        .bind(&u.api_token_id)
        .bind(u.created_at.0)
        .bind(u.expires_at.0)
        .bind(u.claimed_by_run.as_ref().map(|r| r.0.as_str()))
        .bind(cap(limit.count))
        .bind(cap(limit.bytes))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(if done.rows_affected() == 1 {
            Inserted::Stored
        } else {
            Inserted::OverLimit
        })
    }

    async fn forget_upload(&self, id: &str) -> Result<(), DbError> {
        sqlx::query("DELETE FROM uploads WHERE id = $1 AND claimed_by_run IS NULL")
            .bind(id)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn upload(&self, id: &str) -> Result<Option<Upload>, DbError> {
        let row = sqlx::query(&format!(
            "SELECT {UPLOAD_COLUMNS} FROM uploads WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        row.as_ref().map(upload_from_row).transpose()
    }

    async fn unclaimed_uploads_of(
        &self,
        uploader: &str,
        now: Timestamp,
    ) -> Result<UploadTotals, DbError> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS n, COALESCE(SUM(size), 0)::BIGINT AS bytes FROM uploads
             WHERE uploader = $1 AND claimed_by_run IS NULL AND expires_at > $2",
        )
        .bind(uploader)
        .bind(now.0)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(UploadTotals {
            count: row.get::<i64, _>("n").max(0) as u64,
            bytes: row.get::<i64, _>("bytes").max(0) as u64,
        })
    }

    async fn take_expired_unclaimed_uploads(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<Upload>, DbError> {
        // The CTE locks the rows it picks (`FOR UPDATE`), and the DELETE
        // repeats both predicates: a row a Run's claim updated while this
        // waited on its lock is read again after the claim commits, and it
        // no longer matches. Under READ COMMITTED a `DELETE … USING` of an
        // unlocked CTE would delete it anyway, since the join re-checks only
        // the id.
        let rows = sqlx::query(
            "WITH doomed AS (
                 SELECT id FROM uploads
                 WHERE claimed_by_run IS NULL AND expires_at < $1
                 ORDER BY expires_at
                 LIMIT $2
                 FOR UPDATE
             )
             DELETE FROM uploads u USING doomed d
             WHERE u.id = d.id AND u.claimed_by_run IS NULL AND u.expires_at < $1
             RETURNING u.*",
        )
        .bind(before.0)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        rows.iter().map(upload_from_row).collect()
    }

    async fn claim_uploads(
        &self,
        ids: &[String],
        run: &RunId,
        owner: &UploadOwner,
        now: Timestamp,
    ) -> Result<Claim, DbError> {
        if ids.is_empty() {
            return Ok(Claim::Claimed);
        }
        // The CTE locks the rows in id order, so two claims naming the
        // same Uploads wait on each other instead of deadlocking; the
        // UPDATE re-checks `claimed_by_run IS NULL`, the compare-and-set:
        // a row another claim took while this waited no longer matches.
        // The sweep's delete locks only rows expired 15 minutes before
        // `now`, which this never locks. The org and Project compare
        // ignoring ASCII case (see `UploadOwner`).
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let done = sqlx::query(
            r#"WITH want AS (
                 SELECT id FROM uploads
                 WHERE id = ANY($1) AND claimed_by_run IS NULL
                   AND uploader = $3
                   AND lower(org COLLATE "C") = lower($4 COLLATE "C")
                   AND lower(project COLLATE "C") = lower($5 COLLATE "C")
                   AND expires_at > $6
                   AND EXISTS (SELECT 1 FROM runs
                               WHERE id = $2 AND creating AND status = 'pending')
                 ORDER BY id
                 FOR UPDATE
             )
             UPDATE uploads u SET claimed_by_run = $2
             FROM want w
             WHERE u.id = w.id AND u.claimed_by_run IS NULL"#,
        )
        .bind(ids)
        .bind(&run.0)
        .bind(&owner.uploader)
        .bind(&owner.org)
        .bind(&owner.project)
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if done.rows_affected() != ids.len() as u64 {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Claim::Lost);
        }
        tx.commit().await.map_err(db_err)?;
        Ok(Claim::Claimed)
    }

    async fn release_upload_claims(&self, run: &RunId) -> Result<u32, DbError> {
        // A Run whose creation finished keeps its Uploads: a late release
        // from a creation that carried on after it was told it failed must
        // not free a file a live Run took.
        let done = sqlx::query(
            "UPDATE uploads SET claimed_by_run = NULL
             WHERE claimed_by_run = $1
               AND NOT EXISTS (SELECT 1 FROM runs WHERE id = $1 AND NOT creating)",
        )
        .bind(&run.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(u32::try_from(done.rows_affected()).unwrap_or(u32::MAX))
    }

    async fn release_claims_of_ended_creations(
        &self,
        after: Timestamp,
        limit: u32,
    ) -> Result<u32, DbError> {
        // As the sweep's delete: the CTE locks what it picks, and the
        // UPDATE repeats the join and every predicate. Under READ COMMITTED
        // a row whose claim moved to another Run while this waited on its
        // lock is read again after that commits, and no longer joins an
        // ended creation; an UPDATE that re-checked only the id would free
        // a live Run's claim.
        let done = sqlx::query(
            "WITH freed AS (
                 SELECT u.id FROM uploads u JOIN runs r ON r.id = u.claimed_by_run
                 WHERE u.claimed_by_run IS NOT NULL AND u.expires_at > $1
                   AND r.creating AND r.status <> 'pending'
                 ORDER BY u.expires_at, u.id
                 LIMIT $2
                 FOR UPDATE OF u
             )
             UPDATE uploads u SET claimed_by_run = NULL
             FROM freed f, runs r
             WHERE u.id = f.id AND u.claimed_by_run = r.id
               AND r.creating AND r.status <> 'pending'",
        )
        .bind(after.0)
        .bind(i64::from(limit))
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(u32::try_from(done.rows_affected()).unwrap_or(u32::MAX))
    }
}

#[async_trait]
impl RunFileStore for PostgresDb {
    async fn insert_run_file_roots(
        &self,
        run: &RunId,
        rows: &[RunFileRoot],
        now: Timestamp,
    ) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        let params: Vec<&str> = rows.iter().map(|r| r.param.as_str()).collect();
        let paths: Vec<&str> = rows.iter().map(|r| r.path.as_str()).collect();
        let roots: Vec<&str> = rows.iter().map(|r| r.root.as_str()).collect();
        let uploads: Vec<Option<&str>> = rows.iter().map(|r| r.upload_id.as_deref()).collect();
        let from_runs: Vec<Option<&str>> = rows
            .iter()
            .map(|r| r.from_run.as_ref().map(|f| f.0.as_str()))
            .collect();
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let sources: Vec<&str> = from_runs.iter().flatten().copied().collect();
        if !sources.is_empty() {
            // A request to delete a source's files holds its row: one of the two sees
            // the other.
            sqlx::query(crate::sql::file_deletions::LOCK_SOURCES)
                .bind(&sources)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            let deleted: bool = sqlx::query_scalar(crate::sql::file_deletions::SOURCE_DELETED)
                .bind(&sources)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
            if deleted {
                return Err(DbError::SourceFilesDeleted);
            }
        }
        // One statement: every row or none.
        sqlx::query(
            "INSERT INTO run_file_inputs
                 (run_id, param, path, root, upload_id, from_run, created_at)
             SELECT $1, t.param, t.path, t.root, t.upload_id, t.from_run, $7
             FROM UNNEST($2::TEXT[], $3::TEXT[], $4::TEXT[], $5::TEXT[], $6::TEXT[])
                  AS t(param, path, root, upload_id, from_run)",
        )
        .bind(&run.0)
        .bind(&params)
        .bind(&paths)
        .bind(&roots)
        .bind(&uploads)
        .bind(&from_runs)
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.code().as_deref() == Some(UNIQUE_VIOLATION) => {
                DbError::Conflict
            }
            other => db_err(other),
        })?;
        tx.commit().await.map_err(db_err)
    }

    async fn run_file_roots(&self, run: &RunId) -> Result<Vec<RunFileRoot>, DbError> {
        let rows = sqlx::query(
            r#"SELECT param, path, root, upload_id, from_run FROM run_file_inputs
               WHERE run_id = $1
               ORDER BY path COLLATE "C", param COLLATE "C""#,
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .iter()
            .map(|r| RunFileRoot {
                param: r.get("param"),
                path: r.get("path"),
                root: r.get("root"),
                upload_id: r.get("upload_id"),
                from_run: r.get::<Option<String>, _>("from_run").map(RunId),
            })
            .collect())
    }
}
