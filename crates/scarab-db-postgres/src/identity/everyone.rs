//! Ending everybody's access at once, for after a database was restored: what
//! somebody ended after the backup is back with it, and nobody can say which.
//! Roles, passkeys, service accounts and who was removed stay as they are.

use sqlx::{Postgres, Row, Transaction};

use scarab_identity::{IdentityError, LoginKind, SecurityEvent, SignInRecord};

use super::sign_ins::{self, LOCK_TIMEOUT};
use crate::security_events::insert_security_event;
use crate::{identity_err, PostgresDb};

/// What can hold or become access, in the order a server writes them. Reads go
/// on, so requests are answered. A write waits for the commit, so nothing is
/// stored that the statements below do not see.
const LOCK_ALL: &str = "LOCK TABLE sessions, oauth_authorization_codes, oauth_grants, api_tokens
                            IN SHARE ROW EXCLUSIVE MODE";

/// How many of each ended. One that had expired or was revoked before does not
/// count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EveryonesAccessEnded {
    pub sessions: u64,
    pub api_tokens: u64,
    pub service_account_tokens: u64,
    pub connected_apps: u64,
}

/// How everybody's access ends, and how that is recorded.
pub struct EndEveryonesAccess<'a> {
    /// The name the sign-in log has beside each session that ends.
    pub by: &'a str,
    /// Count, and change nothing.
    pub dry_run: bool,
    /// The install-wide event of what ended, at a time of the database's clock.
    /// `None`: nothing to record.
    pub event: &'a (dyn Fn(&EveryonesAccessEnded, i64) -> Option<SecurityEvent> + Send + Sync),
}

impl PostgresDb {
    /// End every session, token and connected app, with the event of it, in one
    /// transaction: without the record nothing ends. A write that a server had
    /// begun is waited for, two seconds at most ([`IdentityError::Busy`]).
    ///
    /// A server that checked a caller before this, and stores the new token
    /// after it, is not held up by the lock: call it again to end that one too.
    pub async fn end_everyones_access(
        &self,
        end: &EndEveryonesAccess<'_>,
    ) -> Result<EveryonesAccessEnded, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        for sql in [LOCK_TIMEOUT, LOCK_ALL] {
            sqlx::query(sql)
                .execute(&mut *tx)
                .await
                .map_err(identity_err)?;
        }
        let at =
            sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::BIGINT")
                .fetch_one(&mut *tx)
                .await
                .map_err(identity_err)?;
        let ended = EveryonesAccessEnded {
            sessions: end_sessions(&mut tx, end.by, at).await?,
            connected_apps: end_connected_apps(&mut tx, at).await?,
            // Whatever kind is added later is one of these.
            api_tokens: revoke_tokens(
                &mut tx,
                "kind NOT IN ('service', 'oauth') AND oauth_grant_id IS NULL",
                at,
            )
            .await?,
            service_account_tokens: revoke_tokens(&mut tx, "kind = 'service'", at).await?,
        };
        if end.dry_run {
            tx.rollback().await.map_err(identity_err)?;
            return Ok(ended);
        }
        if let Some(event) = (end.event)(&ended, at) {
            insert_security_event(&mut *tx, &event)
                .await
                .map_err(identity_err)?;
        }
        tx.commit().await.map_err(identity_err)?;
        Ok(ended)
    }
}

/// Delete every session, with a record for each that was live. A passkey
/// confirmation belongs to its session, and a plugin's page asks with one, so
/// both end with it.
async fn end_sessions(
    tx: &mut Transaction<'_, Postgres>,
    by: &str,
    at: i64,
) -> Result<u64, IdentityError> {
    let mut live: Vec<(String, String, String)> = sqlx::query(
        "DELETE FROM sessions
          RETURNING id, principal->>'subject' AS who, login_kind, expires_at > $1 AS live",
    )
    .bind(at)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?
    .iter()
    .filter(|row| row.get("live"))
    .map(|row| (row.get("id"), row.get("who"), row.get("login_kind")))
    .collect();
    live.sort();
    for (id, who, login_kind) in &live {
        let record = SignInRecord::ended(id, who, LoginKind::from_stored(login_kind), by, at);
        sign_ins::append(tx, &record).await.map_err(identity_err)?;
    }
    Ok(live.len() as u64)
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
    let live = revoke(
        tx,
        "UPDATE oauth_grants SET revoked_at = $1, revoked_reason = 'all access ended'
          WHERE revoked_at IS NULL",
        at,
    )
    .await?;
    revoke_tokens(tx, "(kind = 'oauth' OR oauth_grant_id IS NOT NULL)", at).await?;
    Ok(live)
}

/// Revoke every token that `those`, a condition of this file, names.
async fn revoke_tokens(
    tx: &mut Transaction<'_, Postgres>,
    those: &str,
    at: i64,
) -> Result<u64, IdentityError> {
    let all = format!("UPDATE api_tokens SET revoked_at = $1 WHERE revoked_at IS NULL AND {those}");
    revoke(tx, &all, at).await
}

/// Run `update`, which revokes at `$1`; how many of its rows were live. Those
/// that had expired are revoked as well: a server's clock may be behind.
async fn revoke(
    tx: &mut Transaction<'_, Postgres>,
    update: &str,
    at: i64,
) -> Result<u64, IdentityError> {
    let live: i64 = sqlx::query_scalar(&format!(
        "WITH done AS ({update} RETURNING expires_at)
         SELECT count(*) FROM done WHERE expires_at > $1"
    ))
    .bind(at)
    .fetch_one(&mut **tx)
    .await
    .map_err(identity_err)?;
    Ok(live as u64)
}
