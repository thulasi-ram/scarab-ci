//! [`MemberGroupStore`] on Postgres (migration 0156): the groups an org's
//! admins manage, and what offboarding takes a person out of.

use std::collections::HashMap;

use async_trait::async_trait;
use sqlx::Row;

use scarab_identity::security_event_kind::LEFT_ORG_PREFIX;
use scarab_identity::{
    ApproverKind, GroupMember, GroupUse, IdentityError, MemberGroup, MemberGroupError,
    MemberGroupStore, NamedApproverEntry, SecurityEvent, MAX_GROUP_MEMBERS,
};

use crate::chart_items::{bind_waiting_group, keep_chart_out};
use crate::security_events::{insert_security_event, record_removal};
use crate::{identity_err, PostgresDb};

type Tx = sqlx::Transaction<'static, sqlx::Postgres>;

/// A group's row and its members, oldest first.
const GROUPS: &str = "SELECT g.id, g.org, g.name, g.created_by, g.created_at,
        COALESCE((SELECT jsonb_agg(jsonb_build_array(m.principal_id, m.added_by, m.added_at)
                                   ORDER BY m.added_at, m.principal_id)
                  FROM org_group_members m WHERE m.group_id = g.id), '[]') AS members
     FROM org_groups g WHERE g.org = $1";

/// Each approver entry of `$1`'s Environments and overlays that names a group.
const USES: &str = "SELECT a AS id, e.name AS environment, NULL AS project
       FROM org_environments e, unnest(e.approvers) a
      WHERE e.org = $1 AND a LIKE '~%'
     UNION
     SELECT a, o.environment, o.project
       FROM environment_project_overlays o, unnest(o.approvers) a
      WHERE o.org = $1 AND a LIKE '~%'
     ORDER BY 2, 3 NULLS FIRST";

fn store_err(e: sqlx::Error) -> MemberGroupError {
    MemberGroupError::Store(e.to_string())
}

fn group_from_row(r: &sqlx::postgres::PgRow) -> Result<MemberGroup, MemberGroupError> {
    let members: Vec<(String, String, i64)> = serde_json::from_value(r.get("members"))
        .map_err(|e| MemberGroupError::Store(format!("a group's members: {e}")))?;
    Ok(MemberGroup {
        id: r.get("id"),
        org: r.get("org"),
        name: r.get("name"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        members: members
            .into_iter()
            .map(|(principal, added_by, added_at)| GroupMember {
                principal,
                added_by,
                added_at,
            })
            .collect(),
    })
}

/// A write of `name`: its unique index says it is taken.
fn name_err(e: sqlx::Error, name: &str) -> MemberGroupError {
    match e.as_database_error() {
        Some(db) if db.is_unique_violation() => MemberGroupError::NameTaken(name.to_string()),
        _ => store_err(e),
    }
}

async fn uses<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    org: &str,
) -> Result<HashMap<String, Vec<GroupUse>>, MemberGroupError> {
    let mut by_group: HashMap<String, Vec<GroupUse>> = HashMap::new();
    for r in sqlx::query(USES)
        .bind(org)
        .fetch_all(ex)
        .await
        .map_err(store_err)?
    {
        by_group.entry(r.get("id")).or_default().push(GroupUse {
            environment: r.get("environment"),
            project: r.get("project"),
        });
    }
    Ok(by_group)
}

impl PostgresDb {
    /// A transaction that holds `org`'s group `id` against every other write
    /// to it, or [`MemberGroupError::NotFound`].
    async fn locked_group(&self, org: &str, id: &str) -> Result<Tx, MemberGroupError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        keep_chart_out(&mut tx).await.map_err(store_err)?;
        sqlx::query("SELECT 1 FROM org_groups WHERE org = $1 AND id = $2 FOR UPDATE")
            .bind(org)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(store_err)?
            .ok_or(MemberGroupError::NotFound)?;
        Ok(tx)
    }

    /// Remove `principal`, who left `org`, from each of its groups, with one
    /// event per group (`event` builds it from the group's id and name), in
    /// one transaction. A group that empties holds the gates that need it.
    pub async fn leave_org_groups_recorded(
        &self,
        org: &str,
        principal: &str,
        event: &(dyn Fn(&str, &str) -> SecurityEvent + Send + Sync),
    ) -> Result<usize, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let left = sqlx::query(
            "DELETE FROM org_group_members m USING org_groups g
             WHERE g.id = m.group_id AND g.org = $1 AND m.principal_id = $2
             RETURNING g.id, g.name",
        )
        .bind(org)
        .bind(principal)
        .fetch_all(&mut *tx)
        .await
        .map_err(identity_err)?;
        for r in &left {
            let (id, name): (String, String) = (r.get("id"), r.get("name"));
            insert_security_event(&mut *tx, &event(&id, &name))
                .await
                .map_err(identity_err)?;
        }
        tx.commit().await.map_err(identity_err)?;
        Ok(left.len())
    }
}

/// The groups of `from`, whom a link folds into `into`, become `into`'s, each
/// once and with the later time. One the log says `from` left the org of
/// after they were added does not: `into` would count under a new name.
pub(super) async fn merge_group_members(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    from: &str,
    into: &str,
) -> Result<(), IdentityError> {
    sqlx::query(
        "INSERT INTO org_group_members (group_id, principal_id, added_by, added_at)
         SELECT m.group_id, $2, m.added_by, m.added_at
           FROM org_group_members m JOIN org_groups g ON g.id = m.group_id
          WHERE m.principal_id = $1
            AND NOT EXISTS (SELECT 1 FROM org_security_events e
                             WHERE e.org = g.org AND e.subject = $1
                               AND starts_with(e.kind, $3) AND e.at >= m.added_at)
         ON CONFLICT (group_id, principal_id)
         DO UPDATE SET added_at = GREATEST(org_group_members.added_at, EXCLUDED.added_at)",
    )
    .bind(from)
    .bind(into)
    .bind(LEFT_ORG_PREFIX)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    sqlx::query("DELETE FROM org_group_members WHERE principal_id = $1")
        .bind(from)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    Ok(())
}

/// Make the group `id`, called `name` from now on, every approver of the
/// Helm chart that waits for that name in `org`; without `confirmed` that
/// is refused. `event`, with the Environments where it is one.
pub(super) async fn bound_group_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    kind: ApproverKind,
    (id, name): (&str, &str),
    confirmed: bool,
    event: &SecurityEvent,
) -> Result<SecurityEvent, MemberGroupError> {
    let named = NamedApproverEntry {
        kind,
        name: name.to_string(),
    };
    let bound = bind_waiting_group(tx, org, &named, id, event.at)
        .await
        .map_err(store_err)?;
    if !bound.is_empty() && !confirmed {
        // The caller's transaction ends here, so nothing was bound.
        return Err(MemberGroupError::ApproverWaits(bound));
    }
    let mut event = event.clone();
    if !bound.is_empty() {
        event.detail["now_approves_in"] = bound.into();
    }
    Ok(event)
}

#[async_trait]
impl MemberGroupStore for PostgresDb {
    async fn groups(&self, org: &str) -> Result<Vec<MemberGroup>, MemberGroupError> {
        sqlx::query(&format!("{GROUPS} ORDER BY lower(g.name), g.id"))
            .bind(org)
            .fetch_all(self.pool())
            .await
            .map_err(store_err)?
            .iter()
            .map(group_from_row)
            .collect()
    }

    async fn groups_by_id(
        &self,
        org: &str,
        ids: &[String],
    ) -> Result<Vec<MemberGroup>, MemberGroupError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query(&format!("{GROUPS} AND g.id = ANY($2) ORDER BY g.id"))
            .bind(org)
            .bind(ids)
            .fetch_all(self.pool())
            .await
            .map_err(store_err)?
            .iter()
            .map(group_from_row)
            .collect()
    }

    async fn create_group(
        &self,
        group: &MemberGroup,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        keep_chart_out(&mut tx).await.map_err(store_err)?;
        sqlx::query(
            "INSERT INTO org_groups (id, org, name, created_by, created_at)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&group.id)
        .bind(&group.org)
        .bind(&group.name)
        .bind(&group.created_by)
        .bind(group.created_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| name_err(e, &group.name))?;
        // It has no members yet; adding one asks for a passkey.
        let event = bound_group_event(
            &mut tx,
            &group.org,
            ApproverKind::Group,
            (&group.id, &group.name),
            true,
            event,
        )
        .await?;
        insert_security_event(&mut *tx, &event)
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)
    }

    async fn rename_group(
        &self,
        org: &str,
        id: &str,
        name: &str,
        confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        let mut tx = self.locked_group(org, id).await?;
        sqlx::query("UPDATE org_groups SET name = $2 WHERE id = $1")
            .bind(id)
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(|e| name_err(e, name))?;
        let kind = ApproverKind::Group;
        let event = bound_group_event(&mut tx, org, kind, (id, name), confirmed, event).await?;
        insert_security_event(&mut *tx, &event)
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)
    }

    async fn delete_group(
        &self,
        org: &str,
        id: &str,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        let mut tx = self.locked_group(org, id).await?;
        if let Some(uses) = uses(&mut *tx, org).await?.remove(id) {
            return Err(MemberGroupError::InUse(uses));
        }
        sqlx::query("DELETE FROM org_groups WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        record_removal(&mut tx, event).await.map_err(store_err)?;
        tx.commit().await.map_err(store_err)
    }

    async fn add_group_members(
        &self,
        org: &str,
        id: &str,
        principals: &[String],
        added_by: &str,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<(), MemberGroupError> {
        let mut tx = self.locked_group(org, id).await?;
        let after: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM (SELECT principal_id FROM org_group_members WHERE group_id = $1
                                   UNION SELECT unnest($2::text[])) people",
        )
        .bind(id)
        .bind(principals)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        if after > MAX_GROUP_MEMBERS as i64 {
            return Err(MemberGroupError::TooManyMembers);
        }
        // With no login the server has no list of people to look in first.
        let unknown: Option<String> = sqlx::query_scalar(
            "SELECT p FROM unnest($1::text[]) p
              WHERE NOT EXISTS (SELECT 1 FROM principals WHERE id = p) LIMIT 1",
        )
        .bind(principals)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        if let Some(unknown) = unknown {
            return Err(MemberGroupError::UnknownPerson(unknown));
        }
        sqlx::query(
            "INSERT INTO org_group_members (group_id, principal_id, added_by, added_at)
             SELECT $1, p, $3, $4 FROM (SELECT DISTINCT unnest($2::text[]) AS p) people
             ON CONFLICT (group_id, principal_id)
             DO UPDATE SET added_by = EXCLUDED.added_by, added_at = EXCLUDED.added_at",
        )
        .bind(id)
        .bind(principals)
        .bind(added_by)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        insert_security_event(&mut *tx, event)
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)
    }

    async fn remove_group_member(
        &self,
        org: &str,
        id: &str,
        principal: &str,
        event: &SecurityEvent,
    ) -> Result<bool, MemberGroupError> {
        let mut tx = self.locked_group(org, id).await?;
        let removed =
            sqlx::query("DELETE FROM org_group_members WHERE group_id = $1 AND principal_id = $2")
                .bind(id)
                .bind(principal)
                .execute(&mut *tx)
                .await
                .map_err(store_err)?
                .rows_affected();
        if removed == 0 {
            return Ok(false);
        }
        record_removal(&mut tx, event).await.map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(true)
    }

    async fn group_uses(
        &self,
        org: &str,
    ) -> Result<HashMap<String, Vec<GroupUse>>, MemberGroupError> {
        uses(self.pool(), org).await
    }
}
