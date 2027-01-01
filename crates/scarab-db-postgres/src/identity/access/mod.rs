//! Ending a person's access to the whole install, and giving it back
//! (ADR-0111 §3, migration 0190).
//!
//! A removal marks the Principal and deletes or revokes everything they sign
//! in or act with, in one transaction. Whatever makes a credential or gives a
//! role takes a share lock on the Principal first ([`super::refuse_removed`]), so it
//! either commits before the removal, which then finds it, or sees the mark
//! and is refused. The lookups of a session and of a token read the mark too:
//! a server from before it writes without that lock.
//!
//! Locks are taken in one order everywhere: the orgs' role locks, the
//! Principals by id, then everything else.

/// Who has access to what, for an access review.
pub(crate) mod review;

use std::collections::BTreeMap;
use std::time::Duration;

use sqlx::{PgConnection, Postgres, Row, Transaction};

use scarab_identity::{IdentityError, LoginKind, SecurityEvent, SignInRecord};

use super::{lock_org_roles, sign_ins};
use crate::security_events::insert_security_event;
use crate::{identity_err, PostgresDb};

/// The Principal `$1` and every one folded into it, as `names(id, handle)`.
const NAMES: &str = "WITH RECURSIVE folded(id) AS (
         SELECT $1::text
         UNION
         SELECT p.id FROM principals p JOIN folded f ON p.merged_into = f.id
     )
     SELECT id, handle FROM principals WHERE id IN (SELECT id FROM folded)";

/// What ended in one org.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OrgAccessEnded {
    pub roles: u64,
    pub tokens: u64,
}

/// What a removal, or a restore, took from a person.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessEnded {
    pub sessions: u64,
    /// API tokens, those of connected apps included.
    pub tokens: u64,
    pub connected_apps: u64,
    pub roles: u64,
    pub all_orgs_role: Option<String>,
    pub passkeys: u64,
    /// By org, those where a role or a token ended.
    pub orgs: BTreeMap<String, OrgAccessEnded>,
}

impl AccessEnded {
    fn nothing(&self) -> bool {
        *self == Self::default()
    }

    /// The counts, as a security event's detail holds them.
    pub fn detail(&self) -> serde_json::Value {
        serde_json::json!({
            "sessions": self.sessions,
            "tokens": self.tokens,
            "connected_apps": self.connected_apps,
            "roles": self.roles,
            "all_orgs_role": self.all_orgs_role,
            "passkeys": self.passkeys,
        })
    }
}

/// What a removal did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessRemoval {
    pub ended: AccessEnded,
    /// When the person was removed: earlier than this call, if it was asked
    /// again.
    pub since: i64,
}

/// Who changes a person's access, when, and how it is recorded.
pub struct AccessChange<'a> {
    pub principal: &'a str,
    /// The Principal who asked, or the server's own name.
    pub by: &'a str,
    pub at: i64,
    /// The install-wide event of what ended.
    pub event: &'a (dyn Fn(&AccessEnded) -> SecurityEvent + Send + Sync),
}

/// The event of what ended in one org, for its own log.
pub type OrgEvent<'a> = &'a (dyn Fn(&str, OrgAccessEnded) -> SecurityEvent + Send + Sync);

/// A place that names a person, whatever their access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedIn {
    /// The Principal it names, by id.
    pub principal: String,
    pub org: String,
    pub place: Place,
    /// The Environment's, group's or service account's name.
    pub name: String,
    /// The Project whose overlay it is, for an approver.
    pub project: Option<String>,
    /// The person is the only one it names.
    pub only_one: bool,
    /// The removal left it on purpose, and the org's log says so.
    pub kept: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Approver,
    GroupMember,
    Maintainer,
    /// A service account that names them as the person to ask.
    Contact,
}

impl Place {
    pub fn as_str(self) -> &'static str {
        match self {
            Place::Approver => "approver",
            Place::GroupMember => "group_member",
            Place::Maintainer => "maintainer",
            Place::Contact => "service_account_contact",
        }
    }

    fn parse(stored: &str) -> Self {
        [Place::Approver, Place::GroupMember, Place::Maintainer]
            .into_iter()
            .find(|p| p.as_str() == stored)
            .unwrap_or(Place::Contact)
    }
}

/// A person whose access was removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedPerson {
    pub id: String,
    pub removed_at: i64,
    pub removed_by: String,
}

/// What a person has now, for the page that asks whether to remove it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessHeld {
    pub sessions: i64,
    pub tokens: i64,
    pub connected_apps: i64,
    pub passkeys: i64,
    pub all_orgs_role: Option<String>,
    /// `(org, repository, role)`; no repository for a role in the org.
    pub roles: Vec<(String, Option<String>, String)>,
    /// Orgs whose only Owner they are.
    pub only_owner_of: Vec<String>,
}

impl PostgresDb {
    /// Mark `change.principal`, and every Principal folded into them, as
    /// removed and end everything they sign in or act with. An approval may
    /// name a folded one by its own id. `org_event` is appended for each org where something ended.
    /// Asked again, it ends what came since, if anything did, and the first
    /// mark stays.
    pub async fn remove_access(
        &self,
        change: &AccessChange<'_>,
        org_event: OrgEvent<'_>,
    ) -> Result<AccessRemoval, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let Person { ids, names } =
            lock_person(&mut tx, change.principal, self.person_lock_wait).await?;
        let newly = sqlx::query(
            "UPDATE principals SET removed_at = $2, removed_by = $3
              WHERE id = ANY($1) AND removed_at IS NULL",
        )
        .bind(&ids)
        .bind(change.at)
        .bind(change.by)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?
        .rows_affected()
            > 0;
        let since: Option<i64> =
            sqlx::query_scalar("SELECT removed_at FROM principals WHERE id = $1")
                .bind(change.principal)
                .fetch_optional(&mut *tx)
                .await
                .map_err(identity_err)?
                .flatten();
        let ended = end_everything(&mut tx, &names, change).await?;
        if newly || !ended.nothing() {
            insert_security_event(&mut *tx, &(change.event)(&ended))
                .await
                .map_err(identity_err)?;
        }
        for (org, counts) in &ended.orgs {
            insert_security_event(&mut *tx, &org_event(org, *counts))
                .await
                .map_err(identity_err)?;
        }
        tx.commit().await.map_err(identity_err)?;
        Ok(AccessRemoval {
            ended,
            since: since.unwrap_or(change.at),
        })
    }

    /// Let `change.principal` sign in again, holding nothing: what an older
    /// server wrote for them meanwhile goes in the same transaction. `None`
    /// when they were not removed.
    pub async fn restore_access(
        &self,
        change: &AccessChange<'_>,
    ) -> Result<Option<AccessEnded>, IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let Person { ids, names } =
            lock_person(&mut tx, change.principal, self.person_lock_wait).await?;
        let restored = sqlx::query(
            "UPDATE principals SET removed_at = NULL, removed_by = NULL
              WHERE id = ANY($1) AND removed_at IS NOT NULL",
        )
        .bind(&ids)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?
        .rows_affected();
        if restored == 0 {
            return Ok(None);
        }
        let ended = end_everything(&mut tx, &names, change).await?;
        insert_security_event(&mut *tx, &(change.event)(&ended))
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(Some(ended))
    }

    /// Everyone whose access is removed, the latest first, each once: not the
    /// Principals folded into them.
    pub async fn removed_people(&self) -> Result<Vec<RemovedPerson>, IdentityError> {
        let rows = sqlx::query(
            "SELECT id, removed_at, COALESCE(removed_by, '') AS removed_by FROM principals
              WHERE removed_at IS NOT NULL AND merged_into IS NULL
              ORDER BY removed_at DESC, id",
        )
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| RemovedPerson {
                id: r.get("id"),
                removed_at: r.get("removed_at"),
                removed_by: r.get("removed_by"),
            })
            .collect())
    }

    /// Every list of every org that names one of `principals`, by id or by
    /// handle, and the service accounts they answer for.
    pub async fn named_in(&self, principals: &[String]) -> Result<Vec<NamedIn>, IdentityError> {
        if principals.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "WITH people AS (
                 SELECT id, handle, removed_at FROM principals WHERE id = ANY($1)
             ), lists AS (
                 SELECT org, name AS environment, NULL::text AS project, approvers
                   FROM org_environments
                 UNION ALL
                 SELECT org, environment, project, approvers FROM environment_project_overlays
             )
             SELECT DISTINCT p.id, l.org, 'approver' AS place, l.environment AS name, l.project,
                    cardinality(l.approvers) = 1 AS only_one,
                    EXISTS (SELECT 1 FROM org_security_events v
                             WHERE v.subject = p.id AND v.org = l.org AND v.kind = $2
                               AND v.target = l.environment AND v.at >= p.removed_at
                               AND v.detail->>'project' IS NOT DISTINCT FROM l.project) AS kept
               FROM people p JOIN lists l ON p.id = ANY(l.approvers) OR p.handle = ANY(l.approvers)
             UNION ALL
             SELECT p.id, g.org, 'group_member', g.name, NULL,
                    (SELECT count(*) FROM org_group_members o WHERE o.group_id = g.id) = 1, FALSE
               FROM people p JOIN org_group_members m ON m.principal_id = p.id
                             JOIN org_groups g ON g.id = m.group_id
             UNION ALL
             SELECT p.id, e.org, 'maintainer', e.name, NULL, FALSE, FALSE
               FROM people p JOIN environment_maintainers m ON m.principal_id = p.id
                             JOIN org_environments e ON e.id = m.environment_id
             UNION ALL
             SELECT p.id, s.org, 'service_account_contact', s.name, NULL, FALSE, TRUE
               FROM people p JOIN service_accounts s ON s.contact = p.id
              WHERE s.deleted_at IS NULL
             ORDER BY 2, 3, 4, 5",
        )
        .bind(principals)
        .bind(scarab_identity::security_event_kind::LEFT_ORG_APPROVER_KEPT)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| NamedIn {
                principal: r.get("id"),
                org: r.get("org"),
                place: Place::parse(r.get("place")),
                name: r.get("name"),
                project: r.get("project"),
                only_one: r.get("only_one"),
                kept: r.get("kept"),
            })
            .collect())
    }

    /// What `principal` holds at `now_ms`.
    pub async fn access_held(
        &self,
        principal: &str,
        now_ms: i64,
    ) -> Result<AccessHeld, IdentityError> {
        let mut conn = self.pool().acquire().await.map_err(identity_err)?;
        let Person { names, .. } = person_of(&mut conn, principal).await?;
        let counts = sqlx::query(
            "SELECT (SELECT count(*) FROM sessions
                      WHERE principal->>'subject' = ANY($1) AND expires_at > $3) AS sessions,
                    (SELECT count(*) FROM api_tokens
                      WHERE owner_subject = ANY($1) AND revoked_at IS NULL AND expires_at > $3
                        AND oauth_grant_id IS NULL) AS tokens,
                    (SELECT count(*) FROM oauth_grants
                      WHERE principal_subject = ANY($1) AND revoked_at IS NULL
                        AND expires_at > $3) AS connected_apps,
                    (SELECT count(*) FROM passkeys WHERE principal_id = ANY($1)) AS passkeys,
                    (SELECT role FROM all_orgs_roles WHERE principal_id = $2) AS all_orgs_role",
        )
        .bind(&names)
        .bind(principal)
        .bind(now_ms)
        .fetch_one(&mut *conn)
        .await
        .map_err(identity_err)?;
        let roles: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT org, project, role FROM rbac_bindings
              WHERE subject = ANY($1) AND role IS NOT NULL ORDER BY org, project",
        )
        .bind(&names)
        .fetch_all(&mut *conn)
        .await
        .map_err(identity_err)?;
        let only_owner_of: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT b.org FROM rbac_bindings b
              WHERE b.subject = ANY($1) AND b.project = '' AND b.role = 'owner'
                AND NOT EXISTS (SELECT 1 FROM rbac_bindings o
                                 WHERE o.org = b.org AND o.project = '' AND o.role = 'owner'
                                   AND NOT (o.subject = ANY($1)))
              ORDER BY b.org",
        )
        .bind(&names)
        .fetch_all(&mut *conn)
        .await
        .map_err(identity_err)?;
        Ok(AccessHeld {
            sessions: counts.get("sessions"),
            tokens: counts.get("tokens"),
            connected_apps: counts.get("connected_apps"),
            passkeys: counts.get("passkeys"),
            all_orgs_role: counts.get("all_orgs_role"),
            roles: roles
                .into_iter()
                .map(|(org, project, role)| (org, Some(project).filter(|p| !p.is_empty()), role))
                .collect(),
            only_owner_of,
        })
    }

    /// Whether the log holds an event like `event` (its kind, org, target,
    /// person and Project) from `since` on.
    pub async fn recorded_since(
        &self,
        event: &SecurityEvent,
        since: i64,
    ) -> Result<bool, IdentityError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM org_security_events
              WHERE subject = $1 AND org IS NOT DISTINCT FROM $2 AND kind = $3
                AND target IS NOT DISTINCT FROM $4
                AND detail->>'project' IS NOT DISTINCT FROM $5 AND at >= $6)",
        )
        .bind(&event.subject)
        .bind(&event.org)
        .bind(&event.kind)
        .bind(&event.target)
        .bind(event.detail.get("project").and_then(|p| p.as_str()))
        .bind(since)
        .fetch_one(self.pool())
        .await
        .map_err(identity_err)
    }
}

/// A Principal and those folded into it.
struct Person {
    ids: Vec<String>,
    /// The ids, and the handles: rows from before ids name a person by handle.
    names: Vec<String>,
}

async fn person_of(conn: &mut PgConnection, principal: &str) -> Result<Person, IdentityError> {
    let people: Vec<(String, String)> = sqlx::query_as(NAMES)
        .bind(principal)
        .fetch_all(conn)
        .await
        .map_err(identity_err)?;
    let (ids, handles): (Vec<String>, Vec<String>) = people.into_iter().unzip();
    let names = ids.iter().cloned().chain(handles).collect();
    Ok(Person { ids, names })
}

/// Hold `principal` against every mint, grant, import, link and sign-in, and
/// answer who they are. The orgs' locks come first, as in a role change.
async fn lock_person(
    tx: &mut Transaction<'_, Postgres>,
    principal: &str,
    wait: Duration,
) -> Result<Person, IdentityError> {
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(format!("{}ms", wait.as_millis()))
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    let Person { ids, names } = person_of(&mut *tx, principal).await?;
    let orgs: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT org FROM rbac_bindings WHERE subject = ANY($1) ORDER BY org",
    )
    .bind(&names)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    for org in &orgs {
        lock_org_roles(tx, org).await?;
    }
    sqlx::query("SELECT 1 FROM principals WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(&ids)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    // Read again: a link that folded an account in held the row until now.
    person_of(&mut *tx, principal).await
}

/// Delete or revoke everything `names` sign in or act with. A role that was
/// revoked stays recorded as revoked, so an import never gives it back.
async fn end_everything(
    tx: &mut Transaction<'_, Postgres>,
    names: &[String],
    change: &AccessChange<'_>,
) -> Result<AccessEnded, IdentityError> {
    let mut ended = AccessEnded {
        sessions: end_sessions(tx, names, change).await?,
        ..AccessEnded::default()
    };
    // The grants before their tokens, as a refresh and a revoke lock them.
    sqlx::query("DELETE FROM oauth_authorization_codes WHERE principal_subject = ANY($1)")
        .bind(names)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    let grants: Vec<String> = sqlx::query_scalar(
        "UPDATE oauth_grants SET revoked_at = $2, revoked_reason = 'access removed'
          WHERE principal_subject = ANY($1) AND revoked_at IS NULL RETURNING id",
    )
    .bind(names)
    .bind(change.at)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    ended.connected_apps = grants.len() as u64;
    let tokens: Vec<(String, bool)> = sqlx::query_as(
        "UPDATE api_tokens SET revoked_at = $2
          WHERE revoked_at IS NULL AND (owner_subject = ANY($1) OR oauth_grant_id = ANY($3))
          RETURNING scope_org, expires_at > $2",
    )
    .bind(names)
    .bind(change.at)
    .bind(&grants)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    // One that had expired ended then, not now.
    for (org, _) in tokens.into_iter().filter(|(_, live)| *live) {
        ended.tokens += 1;
        ended.orgs.entry(org).or_default().tokens += 1;
    }
    ended.all_orgs_role = sqlx::query_scalar(
        "DELETE FROM all_orgs_roles WHERE principal_id = ANY($1) RETURNING role",
    )
    .bind(names)
    .fetch_optional(&mut **tx)
    .await
    .map_err(identity_err)?;
    let roles: Vec<String> = sqlx::query_scalar(
        "DELETE FROM rbac_bindings WHERE subject = ANY($1) AND role IS NOT NULL RETURNING org",
    )
    .bind(names)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    for org in roles {
        ended.roles += 1;
        ended.orgs.entry(org).or_default().roles += 1;
    }
    ended.passkeys = sqlx::query("DELETE FROM passkeys WHERE principal_id = ANY($1)")
        .bind(names)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?
        .rows_affected();
    sqlx::query(
        "DELETE FROM step_up_confirmations
          WHERE principal_id = ANY($1)
            AND (kind = 'window' OR (kind = 'action' AND consumed_at IS NULL))",
    )
    .bind(names)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    Ok(ended)
}

/// Delete every session of `names`, with a record for each that was live.
async fn end_sessions(
    tx: &mut Transaction<'_, Postgres>,
    names: &[String],
    change: &AccessChange<'_>,
) -> Result<u64, IdentityError> {
    // In one order, as ending sessions locks them.
    let held = sqlx::query(
        "SELECT id, principal->>'subject' AS principal_id, login_kind, expires_at FROM sessions
          WHERE principal->>'subject' = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(names)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    let ids: Vec<String> = held.iter().map(|row| row.get("id")).collect();
    sqlx::query("DELETE FROM sessions WHERE id = ANY($1)")
        .bind(&ids)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    let mut ended = 0;
    for row in &held {
        if row.get::<i64, _>("expires_at") <= change.at {
            continue;
        }
        let login_kind = LoginKind::from_stored(&row.get::<String, _>("login_kind"));
        let (id, who): (String, String) = (row.get("id"), row.get("principal_id"));
        let record = SignInRecord::ended(&id, &who, login_kind, change.by, change.at);
        sign_ins::append(tx, &record).await.map_err(identity_err)?;
        ended += 1;
    }
    Ok(ended)
}
