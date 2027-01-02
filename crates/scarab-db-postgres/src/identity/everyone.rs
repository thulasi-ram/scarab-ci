//! Ending everybody's access at once, for after a database was restored: what
//! somebody ended after the backup is back with it, and nobody can say which.
//! Roles, passkeys, service accounts and who was removed stay as they are.

use sqlx::{Postgres, Row, Transaction};

use scarab_identity::{IdentityError, LoginKind, SecurityEvent, SignInRecord};

use super::sign_ins::{self, LOCK_TIMEOUT};
use crate::security_events::insert_security_event;
use crate::{identity_err, PostgresDb};

/// One kind of what people and machines sign in or act with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessKind {
    Sessions,
    ApiTokens,
    ServiceAccountTokens,
    ConnectedApps,
}

impl AccessKind {
    /// The name an event's detail holds.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sessions => "sessions",
            Self::ApiTokens => "api_tokens",
            Self::ServiceAccountTokens => "service_account_tokens",
            Self::ConnectedApps => "connected_apps",
        }
    }
}

/// How many of each ended. One that had expired or was revoked before does not
/// count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EveryonesAccessEnded {
    pub sessions: u64,
    pub api_tokens: u64,
    pub service_account_tokens: u64,
    pub connected_apps: u64,
}

/// What to end, and how it is recorded.
pub struct EndEveryonesAccess<'a> {
    /// `None`: all of it.
    pub only: Option<AccessKind>,
    /// The name the sign-in log has beside each session that ends.
    pub by: &'a str,
    pub at: i64,
    /// Count, and change nothing.
    pub dry_run: bool,
    /// The install-wide event of what ended.
    pub event: &'a (dyn Fn(&EveryonesAccessEnded) -> SecurityEvent + Send + Sync),
}

impl PostgresDb {
    /// End what `end` names, with its event, in one transaction: without the
    /// record nothing ends. A server that runs meanwhile goes on, and refuses
    /// what ended from the next request. Waits two seconds for a lock.
    pub async fn end_everyones_access(
        &self,
        end: &EndEveryonesAccess<'_>,
    ) -> Result<EveryonesAccessEnded, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        sqlx::query(LOCK_TIMEOUT)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        let wanted = |kind| end.only.is_none_or(|only| only == kind);
        let mut ended = EveryonesAccessEnded::default();
        if wanted(AccessKind::Sessions) {
            ended.sessions = end_sessions(&mut tx, end).await?;
        }
        // The grants before their tokens, as a refresh and a revoke lock them.
        if wanted(AccessKind::ConnectedApps) {
            ended.connected_apps = end_connected_apps(&mut tx, end.at).await?;
        }
        if wanted(AccessKind::ApiTokens) {
            // Whatever kind is added later is one of these.
            let those = "kind NOT IN ('service', 'oauth') AND oauth_grant_id IS NULL";
            ended.api_tokens = revoke_tokens(&mut tx, those, end.at).await?;
        }
        if wanted(AccessKind::ServiceAccountTokens) {
            let those = "kind = 'service'";
            ended.service_account_tokens = revoke_tokens(&mut tx, those, end.at).await?;
        }
        if end.dry_run {
            tx.rollback().await.map_err(identity_err)?;
            return Ok(ended);
        }
        insert_security_event(&mut *tx, &(end.event)(&ended))
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(ended)
    }
}

/// Delete every session, with a record for each that was live. A passkey
/// confirmation belongs to its session, and a plugin's page asks with one, so
/// both end with it.
async fn end_sessions(
    tx: &mut Transaction<'_, Postgres>,
    end: &EndEveryonesAccess<'_>,
) -> Result<u64, IdentityError> {
    let held = sqlx::query(
        "SELECT id, principal->>'subject' AS principal_id, login_kind FROM sessions
          WHERE expires_at > $1 ORDER BY id FOR UPDATE",
    )
    .bind(end.at)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    let ids: Vec<String> = held.iter().map(|row| row.get("id")).collect();
    sqlx::query("DELETE FROM sessions WHERE id = ANY($1)")
        .bind(&ids)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    if !end.dry_run {
        for row in &held {
            let login_kind = LoginKind::from_stored(&row.get::<String, _>("login_kind"));
            let (id, who): (String, String) = (row.get("id"), row.get("principal_id"));
            let record = SignInRecord::ended(&id, &who, login_kind, end.by, end.at);
            sign_ins::append(tx, &record).await.map_err(identity_err)?;
        }
    }
    Ok(held.len() as u64)
}

/// Revoke every grant, the tokens made from one, and the codes that would
/// become one.
async fn end_connected_apps(
    tx: &mut Transaction<'_, Postgres>,
    at: i64,
) -> Result<u64, IdentityError> {
    sqlx::query("DELETE FROM oauth_authorization_codes")
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    let grants = sqlx::query(
        "UPDATE oauth_grants SET revoked_at = $1, revoked_reason = 'all access ended'
          WHERE revoked_at IS NULL AND expires_at > $1",
    )
    .bind(at)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    revoke_tokens(tx, "(kind = 'oauth' OR oauth_grant_id IS NOT NULL)", at).await?;
    Ok(grants.rows_affected())
}

/// Revoke every live token that `those`, a condition of this file, names.
async fn revoke_tokens(
    tx: &mut Transaction<'_, Postgres>,
    those: &str,
    at: i64,
) -> Result<u64, IdentityError> {
    let done = sqlx::query(&format!(
        "UPDATE api_tokens SET revoked_at = $1
          WHERE revoked_at IS NULL AND expires_at > $1 AND {those}"
    ))
    .bind(at)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    Ok(done.rows_affected())
}
