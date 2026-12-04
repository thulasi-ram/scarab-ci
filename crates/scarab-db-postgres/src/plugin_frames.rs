//! [`PluginFrameSessionStore`] on Postgres (migration 0121): one row per
//! frame session, keyed by the SHA-256 of its token.

use async_trait::async_trait;
use sqlx::Row;

use scarab_plugin::{
    PluginFrameSession, PluginFrameSessionStore, PluginStoreError, UiExtensionPoint,
    FRAME_SESSION_IDLE_MS,
};

use crate::plugins::plugin_store_err;
use crate::PostgresDb;

const COLUMNS: &str = "installation_id, org, run_id, step, point, principal, browser_session, \
                       created_at, last_used_at, expires_at";

fn session_from_row(r: &sqlx::postgres::PgRow) -> Result<PluginFrameSession, PluginStoreError> {
    let point: String = r.get("point");
    let point = UiExtensionPoint::parse(&point).ok_or_else(|| {
        PluginStoreError::Store(format!(
            "plugin_frame_sessions.point `{point}` is not a point"
        ))
    })?;
    Ok(PluginFrameSession {
        installation_id: r.get("installation_id"),
        org: r.get("org"),
        run_id: r.get("run_id"),
        step: r.get("step"),
        point,
        principal: r.get("principal"),
        browser_session: r.get("browser_session"),
        created_at: r.get("created_at"),
        last_used_at: r.get("last_used_at"),
        expires_at: r.get("expires_at"),
    })
}

#[async_trait]
impl PluginFrameSessionStore for PostgresDb {
    async fn put_frame_session(
        &self,
        session: &PluginFrameSession,
        token_hash: &str,
    ) -> Result<(), PluginStoreError> {
        // No upsert: a token is minted fresh, so a conflict is a CSPRNG
        // collision or a bug, and overwriting a live session is never the
        // answer.
        sqlx::query(&format!(
            "INSERT INTO plugin_frame_sessions (token_hash, {COLUMNS})
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
        ))
        .bind(token_hash)
        .bind(&session.installation_id)
        .bind(&session.org)
        .bind(&session.run_id)
        .bind(&session.step)
        .bind(session.point.as_str())
        .bind(&session.principal)
        .bind(&session.browser_session)
        .bind(session.created_at)
        .bind(session.last_used_at)
        .bind(session.expires_at)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(())
    }

    async fn frame_session(
        &self,
        token_hash: &str,
    ) -> Result<Option<PluginFrameSession>, PluginStoreError> {
        let row = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM plugin_frame_sessions WHERE token_hash = $1"
        ))
        .bind(token_hash)
        .fetch_optional(self.pool())
        .await
        .map_err(plugin_store_err)?;
        row.as_ref().map(session_from_row).transpose()
    }

    async fn touch_frame_session(
        &self,
        token_hash: &str,
        now_ms: i64,
    ) -> Result<bool, PluginStoreError> {
        let done = sqlx::query(
            "UPDATE plugin_frame_sessions
                SET last_used_at = GREATEST(last_used_at, $2)
              WHERE token_hash = $1 AND expires_at > $2 AND last_used_at > $2 - $3",
        )
        .bind(token_hash)
        .bind(now_ms)
        .bind(FRAME_SESSION_IDLE_MS)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(done.rows_affected() > 0)
    }

    async fn delete_installation_frame_sessions(
        &self,
        installation_id: &str,
    ) -> Result<u64, PluginStoreError> {
        let done = sqlx::query("DELETE FROM plugin_frame_sessions WHERE installation_id = $1")
            .bind(installation_id)
            .execute(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }

    async fn delete_expired_frame_sessions(&self, now_ms: i64) -> Result<u64, PluginStoreError> {
        let done = sqlx::query(
            "DELETE FROM plugin_frame_sessions
              WHERE expires_at <= $1 OR last_used_at <= $1 - $2",
        )
        .bind(now_ms)
        .bind(FRAME_SESSION_IDLE_MS)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }
}
