//! What the retention pass deletes of `sessions`, `api_tokens` and
//! `api_token_mint_keys`: a batch of the rows whose time is over.

use sqlx::PgPool;

use scarab_identity::IdentityError;

use super::sign_ins::LOCK_TIMEOUT;
use crate::identity_err;

/// The time up to which rows go: `$2` ms before now. Now is what the server
/// says (`$1`), or Postgres when it says less: a server whose clock jumped
/// ahead would delete live rows, and nothing brings them back.
const UNTIL: &str = "LEAST($1, (extract(epoch FROM now()) * 1000)::bigint) - $2";

/// `sessions_expires_at_idx` serves the search.
pub(super) async fn delete_expired_sessions(
    pool: &PgPool,
    now_ms: i64,
    limit: u32,
) -> Result<u64, IdentityError> {
    let delete = format!(
        "DELETE FROM sessions WHERE id IN (
             SELECT id FROM sessions WHERE expires_at <= {UNTIL} ORDER BY expires_at LIMIT $3)"
    );
    delete_batch(pool, &delete, now_ms, 0, limit).await
}

/// `LEAST` leaves out a NULL, so a token nobody revoked ended when it expired.
/// No index: the pass reads the table once every few minutes, and the tokens
/// in it are the live ones and those that ended in the last 30 days.
pub(super) async fn delete_ended_tokens(
    pool: &PgPool,
    now_ms: i64,
    kept_ms: i64,
    limit: u32,
) -> Result<u64, IdentityError> {
    let delete = format!(
        "DELETE FROM api_tokens WHERE id IN (
             SELECT id FROM api_tokens WHERE LEAST(expires_at, revoked_at) <= {UNTIL} LIMIT $3)"
    );
    delete_batch(pool, &delete, now_ms, kept_ms, limit).await
}

pub(super) async fn delete_old_mint_keys(
    pool: &PgPool,
    now_ms: i64,
    kept_ms: i64,
    limit: u32,
) -> Result<u64, IdentityError> {
    let delete = format!(
        "DELETE FROM api_token_mint_keys WHERE mint_key IN (
             SELECT k.mint_key FROM api_token_mint_keys k
              WHERE k.first_used_at <= {UNTIL}
                AND NOT EXISTS (SELECT 1 FROM api_tokens t WHERE t.id = k.token_id)
              LIMIT $3)"
    );
    delete_batch(pool, &delete, now_ms, kept_ms, limit).await
}

/// Run `delete`, which reads [`UNTIL`] and the limit. Waits two seconds for a
/// lock: the sweeps that come after it in the retention pass would wait too.
async fn delete_batch(
    pool: &PgPool,
    delete: &str,
    now_ms: i64,
    kept_ms: i64,
    limit: u32,
) -> Result<u64, IdentityError> {
    let mut tx = pool.begin().await.map_err(identity_err)?;
    sqlx::query(LOCK_TIMEOUT)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
    let done = sqlx::query(delete)
        .bind(now_ms)
        .bind(kept_ms)
        .bind(i64::from(limit))
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
    tx.commit().await.map_err(identity_err)?;
    Ok(done.rows_affected())
}
