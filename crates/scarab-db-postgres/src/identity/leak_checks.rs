//! [`LeakCheckLimitsStore`] on Postgres (migration 0109): each org's limits
//! on leak checks.

use async_trait::async_trait;
use sqlx::Row;

use scarab_identity::{ChangeRecord, IdentityError, LeakCheckLimits, LeakCheckLimitsStore};

use crate::security_events::record_change;
use crate::{identity_err, PostgresDb};

/// A stored limit as a `u32`. The table's CHECKs keep it in 0..=1000, so a
/// negative one is a row this binary cannot read: refused, never clamped.
fn limit(row: &sqlx::postgres::PgRow, column: &str) -> Result<u32, IdentityError> {
    u32::try_from(row.get::<i32, _>(column)).map_err(|_| {
        IdentityError::Issuance(format!(
            "`org_leak_check_limits.{column}` holds an unreadable limit"
        ))
    })
}

#[async_trait]
impl LeakCheckLimitsStore for PostgresDb {
    async fn leak_check_limits(&self, org: &str) -> Result<Option<LeakCheckLimits>, IdentityError> {
        let row = sqlx::query("SELECT per_hour, per_day FROM org_leak_check_limits WHERE org = $1")
            .bind(org)
            .fetch_optional(self.pool())
            .await
            .map_err(identity_err)?;
        row.map(|r| {
            Ok(LeakCheckLimits {
                per_hour: limit(&r, "per_hour")?,
                per_day: limit(&r, "per_day")?,
            })
        })
        .transpose()
    }

    async fn put_leak_check_limits(
        &self,
        org: &str,
        limits: LeakCheckLimits,
        updated_by: &str,
        updated_at: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<LeakCheckLimits>, IdentityError> {
        let per_hour = i32::try_from(limits.per_hour)
            .map_err(|_| IdentityError::Conflict("the hourly limit is out of range".into()))?;
        let per_day = i32::try_from(limits.per_day)
            .map_err(|_| IdentityError::Conflict("the daily limit is out of range".into()))?;
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        // An org with no row gets one, and had no limits before. A
        // concurrent first insert makes this one wait for it and then do
        // nothing, so the row is read below with that insert's limits.
        let inserted = sqlx::query(
            "INSERT INTO org_leak_check_limits (org, per_hour, per_day, updated_by, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (org) DO NOTHING",
        )
        .bind(org)
        .bind(per_hour)
        .bind(per_day)
        .bind(updated_by)
        .bind(updated_at)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?
        .rows_affected();
        let with_old = |old: LeakCheckLimits| record.map(|r| r.noting("old", old.as_detail()));
        if inserted == 1 {
            record_change(&mut tx, with_old(LeakCheckLimits::default()).as_ref())
                .await
                .map_err(identity_err)?;
            tx.commit().await.map_err(identity_err)?;
            return Ok(None);
        }
        // The row is locked until the commit: a concurrent change reads it
        // only after this one, with this one's limits.
        let row = sqlx::query(
            "SELECT per_hour, per_day FROM org_leak_check_limits WHERE org = $1 FOR UPDATE",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .map_err(identity_err)?;
        let old = LeakCheckLimits {
            per_hour: limit(&row, "per_hour")?,
            per_day: limit(&row, "per_day")?,
        };
        sqlx::query(
            "UPDATE org_leak_check_limits
             SET per_hour = $2, per_day = $3, updated_by = $4, updated_at = $5
             WHERE org = $1",
        )
        .bind(org)
        .bind(per_hour)
        .bind(per_day)
        .bind(updated_by)
        .bind(updated_at)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        record_change(&mut tx, with_old(old).as_ref())
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(Some(old))
    }
}
