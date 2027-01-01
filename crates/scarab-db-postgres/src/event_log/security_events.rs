//! The OrgSecurityEventLog on Postgres (ADR-0073 §7, migration 0062): the
//! append every store makes with its change, and the log's own port. It
//! stands below the stores: they write to it, and it knows none of them.

use async_trait::async_trait;
use sqlx::{Acquire, Row};

use scarab_identity::{
    ChangeRecord, IdentityError, OrgSecurityEventLog, SecurityEvent, SecurityEventFilter,
    WhenUnrecorded,
};

use super::EventLog;
use crate::{identity_err, PostgresDb};

/// Append one OrgSecurityEventLog row, on a pool or inside a transaction.
pub(crate) async fn insert_security_event<'e, E: sqlx::PgExecutor<'e>>(
    ex: E,
    e: &SecurityEvent,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO org_security_events
             (id, org, at, kind, subject, caller, op, target, confirmation_id, request_id,
              passkey_id, session_hash, detail)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         RETURNING seq",
    )
    .bind(&e.id)
    .bind(&e.org)
    .bind(e.at)
    .bind(&e.kind)
    .bind(&e.subject)
    .bind(&e.caller)
    .bind(&e.op)
    .bind(&e.target)
    .bind(&e.confirmation_id)
    .bind(&e.request_id)
    .bind(&e.passkey_id)
    .bind(&e.session_hash)
    .bind(&e.detail)
    .fetch_one(ex)
    .await
}

/// How long an append may wait for a lock on the log. Each one that waits
/// holds a connection, and the pool has few: without a limit, a locked log
/// would leave none for a kill.
const LOCK_TIMEOUT: &str = "SET LOCAL lock_timeout = '2s'";

/// Append `event` inside `tx`, waiting for a lock on the log for at most two
/// seconds.
async fn append_within_lock_timeout(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &SecurityEvent,
) -> Result<i64, sqlx::Error> {
    sqlx::query(LOCK_TIMEOUT).execute(&mut **tx).await?;
    insert_security_event(&mut **tx, event).await
}

/// Append `record`'s event inside `tx`: the last statement before the commit,
/// once the change is made. A change that must work without its event (a kill,
/// a revoke) appends it under a savepoint, so an append that fails, or that
/// waits on a lock for longer than two seconds, undoes only itself: it is
/// logged and counted, and the change commits.
pub(crate) async fn record_change(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    record: Option<&ChangeRecord>,
) -> Result<(), sqlx::Error> {
    let Some(ChangeRecord {
        event,
        when_unrecorded,
    }) = record
    else {
        return Ok(());
    };
    if *when_unrecorded == WhenUnrecorded::RefuseChange {
        return append_within_lock_timeout(tx, event).await.map(|_| ());
    }
    let mut savepoint = tx.begin().await?;
    match append_within_lock_timeout(&mut savepoint, event).await {
        Ok(_) => savepoint.commit().await,
        Err(e) => {
            // When this fails too, the connection is gone and the change with
            // it: nothing was done that has no event.
            savepoint.rollback().await?;
            EventLog::Security.count_lost();
            tracing::error!(
                error = %e,
                event = %event.for_server_log(),
                "a change is made and the security event log did not take its event"
            );
            Ok(())
        }
    }
}

/// Append the `event` of a removal that stands without it, inside `tx`: what
/// [`record_change`] does with a [`ChangeRecord::best_effort`].
pub(crate) async fn record_removal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &SecurityEvent,
) -> Result<(), sqlx::Error> {
    record_change(tx, Some(&ChangeRecord::best_effort(event.clone()))).await
}

pub(super) const EVENT_COLUMNS: &str = "seq, id, org, at, kind, subject, caller, op, target, \
     confirmation_id, request_id, passkey_id, session_hash, detail";

pub(super) fn event_from_row(r: &sqlx::postgres::PgRow) -> SecurityEvent {
    SecurityEvent {
        seq: r.get("seq"),
        id: r.get("id"),
        org: r.get("org"),
        at: r.get("at"),
        kind: r.get("kind"),
        subject: r.get("subject"),
        caller: r.get("caller"),
        op: r.get("op"),
        target: r.get("target"),
        confirmation_id: r.get("confirmation_id"),
        request_id: r.get("request_id"),
        passkey_id: r.get("passkey_id"),
        session_hash: r.get("session_hash"),
        detail: r.get("detail"),
    }
}

#[async_trait]
impl OrgSecurityEventLog for PostgresDb {
    async fn append(&self, e: &SecurityEvent) -> Result<i64, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let seq = append_within_lock_timeout(&mut tx, e)
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(seq)
    }

    async fn list(&self, f: &SecurityEventFilter) -> Result<Vec<SecurityEvent>, IdentityError> {
        // The Org log (ADR-0073 §7): the Org's own events, plus Org-less
        // events of the allowed kinds (confirmations, passkeys) about anyone
        // holding a live binding anywhere in the Org — membership read now,
        // not at append. Newest first by `seq`, which is unique, so a keyset
        // page (`seq < before_seq`) never repeats or skips a row.
        let orgless: Vec<String> = scarab_identity::security_event_kind::ORG_VISIBLE_ORGLESS
            .iter()
            .map(|k| k.to_string())
            .collect();
        let rows = sqlx::query(&format!(
            "SELECT {EVENT_COLUMNS} FROM org_security_events e
             WHERE ($1::text IS NULL
                    OR e.org = $1
                    OR (e.org IS NULL AND e.kind = ANY($6) AND e.subject IN (
                        SELECT subject FROM rbac_bindings WHERE org = $1 AND role IS NOT NULL
                        UNION
                        SELECT p.handle FROM principals p
                        JOIN rbac_bindings b ON b.subject = p.id
                        WHERE b.org = $1 AND b.role IS NOT NULL)))
               AND ($2::text IS NULL OR e.subject = $2 OR e.subject = ANY($10))
               AND (cardinality($3::text[]) = 0 OR e.kind = ANY($3))
               AND ($4::bigint IS NULL OR e.seq < $4)
               AND ($7::bigint IS NULL OR e.at >= $7)
               AND ($8::bigint IS NULL OR e.at < $8)
               AND ($9::text IS NULL
                    OR (strpos(lower(coalesce(e.target, '')), lower($9)) > 0
                        AND ($1::text IS NULL OR e.org IS NOT NULL)))
             ORDER BY e.seq DESC
             LIMIT $5"
        ))
        .bind(&f.org)
        .bind(&f.subject)
        .bind(&f.kinds)
        .bind(f.before_seq)
        .bind(i64::from(f.limit.max(1)))
        .bind(&orgless)
        .bind(f.from_at)
        .bind(f.to_at)
        .bind(&f.target_contains)
        .bind(&f.subject_aliases)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows.iter().map(event_from_row).collect())
    }

    async fn last_left(
        &self,
        org: &str,
        principals: &[String],
    ) -> Result<std::collections::HashMap<String, i64>, IdentityError> {
        if principals.is_empty() {
            return Ok(Default::default());
        }
        // Few rows per person, found by `org_security_events_subject_idx`.
        let rows = sqlx::query(
            "SELECT subject, max(at) AS at FROM org_security_events
             WHERE subject = ANY($1) AND org = $2 AND starts_with(kind, $3)
             GROUP BY subject",
        )
        .bind(principals)
        .bind(org)
        .bind(scarab_identity::security_event_kind::LEFT_ORG_PREFIX)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| (r.get("subject"), r.get("at")))
            .collect())
    }
}
