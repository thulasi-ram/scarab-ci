//! The sign-in log (`sign_ins`, migration 0178), and the writes that start
//! and end a session with their row in it. The session does not wait on the
//! log: a row that cannot be written undoes only itself.

use async_trait::async_trait;
use sqlx::postgres::PgRow;
use sqlx::{Acquire, PgPool, Postgres, Row, Transaction};

use scarab_identity::{
    session_id_hash, IdentityError, LoginKind, Session, SignInFilter, SignInLog, SignInRecord,
};

use crate::{identity_err, PostgresDb};

/// How long an append or the sweep may wait for a lock on the log. Each one
/// that waits holds a connection, and the pool has few.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '2s'";

async fn insert(tx: &mut Transaction<'_, Postgres>, row: &SignInRecord) -> Result<(), sqlx::Error> {
    sqlx::query(LOCK_TIMEOUT).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO sign_ins
             (at, kind, principal_id, provider, login_kind, reason, count, session_hash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(row.at)
    .bind(&row.kind)
    .bind(&row.principal_id)
    .bind(&row.provider)
    .bind(&row.login_kind)
    .bind(&row.reason)
    .bind(row.count)
    .bind(&row.session_hash)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Append `row` under a savepoint, the last statement before the commit. One
/// that fails, or waits on a lock for longer than two seconds, is logged, and
/// the rest of `tx` still commits.
async fn append_or_log(
    tx: &mut Transaction<'_, Postgres>,
    row: &SignInRecord,
) -> Result<(), sqlx::Error> {
    let mut savepoint = tx.begin().await?;
    match insert(&mut savepoint, row).await {
        Ok(()) => savepoint.commit().await,
        Err(e) => {
            tracing::error!(
                error = %e,
                kind = %row.kind,
                principal = row.principal_id.as_deref().unwrap_or("-"),
                provider = row.provider.as_deref().unwrap_or("-"),
                at = row.at,
                "the sign-in log did not take a row; the session itself is not affected"
            );
            savepoint.rollback().await
        }
    }
}

/// Store `session`, and its row in the log.
pub(super) async fn start_session(
    pool: &PgPool,
    session: &Session,
    provider: Option<&str>,
) -> Result<(), IdentityError> {
    let principal = serde_json::to_value(&session.principal)
        .map_err(|e| IdentityError::Issuance(e.to_string()))?;
    let mut tx = pool.begin().await.map_err(identity_err)?;
    sqlx::query(
        "INSERT INTO sessions (id, principal, csrf, expires_at, created_at, login_kind)
         VALUES ($1, $2, $3, $4, $5, $6)
         ON CONFLICT (id) DO UPDATE SET
             principal = EXCLUDED.principal,
             csrf = EXCLUDED.csrf,
             expires_at = EXCLUDED.expires_at,
             created_at = EXCLUDED.created_at,
             login_kind = EXCLUDED.login_kind",
    )
    .bind(session_id_hash(&session.id))
    .bind(&principal)
    .bind(&session.csrf_hash)
    .bind(session.expires_at)
    .bind(session.created_at)
    .bind(session.login_kind.as_str())
    .execute(&mut *tx)
    .await
    .map_err(identity_err)?;
    append_or_log(&mut tx, &SignInRecord::signed_in(session, provider))
        .await
        .map_err(identity_err)?;
    tx.commit().await.map_err(identity_err)
}

/// Delete the session `id`, and append its sign-out. An unknown id leaves no
/// row, since anyone can send one, nor does a session that had expired: it
/// ended then, not now.
pub(super) async fn end_session(pool: &PgPool, id: &str, now_ms: i64) -> Result<(), IdentityError> {
    let mut tx = pool.begin().await.map_err(identity_err)?;
    let ended = sqlx::query(
        "DELETE FROM sessions WHERE id = $1
         RETURNING principal->>'subject' AS principal_id, login_kind, expires_at",
    )
    .bind(session_id_hash(id))
    .fetch_optional(&mut *tx)
    .await
    .map_err(identity_err)?;
    let live = |row: &PgRow| row.get::<i64, _>("expires_at") > now_ms;
    if let Some(row) = ended.filter(live) {
        let login_kind = LoginKind::from_stored(&row.get::<String, _>("login_kind"));
        let signed_out = SignInRecord::signed_out(id, row.get("principal_id"), login_kind, now_ms);
        append_or_log(&mut tx, &signed_out)
            .await
            .map_err(identity_err)?;
    }
    tx.commit().await.map_err(identity_err)
}

#[async_trait]
impl SignInLog for PostgresDb {
    async fn append_refused(&self, row: &SignInRecord) -> Result<(), IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        insert(&mut tx, row).await.map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)
    }

    async fn list_sign_ins(&self, f: &SignInFilter) -> Result<Vec<SignInRecord>, IdentityError> {
        let rows = sqlx::query(
            "SELECT seq, at, kind, principal_id, provider, login_kind, reason, count, session_hash
             FROM sign_ins
             WHERE (cardinality($1::text[]) = 0 OR principal_id = ANY($1))
               AND ($2::text IS NULL OR kind = $2)
               AND ($3::bigint IS NULL OR seq < $3)
             ORDER BY seq DESC
             LIMIT $4",
        )
        .bind(&f.principals)
        .bind(f.kind.map(|k| k.as_str()))
        .bind(f.before_seq)
        .bind(i64::from(f.limit))
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| SignInRecord {
                seq: r.get("seq"),
                at: r.get("at"),
                kind: r.get("kind"),
                principal_id: r.get("principal_id"),
                provider: r.get("provider"),
                login_kind: r.get("login_kind"),
                reason: r.get("reason"),
                count: r.get("count"),
                session_hash: r.get("session_hash"),
            })
            .collect())
    }

    /// Reads the `limit` oldest rows by the primary key, so `at` needs no
    /// index: rows are appended in time order, give or take the replicas'
    /// clocks. Waits two seconds for a lock, as an append does: the sweeps
    /// that come after it in the retention pass would wait too.
    async fn delete_sign_ins_before(
        &self,
        cutoff_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        sqlx::query(LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        let done = sqlx::query(
            "DELETE FROM sign_ins WHERE seq IN (
                 SELECT seq FROM (SELECT seq, at FROM sign_ins ORDER BY seq LIMIT $2) oldest
                 WHERE at < $1)",
        )
        .bind(cutoff_ms)
        .bind(i64::from(limit))
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(done.rows_affected())
    }
}
