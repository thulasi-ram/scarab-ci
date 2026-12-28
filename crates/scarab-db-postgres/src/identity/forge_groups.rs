//! [`ForgeGroupStore`] on Postgres (migration 0156): the teams an org's
//! approvers may name, with the copy of each one's members.
//!
//! `next_read_at` is the turn to read a team: a replica takes it by moving
//! the time ahead in one statement, committed before it asks the forge, so no
//! transaction and no connection waits on a forge.

use async_trait::async_trait;
use sqlx::postgres::PgRow;
use sqlx::Row;

use scarab_identity::{
    ApproverKind, FailedRead, ForgeGroup, ForgeGroupMember, ForgeGroupStore, ForgeLogin,
    MemberGroupError, MembersChange, MembersEvent, SecurityEvent, CLAIM_MS, READ_EVERY_MS,
};

use super::member_groups::bound_group_event;
use crate::security_events::insert_security_event;
use crate::PostgresDb;

/// `$1`'s teams, `$2` and `$3` naming each login provider and its forge:
/// `people` holds `[account id, principal id]` for each member who signed in.
const TEAMS: &str = "SELECT g.*,
        COALESCE((SELECT jsonb_agg(jsonb_build_array(i.external_id, i.principal_id)
                                   ORDER BY i.principal_id)
                    FROM unnest($2::text[], $3::text[]) l (provider, forge_url)
                    CROSS JOIN jsonb_array_elements(g.members) m
                    JOIN principal_identities i
                      ON i.provider = l.provider AND i.external_id = m ->> 'id'
                   WHERE l.forge_url = g.forge_url), '[]') AS people
     FROM forge_groups g WHERE g.org = $1";

fn store_err(e: sqlx::Error) -> MemberGroupError {
    MemberGroupError::Store(e.to_string())
}

fn id_column(id: u64) -> Result<i64, MemberGroupError> {
    i64::try_from(id).map_err(|_| MemberGroupError::Store(format!("forge id {id} is too large")))
}

/// A row of `forge_groups`, its members matched to nobody.
fn group_from_row(r: &PgRow) -> Result<ForgeGroup, MemberGroupError> {
    let id = |column: &str| u64::try_from(r.get::<i64, _>(column)).unwrap_or_default();
    Ok(ForgeGroup {
        id: r.get("id"),
        org: r.get("org"),
        forge_url: r.get("forge_url"),
        account_id: id("account_id"),
        team_id: id("team_id"),
        path: r.get("path"),
        members: serde_json::from_value(r.get("members"))
            .map_err(|e| MemberGroupError::Store(format!("a team's members: {e}")))?,
        read_at: r.get("read_at"),
        failed_at: r.get("failed_at"),
        read_error: r.get("read_error"),
        unreadable: r.get("unreadable"),
        tried_at: r.get("tried_at"),
        next_read_at: r.get("next_read_at"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    })
}

/// A row of [`TEAMS`]. An account linked through two providers of one forge
/// is one person either way: a Principal pins an account once per provider.
fn matched_group(r: &PgRow) -> Result<ForgeGroup, MemberGroupError> {
    let mut group = group_from_row(r)?;
    let people: Vec<(String, String)> = serde_json::from_value(r.get("people"))
        .map_err(|e| MemberGroupError::Store(format!("a team's people: {e}")))?;
    for m in &mut group.members {
        m.person = people
            .iter()
            .find(|(account, _)| *account == m.account_id)
            .map(|(_, person)| person.clone());
    }
    Ok(group)
}

/// `members` as they are stored: by account id, so one order means one list.
fn stored(members: &[ForgeGroupMember]) -> Result<serde_json::Value, MemberGroupError> {
    let mut sorted: Vec<&ForgeGroupMember> = members.iter().collect();
    sorted.sort_by(|a, b| a.account_id.cmp(&b.account_id));
    sorted.dedup_by(|a, b| a.account_id == b.account_id);
    serde_json::to_value(sorted).map_err(|e| MemberGroupError::Store(e.to_string()))
}

impl PostgresDb {
    async fn teams(
        &self,
        org: &str,
        only: Option<&[String]>,
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        let providers: Vec<&str> = logins.iter().map(|l| l.provider.as_str()).collect();
        let forges: Vec<&str> = logins.iter().map(|l| l.forge_url.as_str()).collect();
        sqlx::query(&format!(
            "{TEAMS} AND ($4::text[] IS NULL OR g.id = ANY($4)) ORDER BY lower(g.path), g.id"
        ))
        .bind(org)
        .bind(providers)
        .bind(forges)
        .bind(only)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?
        .iter()
        .map(matched_group)
        .collect()
    }
}

#[async_trait]
impl ForgeGroupStore for PostgresDb {
    async fn forge_groups(
        &self,
        org: &str,
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        self.teams(org, None, logins).await
    }

    async fn forge_groups_by_id(
        &self,
        org: &str,
        ids: &[String],
        logins: &[ForgeLogin],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.teams(org, Some(ids), logins).await
    }

    async fn add_forge_group(
        &self,
        group: &ForgeGroup,
        confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<String, MemberGroupError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        crate::chart_items::keep_chart_out(&mut tx)
            .await
            .map_err(store_err)?;
        let id: String = sqlx::query_scalar(
            "INSERT INTO forge_groups (id, org, forge_url, account_id, team_id, path, members,
                                       read_at, tried_at, next_read_at, created_by, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (org, forge_url, account_id, team_id)
             DO UPDATE SET path = EXCLUDED.path
             RETURNING id",
        )
        .bind(&group.id)
        .bind(&group.org)
        .bind(&group.forge_url)
        .bind(id_column(group.account_id)?)
        .bind(id_column(group.team_id)?)
        .bind(&group.path)
        .bind(stored(&group.members)?)
        .bind(group.read_at)
        .bind(group.tried_at)
        .bind(group.next_read_at)
        .bind(&group.created_by)
        .bind(group.created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        let kind = ApproverKind::ForgeGroup;
        let named = (id.as_str(), group.path.as_str());
        let bound = bound_group_event(&mut tx, &group.org, kind, named, confirmed, event).await?;
        // A team the org had already is news only when it became an approver.
        if id == group.id || bound != *event {
            insert_security_event(&mut *tx, &bound)
                .await
                .map_err(store_err)?;
        }
        tx.commit().await.map_err(store_err)?;
        Ok(id)
    }

    async fn claim_read(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<Option<ForgeGroup>, MemberGroupError> {
        sqlx::query(
            "UPDATE forge_groups SET tried_at = $2, next_read_at = $2 + $3
              WHERE id = $1 AND next_read_at <= $2 RETURNING *",
        )
        .bind(id)
        .bind(now_ms)
        .bind(CLAIM_MS)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?
        .as_ref()
        .map(group_from_row)
        .transpose()
    }

    async fn claim_due(&self, now_ms: i64) -> Result<Option<ForgeGroup>, MemberGroupError> {
        sqlx::query(
            "UPDATE forge_groups SET tried_at = $1, next_read_at = $1 + $2
              WHERE id = (
                SELECT g.id FROM forge_groups g
                 WHERE g.next_read_at <= $1 AND g.tried_at <= $1 - $3
                   AND (EXISTS (SELECT 1 FROM org_environments e
                                 WHERE e.org = g.org AND g.id = ANY (e.approvers))
                     OR EXISTS (SELECT 1 FROM environment_project_overlays o
                                 WHERE o.org = g.org AND g.id = ANY (o.approvers)))
                 ORDER BY g.tried_at, g.id
                 LIMIT 1
                 FOR UPDATE OF g SKIP LOCKED)
              RETURNING *",
        )
        .bind(now_ms)
        .bind(CLAIM_MS)
        .bind(READ_EVERY_MS)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?
        .as_ref()
        .map(group_from_row)
        .transpose()
    }

    async fn store_read(
        &self,
        id: &str,
        began_ms: i64,
        members: &[ForgeGroupMember],
        event: &MembersEvent<'_>,
    ) -> Result<bool, MemberGroupError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let row =
            sqlx::query("SELECT * FROM forge_groups WHERE id = $1 AND read_at < $2 FOR UPDATE")
                .bind(id)
                .bind(began_ms)
                .fetch_optional(&mut *tx)
                .await
                .map_err(store_err)?;
        let Some(before) = row.as_ref().map(group_from_row).transpose()? else {
            return Ok(false);
        };
        let new = stored(members)?;
        // Most reads change nothing: the members are then not written again.
        let new = (stored(&before.members)? != new).then_some(new);
        sqlx::query(
            "UPDATE forge_groups
                SET members = COALESCE($3, members), read_at = $2,
                    next_read_at = GREATEST(next_read_at, $2 + $4),
                    failed_at = NULL, read_error = NULL, unreadable = false
              WHERE id = $1",
        )
        .bind(id)
        .bind(began_ms)
        .bind(new)
        .bind(scarab_identity::COPY_FRESH_MS)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        if let Some(change) = MembersChange::between(&before.members, members) {
            insert_security_event(&mut *tx, &event(&before, &change))
                .await
                .map_err(store_err)?;
        }
        tx.commit().await.map_err(store_err)?;
        Ok(true)
    }

    async fn store_failure(
        &self,
        claimed: &ForgeGroup,
        failure: &FailedRead,
    ) -> Result<(), MemberGroupError> {
        let query = if failure.whole_account {
            sqlx::query(
                "UPDATE forge_groups
                    SET failed_at = $1, read_error = $2, unreadable = false,
                        next_read_at = GREATEST(next_read_at, $3)
                  WHERE org = $4 AND forge_url = $5 AND account_id = $6",
            )
            .bind(failure.at)
            .bind(&failure.cause)
            .bind(failure.next_read_at)
            .bind(&claimed.org)
            .bind(&claimed.forge_url)
            .bind(id_column(claimed.account_id)?)
        } else {
            sqlx::query(
                "UPDATE forge_groups
                    SET failed_at = $1, read_error = $2, next_read_at = $3, unreadable = $4
                  WHERE id = $5 AND tried_at = $6",
            )
            .bind(failure.at)
            .bind(&failure.cause)
            .bind(failure.next_read_at)
            .bind(failure.unreadable)
            .bind(&claimed.id)
            .bind(claimed.tried_at)
        };
        query.execute(self.pool()).await.map_err(store_err)?;
        Ok(())
    }
}
