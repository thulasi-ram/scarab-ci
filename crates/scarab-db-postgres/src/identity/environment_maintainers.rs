//! [`EnvironmentMaintainerStore`] on Postgres (migration 0164), and the
//! deletes that end a grant with what it depended on: the person's role on
//! the Org, their account, the Environment's rules being the org's to edit.
//!
//! Locks are taken in one order: the Org's roles, the Helm chart's lock, the
//! Environment, its maintainers.

use async_trait::async_trait;
use serde_json::json;
use sqlx::Row;

use scarab_identity::security_event_kind::{
    ENVIRONMENT_MAINTAINER_MOVED, ENVIRONMENT_MAINTAINER_REVOKED, LEFT_ORG_PREFIX,
};
use scarab_identity::{IdentityError, SecurityEvent};
use scarab_project::{
    EnvironmentMaintainer, EnvironmentMaintainerStore, EnvironmentProtectionRules, MaintainerGrant,
    OrgEnvironment, OrgEnvironmentError,
};

use super::step_up::insert_security_event;
use crate::environment_governance::{lock_environment, stored_environment, write_baseline};
use crate::org_environments::{
    baseline_rules_from_row, org_environment_store_err as store_err, refuse_chart_environment,
};
use crate::{identity_err, PostgresDb};

type Tx<'t> = sqlx::Transaction<'t, sqlx::Postgres>;

/// The grants of people who hold a role on the Environment's Org itself.
const WITH_ORG_ROLE: &str = "environment_maintainers m
    JOIN org_environments e ON e.id = m.environment_id
    JOIN rbac_bindings b ON b.subject = m.principal_id AND b.org = e.org
                        AND b.project = '' AND b.role IS NOT NULL";

/// They have not left the Org since: a server from before 0164 leaves the
/// row behind. `$1` is [`LEFT_ORG_PREFIX`].
const NOT_LEFT: &str = "NOT EXISTS (SELECT 1 FROM org_security_events s
                     WHERE s.subject = m.principal_id AND s.org = e.org
                       AND starts_with(s.kind, $1) AND s.at >= m.granted_at)";

/// Why the server ended a grant, as its event's `reason`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum MaintainerEnd {
    OrgRoleRemoved,
    AccountsLinked,
    ChartTookOver,
}

impl MaintainerEnd {
    fn as_str(self) -> &'static str {
        match self {
            Self::OrgRoleRemoved => "org_role_removed",
            Self::AccountsLinked => "accounts_linked",
            Self::ChartTookOver => "chart_took_over",
        }
    }
}

/// Whose act ended a grant, and when.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EndedBy<'a> {
    pub subject: &'a str,
    pub caller: &'a str,
    pub at: i64,
    pub why: MaintainerEnd,
}

/// What an ended grant's event says of it: its columns in a `DELETE … USING
/// org_environments e … RETURNING`.
const ENDED: &str =
    "replace(gen_random_uuid()::text, '-', '') AS event_id, e.org, e.name, m.principal_id,
    (SELECT p.handle FROM principals p WHERE p.id = m.principal_id) AS handle";

/// One `environment_maintainer.revoked` for each of `rows` ([`ENDED`]).
async fn record_ended(
    tx: &mut Tx<'_>,
    rows: &[sqlx::postgres::PgRow],
    by: EndedBy<'_>,
) -> Result<(), sqlx::Error> {
    for r in rows {
        let detail = json!({
            "person": r.get::<Option<String>, _>("handle"),
            "person_id": r.get::<String, _>("principal_id"),
            "reason": by.why.as_str(),
        });
        record(tx, ENVIRONMENT_MAINTAINER_REVOKED, r, by, detail).await?;
    }
    Ok(())
}

/// The event `kind` about the grant `row` ([`ENDED`]).
async fn record(
    tx: &mut Tx<'_>,
    kind: &str,
    row: &sqlx::postgres::PgRow,
    by: EndedBy<'_>,
    detail: serde_json::Value,
) -> Result<(), sqlx::Error> {
    let event = SecurityEvent {
        seq: 0,
        id: row.get("event_id"),
        org: Some(row.get("org")),
        at: by.at,
        kind: kind.to_string(),
        subject: by.subject.to_string(),
        caller: by.caller.to_string(),
        op: None,
        target: Some(row.get("name")),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail,
    };
    insert_security_event(&mut **tx, &event).await?;
    Ok(())
}

/// End `principal`'s grants in `org` while they hold no role on it. Run
/// after a role ended, and before one is given: a grant an older server left
/// behind must not count again with the new role. The caller holds the
/// Org's role lock.
pub(super) async fn end_without_org_role(
    tx: &mut Tx<'_>,
    org: &str,
    principal: &str,
    by: EndedBy<'_>,
) -> Result<(), sqlx::Error> {
    let rows = sqlx::query(&format!(
        "DELETE FROM environment_maintainers m USING org_environments e
          WHERE e.id = m.environment_id AND e.org = $1 AND m.principal_id = $2
            AND NOT EXISTS (SELECT 1 FROM rbac_bindings b
                             WHERE b.subject = $2 AND b.org = $1
                               AND b.project = '' AND b.role IS NOT NULL)
         RETURNING {ENDED}"
    ))
    .bind(org)
    .bind(principal)
    .fetch_all(&mut **tx)
    .await?;
    record_ended(tx, &rows, by).await
}

/// End every grant on an Environment the Helm chart takes over or gives
/// back: a chart's Environment has no maintainers.
pub(crate) async fn end_on_environment(
    tx: &mut Tx<'_>,
    org: &str,
    environment: &str,
    by: EndedBy<'_>,
) -> Result<(), sqlx::Error> {
    let rows = sqlx::query(&format!(
        "DELETE FROM environment_maintainers m USING org_environments e
          WHERE e.id = m.environment_id AND e.org = $1 AND e.name = $2
         RETURNING {ENDED}"
    ))
    .bind(org)
    .bind(environment)
    .fetch_all(&mut **tx)
    .await?;
    record_ended(tx, &rows, by).await
}

/// The grants of two accounts that counted before a link folded one's roles
/// into the other's.
pub(super) struct CountedBeforeLink {
    /// The Orgs `from` had a role in, whose role locks the link holds.
    /// Elsewhere `into` keeps its grants untouched.
    orgs: Vec<String>,
    environments: Vec<String>,
    principals: Vec<String>,
}

/// Which grants of `from` and `into` count. Read before their role bindings
/// are folded, under the role locks of `orgs`, the Orgs `from` has one in.
pub(super) async fn counted_before_link(
    tx: &mut Tx<'_>,
    orgs: &[String],
    from: &str,
    into: &str,
) -> Result<CountedBeforeLink, sqlx::Error> {
    let rows: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT m.environment_id, m.principal_id FROM {WITH_ORG_ROLE}
          WHERE m.principal_id IN ($2, $3) AND {NOT_LEFT}"
    ))
    .bind(LEFT_ORG_PREFIX)
    .bind(from)
    .bind(into)
    .fetch_all(&mut **tx)
    .await?;
    let (environments, principals) = rows.into_iter().unzip();
    Ok(CountedBeforeLink {
        orgs: orgs.to_vec(),
        environments,
        principals,
    })
}

/// The grants of `from`, whom a link folded into `into`, become `into`'s
/// where they counted before and still count for `into`. `into` keeps its
/// own on the same terms. Every other grant of the two in those Orgs ends.
/// Each has its event.
///
/// Run after the approver lists are rewritten: that locks Environments, and
/// a maintainer's edit locks the Environment before the grant.
pub(super) async fn link_maintainers(
    tx: &mut Tx<'_>,
    from: &str,
    into: &str,
    counted: &CountedBeforeLink,
    by: EndedBy<'_>,
) -> Result<(), sqlx::Error> {
    // The insert below takes a key-share lock on each Environment, so take
    // them all before the grants'.
    sqlx::query(
        "SELECT 1 FROM org_environments e
          WHERE e.id IN (SELECT environment_id FROM environment_maintainers
                          WHERE principal_id IN ($1, $2))
          ORDER BY e.id FOR KEY SHARE",
    )
    .bind(from)
    .bind(into)
    .execute(&mut **tx)
    .await?;
    let idle = sqlx::query(&format!(
        "DELETE FROM environment_maintainers m USING org_environments e
          WHERE e.id = m.environment_id
            AND (m.principal_id = $1 OR (m.principal_id = $2 AND e.org = ANY($5)))
            AND NOT EXISTS (SELECT 1 FROM unnest($3::text[], $4::text[]) c(environment, principal)
                             WHERE c.environment = m.environment_id
                               AND c.principal = m.principal_id)
         RETURNING {ENDED}"
    ))
    .bind(from)
    .bind(into)
    .bind(&counted.environments)
    .bind(&counted.principals)
    .bind(&counted.orgs)
    .fetch_all(&mut **tx)
    .await?;
    record_ended(tx, &idle, by).await?;
    sqlx::query(
        "INSERT INTO environment_maintainers (environment_id, principal_id, granted_by, granted_at)
         SELECT environment_id, $2, granted_by, granted_at
           FROM environment_maintainers WHERE principal_id = $1
         ON CONFLICT (environment_id, principal_id)
         DO UPDATE SET granted_at = GREATEST(environment_maintainers.granted_at,
                                             EXCLUDED.granted_at)",
    )
    .bind(from)
    .bind(into)
    .execute(&mut **tx)
    .await?;
    let moved = sqlx::query(&format!(
        "DELETE FROM environment_maintainers m USING org_environments e
          WHERE e.id = m.environment_id AND m.principal_id = $1
         RETURNING {ENDED}"
    ))
    .bind(from)
    .fetch_all(&mut **tx)
    .await?;
    let into_handle: Option<String> =
        sqlx::query_scalar("SELECT handle FROM principals WHERE id = $1")
            .bind(into)
            .fetch_optional(&mut **tx)
            .await?;
    for r in &moved {
        let detail = json!({
            "person": into_handle,
            "person_id": into,
            "from": r.get::<Option<String>, _>("handle"),
            "from_id": r.get::<String, _>("principal_id"),
            "reason": by.why.as_str(),
        });
        record(tx, ENVIRONMENT_MAINTAINER_MOVED, r, by, detail).await?;
    }
    let ended = sqlx::query(&format!(
        "DELETE FROM environment_maintainers m USING org_environments e
          WHERE e.id = m.environment_id AND m.principal_id = $2 AND e.org = ANY($3)
            AND NOT ({NOT_LEFT}
                     AND EXISTS (SELECT 1 FROM rbac_bindings b
                                  WHERE b.subject = $2 AND b.org = e.org
                                    AND b.project = '' AND b.role IS NOT NULL))
         RETURNING {ENDED}"
    ))
    .bind(LEFT_ORG_PREFIX)
    .bind(into)
    .bind(&counted.orgs)
    .fetch_all(&mut **tx)
    .await?;
    record_ended(tx, &ended, by).await
}

impl PostgresDb {
    /// End each grant `principal`, who left `org`, has in it, with one event
    /// per Environment (`event` builds it from the name), in one
    /// transaction.
    pub async fn leave_org_maintainers_recorded(
        &self,
        org: &str,
        principal: &str,
        event: &(dyn Fn(&str) -> SecurityEvent + Send + Sync),
    ) -> Result<usize, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let left: Vec<String> = sqlx::query_scalar(
            "DELETE FROM environment_maintainers m USING org_environments e
              WHERE e.id = m.environment_id AND e.org = $1 AND m.principal_id = $2
             RETURNING e.name",
        )
        .bind(org)
        .bind(principal)
        .fetch_all(&mut *tx)
        .await
        .map_err(identity_err)?;
        for environment in &left {
            insert_security_event(&mut *tx, &event(environment))
                .await
                .map_err(identity_err)?;
        }
        tx.commit().await.map_err(identity_err)?;
        Ok(left.len())
    }
}

#[async_trait]
impl EnvironmentMaintainerStore for PostgresDb {
    async fn maintains(
        &self,
        org: &str,
        environment: &str,
        principal: &str,
    ) -> Result<bool, OrgEnvironmentError> {
        sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM {WITH_ORG_ROLE}
              WHERE e.org = $2 AND e.name = $3 AND m.principal_id = $4 AND {NOT_LEFT})"
        ))
        .bind(LEFT_ORG_PREFIX)
        .bind(org)
        .bind(environment)
        .bind(principal)
        .fetch_one(self.pool())
        .await
        .map_err(store_err)
    }

    async fn maintained_by(
        &self,
        principal: &str,
    ) -> Result<Vec<(String, String)>, OrgEnvironmentError> {
        sqlx::query_as(&format!(
            "SELECT e.org, e.name FROM {WITH_ORG_ROLE}
              WHERE m.principal_id = $1 ORDER BY e.org, e.name"
        ))
        .bind(principal)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)
    }

    async fn maintainers(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<EnvironmentMaintainer>, OrgEnvironmentError> {
        let rows = sqlx::query(&format!(
            "SELECT m.principal_id, m.granted_by, m.granted_at FROM {WITH_ORG_ROLE}
              WHERE e.org = $2 AND e.name = $3 AND {NOT_LEFT}
              ORDER BY m.granted_at, m.principal_id"
        ))
        .bind(LEFT_ORG_PREFIX)
        .bind(org)
        .bind(environment)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        Ok(rows
            .iter()
            .map(|r| EnvironmentMaintainer {
                principal: r.get("principal_id"),
                granted_by: r.get("granted_by"),
                granted_at: r.get("granted_at"),
            })
            .collect())
    }

    async fn grant_maintainer(
        &self,
        org: &str,
        environment: &str,
        maintainer: &EnvironmentMaintainer,
        event: &SecurityEvent,
    ) -> Result<MaintainerGrant, OrgEnvironmentError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        // Without it, a revoke of the role at the same moment misses the row.
        super::lock_org_roles(&mut tx, org)
            .await
            .map_err(|e| OrgEnvironmentError::Store(e.to_string()))?;
        refuse_chart_environment(&mut tx, org, environment).await?;
        lock_environment(&mut tx, org, environment).await?;
        let written = sqlx::query(
            "INSERT INTO environment_maintainers
                 (environment_id, principal_id, granted_by, granted_at)
             SELECT e.id, $3, $4, $5 FROM org_environments e
              WHERE e.org = $1 AND e.name = $2
                AND EXISTS (SELECT 1 FROM rbac_bindings b
                             WHERE b.subject = $3 AND b.org = $1
                               AND b.project = '' AND b.role IS NOT NULL)
             ON CONFLICT (environment_id, principal_id)
             DO UPDATE SET granted_by = EXCLUDED.granted_by, granted_at = EXCLUDED.granted_at",
        )
        .bind(org)
        .bind(environment)
        .bind(&maintainer.principal)
        .bind(&maintainer.granted_by)
        .bind(maintainer.granted_at)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?
        .rows_affected();
        if written == 0 {
            return Ok(MaintainerGrant::NoOrgRole);
        }
        insert_security_event(&mut *tx, event)
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(MaintainerGrant::Granted)
    }

    async fn revoke_maintainer(
        &self,
        org: &str,
        environment: &str,
        principal: &str,
        event: &SecurityEvent,
    ) -> Result<bool, OrgEnvironmentError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let ended = sqlx::query(
            "DELETE FROM environment_maintainers m USING org_environments e
              WHERE e.id = m.environment_id AND e.org = $1 AND e.name = $2
                AND m.principal_id = $3",
        )
        .bind(org)
        .bind(environment)
        .bind(principal)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?
        .rows_affected();
        if ended == 0 {
            return Ok(false);
        }
        insert_security_event(&mut *tx, event)
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(true)
    }

    async fn change_baseline_as_maintainer(
        &self,
        org: &str,
        environment: &str,
        maintainer: &str,
        rules: &EnvironmentProtectionRules,
        expected: &EnvironmentProtectionRules,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        refuse_chart_environment(&mut tx, org, environment).await?;
        let row = match lock_environment(&mut tx, org, environment).await {
            Ok(row) => row,
            Err(OrgEnvironmentError::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        };
        // Held until the end: a revoke waits for this edit, or this finds
        // no grant.
        let grant = sqlx::query(&format!(
            "SELECT 1 FROM {WITH_ORG_ROLE}
              WHERE e.org = $2 AND e.name = $3 AND m.principal_id = $4 AND {NOT_LEFT}
              FOR SHARE OF m"
        ))
        .bind(LEFT_ORG_PREFIX)
        .bind(org)
        .bind(environment)
        .bind(maintainer)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        if grant.is_none() {
            return Ok(None);
        }
        if &baseline_rules_from_row(&row, environment)? != expected {
            return Err(OrgEnvironmentError::changed_concurrently());
        }
        let row = write_baseline(&mut tx, org, environment, rules, maintainer, now_ms).await?;
        let stored = stored_environment(&mut tx, &row, org, environment).await?;
        insert_security_event(&mut *tx, event)
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(Some(stored))
    }
}
