//! `impl UploadStore for PostgresDb`: the `uploads` rows (migration 0144).

use scarab_engine::ports::{Inserted, SignedInVia, Upload, UploadStore, UploadTotals};

use crate::*;

const UPLOAD_COLUMNS: &str = "id, org, project, object_key, sha256, size, filename, uploader, \
     signed_in_via, api_token_id, created_at, expires_at, claimed_by_run";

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
}
