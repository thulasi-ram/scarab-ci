//! The `scarab_identity` ports. This file holds the identity stores: login
//! sessions, role bindings, Principals and their identities, and issued API
//! tokens. The rest are its submodules.

/// The roles people hold on all orgs (ADR-0111).
mod all_orgs;
/// Deletes the sessions and the API tokens that ended, and old mint keys.
mod ended;
/// `EnvironmentMaintainerStore` (ADR-0103): who may change an Environment's
/// protection rules, and what ends it.
pub(crate) mod environment_maintainers;
/// `ForgeGroupStore` (ADR-0098 §4): forge teams and the copies of their
/// members.
mod forge_groups;
/// `ForkRunApprovalStore`: each org's Fork Run approval setting.
mod fork_run_approval;
/// `LeakCheckLimitsStore`: each org's limits on leak checks.
mod leak_checks;
/// `MemberGroupStore` (ADR-0098): the groups an org's admins manage.
mod member_groups;
/// `OAuthStore` (ADR-0086 §7): the OAuth authorization server's records.
pub(crate) mod oauth;
/// `DelegatedCallStore` (ADR-0086 §3, §4): PluginApi's handles and its
/// journal of delegated calls.
mod plugin_delegated_calls;
/// `PluginEndpointAddressStore` (ADR-0102): the readable addresses of Plugin
/// endpoints.
mod plugin_endpoint_addresses;
/// `PluginFrameSessionStore`: the sessions a browser shows a Plugin's UI
/// page in a frame with.
mod plugin_frame_sessions;
/// `ServiceAccountStore` (ADR-0110).
mod service_accounts;
/// Whether signing in gives Reader on every org (ADR-0111).
mod sign_in_reads;
/// `SignInLog`, and the writes that start and end a session with its row in
/// it.
mod sign_ins;
/// Step-up confirmation (ADR-0073): `PasskeyStore`, `ChallengeStore` and
/// `StepUpStore`.
pub(crate) mod step_up;

use crate::security_events::{insert_security_event, record_change};
use crate::{identity_err, role_from_str, role_str, scope_cols, PostgresDb};
use async_trait::async_trait;
use environment_maintainers::{EndedBy, MaintainerEnd};
use scarab_identity::PrincipalKind;
use sqlx::Row;

// ---------------------------------------------------------------------------
// SessionStore (ADR-0049 C1): server-side login sessions in Postgres.
//
// Keyed by `session_id_hash(id)`, never the id; `csrf` holds the CSRF token's
// hash (migration 0064, git-bug 51d6bcb). A row read from the table rides no
// session.
// ---------------------------------------------------------------------------

/// The `principal` column of a `sessions` row.
fn stored_principal(
    row: &sqlx::postgres::PgRow,
) -> Result<scarab_identity::Principal, scarab_identity::IdentityError> {
    serde_json::from_value(row.get::<serde_json::Value, _>("principal"))
        .map_err(|e| scarab_identity::IdentityError::Issuance(e.to_string()))
}

#[async_trait]
impl scarab_identity::SessionStore for PostgresDb {
    async fn put(
        &self,
        session: &scarab_identity::Session,
        provider: Option<&str>,
    ) -> Result<(), scarab_identity::IdentityError> {
        sign_ins::start_session(self.pool(), session, provider).await
    }

    async fn get(
        &self,
        id: &str,
    ) -> Result<Option<scarab_identity::Session>, scarab_identity::IdentityError> {
        let row = sqlx::query(
            "SELECT principal, csrf, expires_at, created_at, login_kind FROM sessions WHERE id = $1",
        )
        .bind(scarab_identity::session_id_hash(id))
        .fetch_optional(self.pool())
        .await
        .map_err(|e| scarab_identity::IdentityError::Issuance(e.to_string()))?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(scarab_identity::Session {
            id: id.to_string(),
            principal: stored_principal(&row)?,
            csrf_hash: row.get::<String, _>("csrf"),
            expires_at: row.get::<i64, _>("expires_at"),
            created_at: row.get::<i64, _>("created_at"),
            login_kind: scarab_identity::LoginKind::from_stored(
                &row.get::<String, _>("login_kind"),
            ),
        }))
    }

    async fn binding_by_id_hash(
        &self,
        id_hash: &str,
    ) -> Result<Option<scarab_identity::SessionBinding>, scarab_identity::IdentityError> {
        let row = sqlx::query("SELECT principal, expires_at FROM sessions WHERE id = $1")
            .bind(id_hash)
            .fetch_optional(self.pool())
            .await
            .map_err(|e| scarab_identity::IdentityError::Issuance(e.to_string()))?;
        let Some(row) = row else { return Ok(None) };
        Ok(Some(scarab_identity::SessionBinding {
            principal: stored_principal(&row)?,
            expires_at: row.get::<i64, _>("expires_at"),
        }))
    }

    async fn delete(&self, id: &str, now_ms: i64) -> Result<(), scarab_identity::IdentityError> {
        sign_ins::end_session(self.pool(), id, now_ms).await
    }

    async fn end_sessions(
        &self,
        end: &scarab_identity::EndSessions,
        now_ms: i64,
    ) -> Result<u64, scarab_identity::IdentityError> {
        sign_ins::end_sessions(self.pool(), end, now_ms).await
    }

    async fn delete_expired_sessions(
        &self,
        now_ms: i64,
        limit: u32,
    ) -> Result<u64, scarab_identity::IdentityError> {
        ended::delete_expired_sessions(self.pool(), now_ms, limit).await
    }
}

// ---------------------------------------------------------------------------
// RbacStore (ADR-0049 C2): role bindings in Postgres. project='' encodes an
// org-scoped binding; role NULL is a native revoke tombstone.
// ---------------------------------------------------------------------------

/// Holds the transaction's lock on `org`'s native role changes until it
/// ends, so whether a change leaves the Org an Owner is decided on rows no
/// other change is writing. An advisory lock, because a first grant is a new
/// row that no row lock covers. Imports do not take it: they write only
/// `import` rows, which never hold Owner.
async fn lock_org_roles(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
) -> Result<(), scarab_identity::IdentityError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("scarab org roles\n{org}"))
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    Ok(())
}

/// The highest roles `subject` holds in `scope`: given in the scope, its
/// Project's name ignoring ASCII case (flow audit 0.14.0 M7; migration 0129
/// keeps one row per spelling), or in the enclosing Org, whose role inherits
/// down (ADR-0049); and live, which adds the one on all orgs (ADR-0111). A
/// tombstone (role NULL) grants nothing.
async fn bound_roles<'e, E>(
    exec: E,
    subject: &str,
    scope: &scarab_identity::Scope,
) -> Result<scarab_identity::ChangersRoles, scarab_identity::IdentityError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let (org, project) = scope_cols(scope);
    let known = all_orgs::KNOWN_ORGS;
    let roles: Vec<(String, bool)> = sqlx::query_as(&format!(
        "SELECT role, TRUE FROM rbac_bindings
         WHERE subject = $1 AND org = $2
           AND (lower(project COLLATE \"C\") = lower($3 COLLATE \"C\") OR project = '')
           AND role IS NOT NULL
         UNION ALL
         SELECT role, FALSE FROM all_orgs_roles
         WHERE principal_id = $1 AND EXISTS (SELECT 1 FROM {known} AND o.name = $2)"
    ))
    .bind(subject)
    .bind(org)
    .bind(project)
    .fetch_all(exec)
    .await
    .map_err(identity_err)?;
    let highest = |given_only: bool| {
        roles
            .iter()
            .filter(|(_, given)| *given || !given_only)
            .filter_map(|(role, _)| role_from_str(role))
            .max()
    };
    Ok(scarab_identity::ChangersRoles {
        live: highest(false),
        given: highest(true),
    })
}

/// Whether someone other than `subject` is an Owner of `org`. A Principal
/// that nobody has signed in as and that has no account to sign in with (a
/// placeholder migration 0093 made for a binding that named nobody) is not
/// one: it cannot administer the Org.
async fn has_another_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    subject: &str,
) -> Result<bool, scarab_identity::IdentityError> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM rbac_bindings b
             WHERE b.org = $1 AND b.project = '' AND b.role = $3 AND b.subject <> $2
               AND NOT EXISTS (
                   SELECT 1 FROM principals p
                   WHERE p.id = b.subject AND p.claimed_at IS NULL
                     AND NOT EXISTS (SELECT 1 FROM principal_identities i
                                     WHERE i.principal_id = p.id)))",
    )
    .bind(org)
    .bind(subject)
    .bind(role_str(scarab_identity::Role::Owner))
    .fetch_one(&mut **tx)
    .await
    .map_err(identity_err)
}

/// Write `subject`'s native row at `scope`, over whatever is there; `None`
/// is the revoke tombstone.
async fn write_native_role(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    subject: &str,
    scope: &scarab_identity::Scope,
    role: Option<scarab_identity::Role>,
) -> Result<(), scarab_identity::IdentityError> {
    let (org, project) = scope_cols(scope);
    sqlx::query(
        "INSERT INTO rbac_bindings (subject, org, project, role, origin)
         VALUES ($1, $2, $3, $4, 'native')
         ON CONFLICT (subject, org, (lower(project COLLATE \"C\")))
         DO UPDATE SET role = EXCLUDED.role, origin = 'native',
                       project = EXCLUDED.project",
    )
    .bind(subject)
    .bind(org)
    .bind(project)
    .bind(role.map(role_str))
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    Ok(())
}

/// End the grants on Environments that the one `change` is about holds
/// without a role on the Org itself.
async fn end_maintainers_without_role(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    change: &scarab_identity::RoleChange,
) -> Result<(), scarab_identity::IdentityError> {
    let scarab_identity::Scope::Org(org) = &change.scope else {
        return Ok(());
    };
    let by = EndedBy {
        subject: &change.by.subject,
        caller: &change.by.caller,
        at: change.at,
        why: MaintainerEnd::OrgRoleRemoved,
    };
    environment_maintainers::end_without_org_role(tx, org, &change.subject, by)
        .await
        .map_err(identity_err)
}

impl PostgresDb {
    /// The operator grant's writes (`scarab-server admin grant`), in ONE
    /// transaction: append `event` to the OrgSecurityEventLog, record the Org,
    /// and write `binding` as a native binding. Either all three land or none
    /// does, so the log never shows a grant that was not made.
    ///
    /// `only_if_absent`: write the binding only when no row exists for its
    /// subject and scope (a revoked row counts); when one appeared since the
    /// caller looked, nothing is written and this returns `Ok(false)`.
    pub async fn operator_grant(
        &self,
        event: &scarab_identity::SecurityEvent,
        binding: &scarab_identity::Binding,
        only_if_absent: bool,
    ) -> Result<bool, scarab_identity::IdentityError> {
        let (org, project) = match &binding.scope {
            scarab_identity::Scope::Org(org) => (org.as_str(), ""),
            scarab_identity::Scope::Project { org, name } => (org.as_str(), name.as_str()),
        };
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        // It takes turns with the changes people make to the Org's roles.
        lock_org_roles(&mut tx, org).await?;
        insert_security_event(&mut *tx, event)
            .await
            .map_err(identity_err)?;
        // A grant an older server left behind when it ended the last role
        // must not count again with this one.
        let by = EndedBy {
            subject: &event.subject,
            caller: &event.caller,
            at: event.at,
            why: MaintainerEnd::OrgRoleRemoved,
        };
        environment_maintainers::end_without_org_role(&mut tx, org, &binding.subject, by)
            .await
            .map_err(identity_err)?;
        sqlx::query("INSERT INTO orgs (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
            .bind(org)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        // One row per (subject, org, Project name ignoring ASCII case):
        // migration 0129's key.
        let conflict = if only_if_absent {
            "ON CONFLICT (subject, org, (lower(project COLLATE \"C\"))) DO NOTHING"
        } else {
            "ON CONFLICT (subject, org, (lower(project COLLATE \"C\")))
             DO UPDATE SET role = EXCLUDED.role, origin = 'native', project = EXCLUDED.project"
        };
        let written = sqlx::query(&format!(
            "INSERT INTO rbac_bindings (subject, org, project, role, origin)
             VALUES ($1, $2, $3, $4, 'native')
             {conflict}"
        ))
        .bind(&binding.subject)
        .bind(org)
        .bind(project)
        .bind(role_str(binding.role))
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?
        .rows_affected();
        if written == 0 {
            // Dropping the transaction rolls the event back too.
            return Ok(false);
        }
        tx.commit().await.map_err(identity_err)?;
        Ok(true)
    }
}

#[async_trait]
impl scarab_identity::RbacStore for PostgresDb {
    async fn change_role(
        &self,
        change: &scarab_identity::RoleChange,
    ) -> Result<scarab_identity::RoleChangeOutcome, scarab_identity::IdentityError> {
        let (org, project) = scope_cols(&change.scope);
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        lock_org_roles(&mut tx, org).await?;
        // Statements of their own after the lock, so they see what the change
        // before it committed.
        let changers = bound_roles(&mut *tx, &change.by.subject, &change.scope).await?;
        let current: Option<Option<String>> = sqlx::query_scalar(
            "SELECT role FROM rbac_bindings
             WHERE subject = $1 AND org = $2
               AND lower(project COLLATE \"C\") = lower($3 COLLATE \"C\")",
        )
        .bind(&change.subject)
        .bind(org)
        .bind(project)
        .fetch_optional(&mut *tx)
        .await
        .map_err(identity_err)?;
        let current = current.flatten().as_deref().and_then(role_from_str);
        let another_owner = has_another_owner(&mut tx, org, &change.subject).await?;
        let outcome = change.decide(changers, current, another_owner);
        if outcome == scarab_identity::RoleChangeOutcome::Changed {
            // Before a role is given too: an older server that ended the last
            // role left the grants behind.
            end_maintainers_without_role(&mut tx, change).await?;
            write_native_role(&mut tx, &change.subject, &change.scope, change.to).await?;
            end_maintainers_without_role(&mut tx, change).await?;
            tx.commit().await.map_err(identity_err)?;
        }
        Ok(outcome)
    }

    async fn role_of(
        &self,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Result<Option<scarab_identity::Role>, scarab_identity::IdentityError> {
        Ok(bound_roles(self.pool(), subject, scope).await?.live)
    }

    async fn given_role_of(
        &self,
        subject: &str,
        scope: &scarab_identity::Scope,
    ) -> Result<Option<scarab_identity::Role>, scarab_identity::IdentityError> {
        Ok(bound_roles(self.pool(), subject, scope).await?.given)
    }

    async fn all_orgs_roles(
        &self,
    ) -> Result<Vec<scarab_identity::AllOrgsRole>, scarab_identity::IdentityError> {
        all_orgs::all(self).await
    }

    async fn all_orgs_role_of(
        &self,
        subject: &str,
    ) -> Result<Option<scarab_identity::Role>, scarab_identity::IdentityError> {
        all_orgs::of(self, subject).await
    }

    async fn grant_all_orgs_role(
        &self,
        grant: &scarab_identity::AllOrgsRole,
    ) -> Result<bool, scarab_identity::IdentityError> {
        all_orgs::grant(self, grant).await
    }

    async fn revoke_all_orgs_role(
        &self,
        subject: &str,
    ) -> Result<bool, scarab_identity::IdentityError> {
        all_orgs::revoke(self, subject).await
    }

    async fn max_role(
        &self,
        subject: &str,
    ) -> Result<Option<scarab_identity::Role>, scarab_identity::IdentityError> {
        // Every scope, tombstones excluded. The max is taken here, on the
        // typed role, not in SQL: the column is text and its order is not
        // the role order. An unreadable role grants nothing.
        // The one on all orgs counts also before there is an org: the guard
        // asks by this whether the caller can pass at all.
        let rows = sqlx::query(
            "SELECT role FROM rbac_bindings WHERE subject = $1 AND role IS NOT NULL
             UNION ALL
             SELECT role FROM all_orgs_roles WHERE principal_id = $1",
        )
        .bind(subject)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| role_from_str(&r.get::<String, _>("role")))
            .max())
    }

    async fn bindings(
        &self,
        org: &str,
    ) -> Result<
        Vec<(scarab_identity::Binding, scarab_identity::BindingOrigin)>,
        scarab_identity::IdentityError,
    > {
        let rows = sqlx::query(
            "SELECT subject, project, role, origin FROM rbac_bindings
             WHERE org = $1 AND role IS NOT NULL
             ORDER BY subject, project",
        )
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let role = role_from_str(&r.get::<String, _>("role"))?;
                let project = r.get::<String, _>("project");
                let scope = if project.is_empty() {
                    scarab_identity::Scope::Org(org.to_string())
                } else {
                    scarab_identity::Scope::Project {
                        org: org.to_string(),
                        name: project,
                    }
                };
                let origin = match r.get::<String, _>("origin").as_str() {
                    "import" => scarab_identity::BindingOrigin::Import,
                    _ => scarab_identity::BindingOrigin::Native,
                };
                Some((
                    scarab_identity::Binding {
                        subject: r.get::<String, _>("subject"),
                        scope,
                        role,
                    },
                    origin,
                ))
            })
            .collect())
    }

    async fn orgs_of(&self, subject: &str) -> Result<Vec<String>, scarab_identity::IdentityError> {
        // Tombstones (role NULL) are no membership.
        let known = all_orgs::KNOWN_ORGS;
        sqlx::query_scalar(&format!(
            "SELECT org FROM rbac_bindings WHERE subject = $1 AND role IS NOT NULL
             UNION
             SELECT o.name FROM {known}
                AND EXISTS (SELECT 1 FROM all_orgs_roles WHERE principal_id = $1)
             ORDER BY 1"
        ))
        .bind(subject)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)
    }

    async fn bindings_of(
        &self,
        subject: &str,
    ) -> Result<Vec<scarab_identity::Binding>, scarab_identity::IdentityError> {
        // The primary key leads with `subject`. Tombstones (role NULL) grant
        // nothing.
        let known = all_orgs::KNOWN_ORGS;
        let rows = sqlx::query(&format!(
            "SELECT org, project, role FROM rbac_bindings
             WHERE subject = $1 AND role IS NOT NULL
             UNION ALL
             SELECT o.name, '', (SELECT role FROM all_orgs_roles WHERE principal_id = $1)
             FROM {known}
                AND EXISTS (SELECT 1 FROM all_orgs_roles WHERE principal_id = $1)
             ORDER BY 1, 2"
        ))
        .bind(subject)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let role = role_from_str(&r.get::<String, _>("role"))?;
                let org = r.get::<String, _>("org");
                let project = r.get::<String, _>("project");
                let scope = if project.is_empty() {
                    scarab_identity::Scope::Org(org)
                } else {
                    scarab_identity::Scope::Project { org, name: project }
                };
                Some(scarab_identity::Binding {
                    subject: subject.to_string(),
                    scope,
                    role,
                })
            })
            .collect())
    }

    async fn import_seeds(
        &self,
        scope: &scarab_identity::Scope,
        via: &str,
        seeds: &[(String, scarab_identity::Role)],
        prune: bool,
    ) -> Result<u64, scarab_identity::IdentityError> {
        let (org, project) = scope_cols(scope);
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        for (subject, role) in seeds {
            // `origin = 'import'` guard: a native grant or tombstone is never
            // touched.
            sqlx::query(
                "INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via)
                 VALUES ($1, $2, $3, $4, 'import', $5)
                 ON CONFLICT (subject, org, (lower(project COLLATE \"C\")))
                 DO UPDATE SET role = EXCLUDED.role, imported_via = EXCLUDED.imported_via,
                               project = EXCLUDED.project
                 WHERE rbac_bindings.origin = 'import'",
            )
            .bind(subject)
            .bind(org)
            .bind(project)
            .bind(role_str(*role))
            .bind(via)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        }
        let mut pruned = 0;
        if prune {
            let keep: Vec<&str> = seeds.iter().map(|(s, _)| s.as_str()).collect();
            pruned = sqlx::query(
                "DELETE FROM rbac_bindings
                 WHERE org = $1 AND lower(project COLLATE \"C\") = lower($2 COLLATE \"C\")
                   AND origin = 'import'
                   AND (imported_via = $3 OR imported_via IS NULL)
                   AND NOT (subject = ANY($4))",
            )
            .bind(org)
            .bind(project)
            .bind(via)
            .bind(&keep)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?
            .rows_affected();
        }
        tx.commit().await.map_err(identity_err)?;
        Ok(pruned)
    }

    async fn drop_org_imports(
        &self,
        subject: &str,
        org: &str,
    ) -> Result<Vec<scarab_identity::Binding>, scarab_identity::IdentityError> {
        let rows = sqlx::query(
            "DELETE FROM rbac_bindings
             WHERE subject = $1 AND org = $2 AND origin = 'import' AND role IS NOT NULL
             RETURNING project, role",
        )
        .bind(subject)
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let role = role_from_str(&r.get::<String, _>("role"))?;
                let project = r.get::<String, _>("project");
                let scope = if project.is_empty() {
                    scarab_identity::Scope::Org(org.to_string())
                } else {
                    scarab_identity::Scope::Project {
                        org: org.to_string(),
                        name: project,
                    }
                };
                Some(scarab_identity::Binding {
                    subject: subject.to_string(),
                    scope,
                    role,
                })
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// ApiTokenStore (ADR-0049 amendment): issued API tokens in Postgres. The row
// holds the SHA-256 of the plaintext and never the plaintext; project=''
// encodes an org-scoped token, exactly as it does for a binding.
// ---------------------------------------------------------------------------

fn api_token_from_row(r: &sqlx::postgres::PgRow) -> Option<scarab_identity::ApiToken> {
    let project = r.get::<String, _>("scope_project");
    let org = r.get::<String, _>("scope_org");
    let scope = if project.is_empty() {
        scarab_identity::Scope::Org(org)
    } else {
        scarab_identity::Scope::Project { org, name: project }
    };
    Some(scarab_identity::ApiToken {
        id: r.get::<String, _>("id"),
        name: r.get::<String, _>("name"),
        owner_subject: r.get::<String, _>("owner_subject"),
        scope,
        // An unreadable role fails CLOSED: the row is dropped rather than
        // defaulted, so a future role this binary does not know cannot be
        // silently downgraded into one it does.
        role: role_from_str(&r.get::<String, _>("role"))?,
        expires_at: r.get::<i64, _>("expires_at"),
        created_by: r.get::<String, _>("created_by"),
        created_at: r.get::<i64, _>("created_at"),
        last_used_at: r.get::<Option<i64>, _>("last_used_at"),
        // BIGINT, never negative: it only ever grows by `touch`'s `uses`.
        use_count: u64::try_from(r.get::<i64, _>("use_count")).unwrap_or(0),
        revoked_at: r.get::<Option<i64>, _>("revoked_at"),
        // An unknown kind fails CLOSED like an unknown role: the row is
        // dropped, so the token authenticates nothing.
        kind: scarab_identity::PrincipalTokenKind::parse(&r.get::<String, _>("kind"))?,
        operations: r.get::<Option<Vec<String>>, _>("operations"),
        audience: r.get::<Option<String>, _>("audience"),
        oauth_client: r.get::<Option<String>, _>("oauth_client"),
    })
}

/// How many `~N` suffixes a mint will try before giving up. A real deployment
/// needs a handful; this bound only stops a pathological loop.
const MAX_PRINCIPAL_SUFFIX: u32 = 10_000;

/// The columns [`principal_from_row`] reads.
const PRINCIPAL_COLS: &str = "id, handle, display_name, created_at, claimed_at, merged_into, kind";

fn principal_from_row(r: &sqlx::postgres::PgRow) -> scarab_identity::PrincipalRecord {
    scarab_identity::PrincipalRecord {
        id: r.get("id"),
        handle: r.get("handle"),
        display_name: r.get("display_name"),
        created_at: r.get("created_at"),
        claimed_at: r.get("claimed_at"),
        merged_into: r.get("merged_into"),
        kind: PrincipalKind::parse(&r.get::<String, _>("kind")),
    }
}

/// The `caller` of the security events an account link writes.
const IDENTITY_LINK_CALLER: &str = "server:identity_link";

/// Fold Principal `from` into `into` inside `tx` (ADR-0069 §6). Everything
/// that NAMES `from` and would otherwise strand its authority moves:
///
/// - **bindings**, scope by scope: `into`'s own native row (grant or revoke)
///   stays; else `from`'s native row moves, tombstones included; between two
///   import rows the higher role wins. Native always beats import, whatever
///   the rank — a deliberate native downgrade is never undone by a merge.
///   Refused when that would leave an Org whose only Owner is `from` none;
/// - **the role on all orgs** (ADR-0111): the higher of the two;
/// - **approver entries** in every environment of every org;
/// - **API tokens** (`owner_subject`), so they stay capped by `into`'s roles;
/// - **passkeys** of `from` are deleted, not moved (ADR-0079 §3): a passkey
///   is registered for one Principal. Their ids are returned so the caller
///   can record each removal;
/// - **sessions** of `from` are deleted;
/// - **forge org memberships** of `from` move, the later `seen_at` kept;
/// - `from` itself is marked `merged_into` and kept, so its id is never minted
///   again. History (event `by`, `approved_by`) is not rewritten.
async fn merge_principal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    from: &str,
    into: &str,
    now_ms: i64,
) -> Result<Vec<String>, scarab_identity::IdentityError> {
    // The locks a role change takes, before any row's, in one order.
    let orgs: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT org FROM rbac_bindings WHERE subject = $1 ORDER BY org",
    )
    .bind(from)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    for org in &orgs {
        lock_org_roles(tx, org).await?;
    }
    let maintained = environment_maintainers::counted_before_link(tx, &orgs, from, into)
        .await
        .map_err(identity_err)?;
    let rows = sqlx::query(
        "SELECT org, project, role, origin, imported_via FROM rbac_bindings
         WHERE subject = $1 FOR UPDATE",
    )
    .bind(from)
    .fetch_all(&mut **tx)
    .await
    .map_err(identity_err)?;
    for r in rows {
        let org: String = r.get("org");
        let project: String = r.get("project");
        let role: Option<String> = r.get("role");
        let origin: String = r.get("origin");
        let via: Option<String> = r.get("imported_via");
        let theirs = sqlx::query(
            "SELECT role, origin FROM rbac_bindings
             WHERE subject = $1 AND org = $2
               AND lower(project COLLATE \"C\") = lower($3 COLLATE \"C\")
             FOR UPDATE",
        )
        .bind(into)
        .bind(&org)
        .bind(&project)
        .fetch_optional(&mut **tx)
        .await
        .map_err(identity_err)?;
        let owner = |r: &Option<String>| {
            r.as_deref().and_then(role_from_str) == Some(scarab_identity::Role::Owner)
        };
        let theirs_owns = theirs
            .as_ref()
            .is_some_and(|t| owner(&t.get::<Option<String>, _>("role")));
        let keep_from = match theirs {
            None => true,
            Some(t) => {
                let t_origin: String = t.get("origin");
                let t_role: Option<String> = t.get("role");
                if t_origin == "native" {
                    false
                } else if origin == "native" {
                    true
                } else {
                    // Two import rows: the higher role wins.
                    let rank = |r: &Option<String>| r.as_deref().and_then(role_from_str);
                    rank(&role) > rank(&t_role)
                }
            }
        };
        // `from`'s Owner role ends with it when `into` keeps its own row.
        if project.is_empty()
            && owner(&role)
            && !keep_from
            && !theirs_owns
            && !has_another_owner(tx, &org, from).await?
        {
            return Err(scarab_identity::IdentityError::Conflict(format!(
                "linking would leave `{org}` without an owner: the account you are linking is \
                 its only owner, and your own role there, granted or revoked in Scarab, is the \
                 one a link keeps. Make this account, or someone else, an owner of `{org}` first"
            )));
        }
        if keep_from {
            sqlx::query(
                "DELETE FROM rbac_bindings WHERE subject = $1 AND org = $2
                   AND lower(project COLLATE \"C\") = lower($3 COLLATE \"C\")",
            )
            .bind(into)
            .bind(&org)
            .bind(&project)
            .execute(&mut **tx)
            .await
            .map_err(identity_err)?;
            sqlx::query(
                "INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via)
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(into)
            .bind(&org)
            .bind(&project)
            .bind(&role)
            .bind(&origin)
            .bind(&via)
            .execute(&mut **tx)
            .await
            .map_err(identity_err)?;
        }
        sqlx::query("DELETE FROM rbac_bindings WHERE subject = $1 AND org = $2 AND project = $3")
            .bind(from)
            .bind(&org)
            .bind(&project)
            .execute(&mut **tx)
            .await
            .map_err(identity_err)?;
    }

    all_orgs::merge(tx, from, into).await?;

    // Approver lists name Principals by exact id (ADR-0069 §3), so a folded id
    // is rewritten wherever admission reads approvers — the org Environment
    // baselines and the Project overlays (ADR-0071 §1, §3) — order kept, the
    // survivor not listed twice.
    // First the record of who the Helm chart's approvers are.
    crate::chart_items::merge_recorded_approvers(tx, from, into)
        .await
        .map_err(identity_err)?;
    for table in ["org_environments", "environment_project_overlays"] {
        sqlx::query(&format!(
            "UPDATE {table} SET approvers = (
                 SELECT COALESCE(array_agg(a ORDER BY first_seen), '{{}}')
                 FROM (SELECT a, min(i) AS first_seen
                       FROM unnest(array_replace(approvers, $1, $2)) WITH ORDINALITY u(a, i)
                       GROUP BY a) folded)
             WHERE $1 = ANY(approvers)"
        ))
        .bind(from)
        .bind(into)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    }
    let by = EndedBy {
        subject: into,
        caller: IDENTITY_LINK_CALLER,
        at: now_ms,
        why: MaintainerEnd::AccountsLinked,
    };
    environment_maintainers::link_maintainers(tx, from, into, &maintained, by)
        .await
        .map_err(identity_err)?;
    // A passkey is registered for one Principal and never moves (ADR-0079
    // §3): `from`'s are deleted with it. The ids are the rows this DELETE
    // removed, so a passkey enrolled for `from` while the link ran is
    // either removed and counted, or left on a Principal nobody signs in as.
    let mut removed_passkeys: Vec<String> =
        sqlx::query_scalar("DELETE FROM passkeys WHERE principal_id = $1 RETURNING id")
            .bind(from)
            .fetch_all(&mut **tx)
            .await
            .map_err(identity_err)?;
    removed_passkeys.sort();
    sqlx::query("UPDATE api_tokens SET owner_subject = $2 WHERE owner_subject = $1")
        .bind(from)
        .bind(into)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    sqlx::query("DELETE FROM sessions WHERE principal->>'subject' = $1")
        .bind(from)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    // The forge org memberships `from`'s sign-ins recorded move with its
    // identities (git-bug 205c39b), so a person with no role stays on the
    // org's Members list. A row `into` holds already keeps the later time.
    sqlx::query(
        "INSERT INTO forge_org_memberships (org, principal_id, provider, seen_at)
         SELECT org, $2, provider, seen_at FROM forge_org_memberships WHERE principal_id = $1
         ON CONFLICT (org, principal_id, provider)
         DO UPDATE SET seen_at = GREATEST(forge_org_memberships.seen_at, EXCLUDED.seen_at)",
    )
    .bind(from)
    .bind(into)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    sqlx::query("DELETE FROM forge_org_memberships WHERE principal_id = $1")
        .bind(from)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    // The orgs `from` opened move with it, so the person stays on each
    // org's list of people who signed in and hold no role. A row `into`
    // holds already keeps the earlier first visit and the later last one.
    sqlx::query(
        "INSERT INTO org_visits (org, principal_id, first_seen_at, last_seen_at)
         SELECT org, $2, first_seen_at, last_seen_at FROM org_visits WHERE principal_id = $1
         ON CONFLICT (org, principal_id)
         DO UPDATE SET first_seen_at = LEAST(org_visits.first_seen_at, EXCLUDED.first_seen_at),
                       last_seen_at = GREATEST(org_visits.last_seen_at, EXCLUDED.last_seen_at)",
    )
    .bind(from)
    .bind(into)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    member_groups::merge_group_members(tx, from, into).await?;
    sqlx::query("DELETE FROM org_visits WHERE principal_id = $1")
        .bind(from)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    sqlx::query("UPDATE principals SET merged_into = $2 WHERE id = $1 OR merged_into = $1")
        .bind(from)
        .bind(into)
        .execute(&mut **tx)
        .await
        .map_err(identity_err)?;
    Ok(removed_passkeys)
}

impl PostgresDb {
    /// How many signed-in Principals hold identities on `link_only`
    /// providers and on no other: people who signed in before those
    /// providers became link-only and cannot sign in again. The boot line
    /// reports them; their sessions and tokens are untouched.
    pub async fn principals_holding_only(
        &self,
        link_only: &[&str],
    ) -> Result<i64, scarab_identity::IdentityError> {
        if link_only.is_empty() {
            return Ok(0);
        }
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM principals p
             WHERE p.merged_into IS NULL AND p.claimed_at IS NOT NULL
               AND EXISTS (SELECT 1 FROM principal_identities i WHERE i.principal_id = p.id)
               AND NOT EXISTS (
                   SELECT 1 FROM principal_identities i
                   WHERE i.principal_id = p.id AND NOT (i.provider = ANY($1))
               )",
        )
        .bind(link_only)
        .fetch_one(self.pool())
        .await
        .map_err(identity_err)
    }
}

impl PostgresDb {
    /// The identity's Principal, or a freshly minted one (a new random id)
    /// under the first free `~N` of `base_handle`, compared ignoring case
    /// (ADR-0069 §2, ADR-0080 §1). `claim` = a sign-in: refresh the contact
    /// details and stamp `claimed_at`. Otherwise an import: refresh the
    /// handle only, and mint unclaimed.
    async fn pin_or_mint(
        &self,
        identity: &scarab_identity::ProviderIdentity,
        base_handle: &str,
        placeholder: scarab_identity::Placeholder,
        now_ms: i64,
        claim: bool,
    ) -> Result<scarab_identity::PrincipalRecord, scarab_identity::IdentityError> {
        // Two passes at most: if a racing sign-in pins the same identity
        // between our lookup and our insert, our mint rolls back and the
        // second lookup finds theirs. Converging on ONE Principal is the point.
        for _ in 0..2 {
            let pinned: Option<String> = sqlx::query_scalar(
                "SELECT principal_id FROM principal_identities
                 WHERE provider = $1 AND external_id = $2",
            )
            .bind(&identity.provider)
            .bind(&identity.external_id)
            .fetch_optional(self.pool())
            .await
            .map_err(identity_err)?;
            if let Some(id) = pinned {
                if !claim {
                    sqlx::query(
                        "UPDATE principal_identities SET handle = $3
                         WHERE provider = $1 AND external_id = $2",
                    )
                    .bind(&identity.provider)
                    .bind(&identity.external_id)
                    .bind(&identity.handle)
                    .execute(self.pool())
                    .await
                    .map_err(identity_err)?;
                } else {
                    sqlx::query(
                        "UPDATE principal_identities
                         SET handle = $3, email = $4, email_verified = $5, last_login_at = $6
                         WHERE provider = $1 AND external_id = $2",
                    )
                    .bind(&identity.provider)
                    .bind(&identity.external_id)
                    .bind(&identity.handle)
                    .bind(&identity.email)
                    .bind(identity.email_verified)
                    .bind(now_ms)
                    .execute(self.pool())
                    .await
                    .map_err(identity_err)?;
                    sqlx::query(
                        "UPDATE principals
                         SET display_name = COALESCE($2, display_name),
                             claimed_at = COALESCE(claimed_at, $3)
                         WHERE id = $1",
                    )
                    .bind(&id)
                    .bind(&identity.display_name)
                    .bind(now_ms)
                    .execute(self.pool())
                    .await
                    .map_err(identity_err)?;
                }
                return self.principal_required(&id).await;
            }

            let mut tx = self.pool().begin().await.map_err(identity_err)?;
            // A legacy placeholder (migration 0093) whose handle is exactly
            // this one: adopted, never minted around, so a pre-0052 grant
            // reaches the person the pre-0052 server would have given it to.
            let mut minted: Option<String> = None;
            if placeholder == scarab_identity::Placeholder::AdoptExact {
                minted = sqlx::query_scalar(
                    "UPDATE principals
                     SET legacy_placeholder = FALSE,
                         display_name = COALESCE($2, display_name),
                         claimed_at = $3
                     WHERE id = (SELECT id FROM principals
                                 WHERE handle = $1 AND legacy_placeholder
                                   AND claimed_at IS NULL AND merged_into IS NULL
                                 FOR UPDATE)
                     RETURNING id",
                )
                .bind(base_handle)
                .bind(&identity.display_name)
                .bind(claim.then_some(now_ms))
                .fetch_optional(&mut *tx)
                .await
                .map_err(identity_err)?;
            }
            // Never seen: mint. The unique indexes (the handle, and the
            // handle ignoring case) are the existence check — insert and, on
            // conflict, take the next suffix. No check-then-act.
            if minted.is_none() {
                for n in 1..=MAX_PRINCIPAL_SUFFIX {
                    let handle = scarab_identity::handle_candidate(base_handle, n);
                    let id: Option<String> = sqlx::query_scalar(
                        "INSERT INTO principals (handle, display_name, created_at, claimed_at)
                         VALUES ($1, $2, $3, $4)
                         ON CONFLICT DO NOTHING
                         RETURNING id",
                    )
                    .bind(&handle)
                    .bind(&identity.display_name)
                    .bind(now_ms)
                    .bind(claim.then_some(now_ms))
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(identity_err)?;
                    if id.is_some() {
                        minted = id;
                        break;
                    }
                }
            }
            let id = minted.ok_or_else(|| {
                scarab_identity::IdentityError::Issuance(format!(
                    "no free principal handle for `{base_handle}`"
                ))
            })?;
            let pinned_now = sqlx::query(
                "INSERT INTO principal_identities
                     (provider, external_id, principal_id, handle, email, email_verified,
                      linked_at, last_login_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (provider, external_id) DO NOTHING",
            )
            .bind(&identity.provider)
            .bind(&identity.external_id)
            .bind(&id)
            .bind(&identity.handle)
            .bind(&identity.email)
            .bind(identity.email_verified)
            .bind(now_ms)
            .bind(claim.then_some(now_ms))
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?
            .rows_affected();
            if pinned_now == 1 {
                tx.commit().await.map_err(identity_err)?;
                return self.principal_required(&id).await;
            }
            // Lost the race: drop our unseen mint and resolve theirs.
            tx.rollback().await.map_err(identity_err)?;
        }
        Err(scarab_identity::IdentityError::Issuance(format!(
            "identity {}:{} could not be pinned",
            identity.provider, identity.external_id
        )))
    }

    async fn principal_required(
        &self,
        id: &str,
    ) -> Result<scarab_identity::PrincipalRecord, scarab_identity::IdentityError> {
        scarab_identity::IdentityStore::principal(self, id)
            .await?
            .ok_or_else(|| {
                scarab_identity::IdentityError::Issuance(format!("principal `{id}` vanished"))
            })
    }

    /// The handle of Principal `id`, or `id` itself when it names nobody.
    async fn handle_of(&self, tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, id: &str) -> String {
        sqlx::query_scalar::<_, String>("SELECT handle FROM principals WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| id.to_string())
    }

    /// The handles that equal another ignoring case (ADR-0080 §6), grouped:
    /// each inner list is one group, oldest first. Logged at boot so an
    /// operator can see them; nothing merges them automatically.
    pub async fn case_duplicate_handles(
        &self,
    ) -> Result<Vec<Vec<String>>, scarab_identity::IdentityError> {
        let rows = sqlx::query(
            "SELECT array_agg(handle ORDER BY created_at, handle) AS handles
             FROM principals
             GROUP BY lower(handle)
             HAVING count(*) > 1
             ORDER BY lower(handle)",
        )
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| r.get::<Vec<String>, _>("handles"))
            .collect())
    }
}

#[async_trait]
impl scarab_identity::IdentityStore for PostgresDb {
    async fn pinned(
        &self,
        provider: &str,
        external_id: &str,
    ) -> Result<Option<String>, scarab_identity::IdentityError> {
        sqlx::query_scalar(
            "SELECT principal_id FROM principal_identities
             WHERE provider = $1 AND external_id = $2",
        )
        .bind(provider)
        .bind(external_id)
        .fetch_optional(self.pool())
        .await
        .map_err(identity_err)
    }

    async fn sign_in(
        &self,
        identity: &scarab_identity::ProviderIdentity,
        base_handle: &str,
        placeholder: scarab_identity::Placeholder,
        now_ms: i64,
    ) -> Result<scarab_identity::PrincipalRecord, scarab_identity::IdentityError> {
        self.pin_or_mint(identity, base_handle, placeholder, now_ms, true)
            .await
    }

    async fn pin(
        &self,
        identity: &scarab_identity::ProviderIdentity,
        base_handle: &str,
        placeholder: scarab_identity::Placeholder,
        now_ms: i64,
    ) -> Result<scarab_identity::PrincipalRecord, scarab_identity::IdentityError> {
        self.pin_or_mint(identity, base_handle, placeholder, now_ms, false)
            .await
    }

    async fn link(
        &self,
        principal: &str,
        identity: &scarab_identity::ProviderIdentity,
        now_ms: i64,
        folded: &scarab_identity::FoldedPasskey,
    ) -> Result<scarab_identity::LinkOutcome, scarab_identity::IdentityError> {
        let conflict = |m: String| scarab_identity::IdentityError::Conflict(m);
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        // Lock the identity row (if any) so a racing sign-in or link of the
        // same account serializes behind this decision.
        let holder: Option<String> = sqlx::query_scalar(
            "SELECT principal_id FROM principal_identities
             WHERE provider = $1 AND external_id = $2 FOR UPDATE",
        )
        .bind(&identity.provider)
        .bind(&identity.external_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(identity_err)?;
        if holder.as_deref() == Some(principal) {
            return Ok(scarab_identity::LinkOutcome::AlreadyLinked);
        }
        // Nobody signs in as a service account (ADR-0110 §2), so none asks
        // for this; an identity on one would let somebody.
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM principals WHERE id = $1")
            .bind(principal)
            .fetch_optional(&mut *tx)
            .await
            .map_err(identity_err)?;
        if kind.is_some_and(|k| PrincipalKind::parse(&k) != PrincipalKind::Person) {
            return Err(conflict(
                "a service account has no sign-in account, so none can be linked to it".into(),
            ));
        }
        let mine: Option<String> = sqlx::query_scalar(
            "SELECT handle FROM principal_identities WHERE principal_id = $1 AND provider = $2",
        )
        .bind(principal)
        .bind(&identity.provider)
        .fetch_optional(&mut *tx)
        .await
        .map_err(identity_err)?;
        if let Some(handle) = mine {
            return Err(conflict(format!(
                "you already have a {} account linked (`{handle}`) — unlink it first",
                identity.provider
            )));
        }
        let outcome = match holder {
            None => {
                sqlx::query(
                    "INSERT INTO principal_identities
                         (provider, external_id, principal_id, handle, email, email_verified,
                          linked_at, last_login_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $7)",
                )
                .bind(&identity.provider)
                .bind(&identity.external_id)
                .bind(principal)
                .bind(&identity.handle)
                .bind(&identity.email)
                .bind(identity.email_verified)
                .bind(now_ms)
                .execute(&mut *tx)
                .await
                .map_err(identity_err)?;
                scarab_identity::LinkOutcome::Attached
            }
            Some(from) => {
                let held: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM principal_identities WHERE principal_id = $1",
                )
                .bind(&from)
                .fetch_one(&mut *tx)
                .await
                .map_err(identity_err)?;
                let from_handle = self.handle_of(&mut tx, &from).await;
                if held > 1 {
                    return Err(conflict(format!(
                        "that {} account belongs to `{from_handle}`, which also signs in \
                         another way — proving this one account does not prove you are \
                         `{from_handle}`, so merging the two needs an admin",
                        identity.provider
                    )));
                }
                // ADR-0079 §2: folding in a Principal that holds any passkey
                // (a flagged one too) needs an assertion from one of them.
                // A row lock does not hold back an INSERT, so a passkey
                // enrolled for `from` after this read is caught below, where
                // the merge's DELETE sees it.
                let held_passkeys: Vec<String> = sqlx::query_scalar(
                    "SELECT id FROM passkeys WHERE principal_id = $1 FOR UPDATE",
                )
                .bind(&from)
                .fetch_all(&mut *tx)
                .await
                .map_err(identity_err)?;
                let proven = match folded {
                    scarab_identity::FoldedPasskey::Proven(id) => held_passkeys.contains(id),
                    scarab_identity::FoldedPasskey::Unproven => false,
                };
                if !held_passkeys.is_empty() && !proven {
                    tx.rollback().await.map_err(identity_err)?;
                    return Ok(scarab_identity::LinkOutcome::NeedsFoldedPasskey {
                        from,
                        from_handle,
                    });
                }
                let removed_passkeys = merge_principal(&mut tx, &from, principal, now_ms).await?;
                // The DELETE removed a passkey the check did not see (enrolled
                // in between): the decision above was made without it, so
                // nothing changes (git-bug 1a81c63).
                if removed_passkeys
                    .iter()
                    .any(|id| !held_passkeys.contains(id))
                {
                    tx.rollback().await.map_err(identity_err)?;
                    return Ok(scarab_identity::LinkOutcome::NeedsFoldedPasskey {
                        from,
                        from_handle,
                    });
                }
                sqlx::query(
                    "UPDATE principal_identities
                     SET principal_id = $3, handle = $4, email = $5, email_verified = $6,
                         last_login_at = $7
                     WHERE provider = $1 AND external_id = $2",
                )
                .bind(&identity.provider)
                .bind(&identity.external_id)
                .bind(principal)
                .bind(&identity.handle)
                .bind(&identity.email)
                .bind(identity.email_verified)
                .bind(now_ms)
                .execute(&mut *tx)
                .await
                .map_err(identity_err)?;
                scarab_identity::LinkOutcome::Merged {
                    from,
                    from_handle,
                    removed_passkeys,
                }
            }
        };
        tx.commit().await.map_err(identity_err)?;
        Ok(outcome)
    }

    async fn unlink(
        &self,
        principal: &str,
        provider: &str,
        keep_one_of: &[&str],
    ) -> Result<(), scarab_identity::IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        // Locked, so two unlinks racing cannot each leave the other's
        // identity as the one kept.
        let providers: Vec<String> = sqlx::query_scalar(
            "SELECT provider FROM principal_identities WHERE principal_id = $1 FOR UPDATE",
        )
        .bind(principal)
        .fetch_all(&mut *tx)
        .await
        .map_err(identity_err)?;
        if let Some(why) = scarab_identity::unlink_refusal(&providers, provider, keep_one_of) {
            return Err(scarab_identity::IdentityError::Conflict(why));
        }
        // The roles imported through the account go with it, in this
        // transaction: a refused unlink (above) keeps them, and a committed
        // one cannot leave them behind. A row may be keyed by the handle
        // (written before ADR-0080); LeftOrg deletes both too.
        sqlx::query(
            "DELETE FROM rbac_bindings
             WHERE (subject = $1 OR subject = (SELECT handle FROM principals WHERE id = $1))
               AND origin = 'import' AND imported_via = $2",
        )
        .bind(principal)
        .bind(provider)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        sqlx::query("DELETE FROM principal_identities WHERE principal_id = $1 AND provider = $2")
            .bind(principal)
            .bind(provider)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        // What that account's sign-ins reported goes with it.
        sqlx::query("DELETE FROM forge_org_memberships WHERE principal_id = $1 AND provider = $2")
            .bind(principal)
            .bind(provider)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(())
    }

    async fn aliases_of(
        &self,
        id: &str,
    ) -> Result<Vec<scarab_identity::PrincipalRecord>, scarab_identity::IdentityError> {
        let rows = sqlx::query(&format!(
            "WITH RECURSIVE folded(id) AS (
                 SELECT id FROM principals WHERE merged_into = $1
                 UNION
                 SELECT p.id FROM principals p JOIN folded f ON p.merged_into = f.id
             )
             SELECT {PRINCIPAL_COLS} FROM principals WHERE id IN (SELECT id FROM folded)
             ORDER BY handle"
        ))
        .bind(id)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows.iter().map(principal_from_row).collect())
    }

    async fn principal(
        &self,
        id: &str,
    ) -> Result<Option<scarab_identity::PrincipalRecord>, scarab_identity::IdentityError> {
        let row = sqlx::query(&format!(
            "SELECT {PRINCIPAL_COLS} FROM principals WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(row.as_ref().map(principal_from_row))
    }

    async fn by_handle(
        &self,
        handle: &str,
    ) -> Result<Vec<scarab_identity::PrincipalRecord>, scarab_identity::IdentityError> {
        let exact = sqlx::query(&format!(
            "SELECT {PRINCIPAL_COLS} FROM principals WHERE handle = $1"
        ))
        .bind(handle)
        .fetch_optional(self.pool())
        .await
        .map_err(identity_err)?;
        if let Some(r) = exact {
            return Ok(vec![principal_from_row(&r)]);
        }
        let rows = sqlx::query(&format!(
            "SELECT {PRINCIPAL_COLS} FROM principals WHERE lower(handle) = lower($1)
             ORDER BY handle"
        ))
        .bind(handle)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows.iter().map(principal_from_row).collect())
    }

    async fn lookup_many(
        &self,
        refs: &[String],
    ) -> Result<Vec<scarab_identity::PrincipalRecord>, scarab_identity::IdentityError> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(&format!(
            "SELECT {PRINCIPAL_COLS} FROM principals WHERE id = ANY($1) OR handle = ANY($1)"
        ))
        .bind(refs)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows.iter().map(principal_from_row).collect())
    }

    async fn identities_of(
        &self,
        id: &str,
    ) -> Result<Vec<scarab_identity::ProviderIdentity>, scarab_identity::IdentityError> {
        Ok(self
            .identities_of_many(&[id.to_string()])
            .await?
            .remove(id)
            .unwrap_or_default())
    }

    async fn identities_of_many(
        &self,
        ids: &[String],
    ) -> Result<
        std::collections::HashMap<String, Vec<scarab_identity::ProviderIdentity>>,
        scarab_identity::IdentityError,
    > {
        let mut out: std::collections::HashMap<String, Vec<scarab_identity::ProviderIdentity>> =
            std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let rows = sqlx::query(
            "SELECT i.principal_id, i.provider, i.external_id, i.handle, i.email,
                    i.email_verified, p.display_name
             FROM principal_identities i JOIN principals p ON p.id = i.principal_id
             WHERE i.principal_id = ANY($1)
             ORDER BY i.principal_id, i.provider",
        )
        .bind(ids)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        for r in rows {
            out.entry(r.get("principal_id"))
                .or_default()
                .push(scarab_identity::ProviderIdentity {
                    provider: r.get("provider"),
                    external_id: r.get("external_id"),
                    handle: r.get("handle"),
                    email: r.get("email"),
                    email_verified: r.get("email_verified"),
                    display_name: r.get("display_name"),
                });
        }
        Ok(out)
    }

    async fn search(
        &self,
        query: &str,
        among: &[String],
        limit: usize,
    ) -> Result<Vec<scarab_identity::PrincipalMatch>, scarab_identity::IdentityError> {
        if among.is_empty() {
            return Ok(Vec::new());
        }
        let q = scarab_identity::like_literal(query);
        let rows = sqlx::query(
            "SELECT p.id, p.handle, p.display_name, p.claimed_at FROM principals p
             WHERE p.merged_into IS NULL
               AND p.kind = 'person'
               AND p.id = ANY($3)
               AND (p.handle ILIKE $1 || '%'
                    OR p.display_name ILIKE '%' || $1 || '%'
                    OR EXISTS (SELECT 1 FROM principal_identities i
                               WHERE i.principal_id = p.id AND i.handle ILIKE $1 || '%'))
             ORDER BY p.handle
             LIMIT $2",
        )
        .bind(&q)
        .bind(limit as i64)
        .bind(among)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        let ids: Vec<String> = rows.iter().map(|r| r.get("id")).collect();
        let mut linked = self.identities_of_many(&ids).await?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let id: String = r.get("id");
                scarab_identity::PrincipalMatch {
                    identities: linked.remove(&id).unwrap_or_default(),
                    handle: r.get("handle"),
                    display_name: r.get("display_name"),
                    claimed: r.get::<Option<i64>, _>("claimed_at").is_some(),
                    id,
                }
            })
            .collect())
    }

    async fn replace_forge_org_memberships(
        &self,
        principal: &str,
        provider: &str,
        orgs: &[String],
        kept: &[String],
        now_ms: i64,
    ) -> Result<(), scarab_identity::IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        sqlx::query(
            "DELETE FROM forge_org_memberships
             WHERE principal_id = $1 AND provider = $2 AND NOT (org = ANY($3::TEXT[]))",
        )
        .bind(principal)
        .bind(provider)
        .bind(kept)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        sqlx::query(
            "INSERT INTO forge_org_memberships (org, principal_id, provider, seen_at)
             SELECT DISTINCT o, $2, $3, $4 FROM unnest($1::TEXT[]) AS o
             ON CONFLICT (org, principal_id, provider) DO UPDATE SET seen_at = EXCLUDED.seen_at",
        )
        .bind(orgs)
        .bind(principal)
        .bind(provider)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)
    }

    async fn replace_org_forge_members(
        &self,
        org: &str,
        provider: &str,
        external_ids: &[String],
        now_ms: i64,
    ) -> Result<(), scarab_identity::IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        let members: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT principal_id FROM principal_identities
             WHERE provider = $1 AND external_id = ANY($2::TEXT[])",
        )
        .bind(provider)
        .bind(external_ids)
        .fetch_all(&mut *tx)
        .await
        .map_err(identity_err)?;
        sqlx::query(
            "DELETE FROM forge_org_memberships
             WHERE org = $1 AND provider = $2 AND NOT (principal_id = ANY($3::TEXT[]))",
        )
        .bind(org)
        .bind(provider)
        .bind(&members)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        // Never back: a sign-in may have written a later time while the
        // listing ran.
        sqlx::query(
            "INSERT INTO forge_org_memberships (org, principal_id, provider, seen_at)
             SELECT $1, p, $2, $3 FROM unnest($4::TEXT[]) AS p
             ON CONFLICT (org, principal_id, provider)
             DO UPDATE SET seen_at = GREATEST(forge_org_memberships.seen_at, EXCLUDED.seen_at)",
        )
        .bind(org)
        .bind(provider)
        .bind(now_ms)
        .bind(&members)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)
    }

    async fn has_forge_org_membership(
        &self,
        principal: &str,
        provider: &str,
        orgs: &[String],
    ) -> Result<bool, scarab_identity::IdentityError> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM forge_org_memberships
             WHERE principal_id = $1 AND provider = $2 AND org = ANY($3::TEXT[]))",
        )
        .bind(principal)
        .bind(provider)
        .bind(orgs)
        .fetch_one(self.pool())
        .await
        .map_err(identity_err)
    }

    async fn forge_org_memberships(
        &self,
        org: &str,
    ) -> Result<Vec<scarab_identity::ForgeOrgMembership>, scarab_identity::IdentityError> {
        let rows = sqlx::query(
            "SELECT m.principal_id, m.provider, m.seen_at
             FROM forge_org_memberships m JOIN principals p ON p.id = m.principal_id
             WHERE m.org = $1 AND p.merged_into IS NULL
             ORDER BY m.principal_id, m.provider",
        )
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| scarab_identity::ForgeOrgMembership {
                principal: r.get("principal_id"),
                provider: r.get("provider"),
                seen_at: r.get("seen_at"),
            })
            .collect())
    }

    async fn record_org_visit(
        &self,
        org: &str,
        principal: &str,
        at_ms: i64,
    ) -> Result<(), scarab_identity::IdentityError> {
        sqlx::query(
            "INSERT INTO org_visits (org, principal_id, first_seen_at, last_seen_at)
             VALUES ($1, $2, $3, $3)
             ON CONFLICT (org, principal_id)
             DO UPDATE SET last_seen_at = GREATEST(org_visits.last_seen_at, EXCLUDED.last_seen_at)",
        )
        .bind(org)
        .bind(principal)
        .bind(at_ms)
        .execute(self.pool())
        .await
        .map_err(identity_err)?;
        // After the upsert, so the row just written is never the one that
        // goes.
        sqlx::query("DELETE FROM org_visits WHERE org = $1 AND last_seen_at < $2")
            .bind(org)
            .bind(at_ms - scarab_identity::ORG_VISIT_RETENTION_MS)
            .execute(self.pool())
            .await
            .map_err(identity_err)?;
        Ok(())
    }

    async fn org_visits(
        &self,
        org: &str,
        since_ms: i64,
    ) -> Result<Vec<scarab_identity::OrgVisit>, scarab_identity::IdentityError> {
        let rows = sqlx::query(
            "SELECT v.principal_id, v.first_seen_at, v.last_seen_at
             FROM org_visits v JOIN principals p ON p.id = v.principal_id
             WHERE v.org = $1 AND v.last_seen_at >= $2 AND p.merged_into IS NULL
             ORDER BY v.principal_id",
        )
        .bind(org)
        .bind(since_ms)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows
            .iter()
            .map(|r| scarab_identity::OrgVisit {
                principal: r.get("principal_id"),
                first_seen_at: r.get("first_seen_at"),
                last_seen_at: r.get("last_seen_at"),
            })
            .collect())
    }
}

const API_TOKEN_COLS: &str = "id, name, owner_subject, scope_org, scope_project, role, \
                              expires_at, created_by, created_at, last_used_at, use_count, \
                              revoked_at, kind, operations, audience, oauth_client";

/// Insert `token` under `hash`. No upsert: a token id is minted fresh and a
/// hash is unique by construction, so a conflict here means a CSPRNG collision
/// or a bug — either way the right answer is to fail, not to overwrite a live
/// credential's row with a different one.
async fn insert_api_token(
    db: impl sqlx::PgExecutor<'_>,
    token: &scarab_identity::ApiToken,
    hash: &str,
) -> Result<(), scarab_identity::IdentityError> {
    let (org, project) = scope_cols(&token.scope);
    sqlx::query(
        "INSERT INTO api_tokens
             (id, token_hash, name, owner_subject, scope_org, scope_project,
              role, expires_at, created_by, created_at,
              kind, operations, audience, oauth_client)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(&token.id)
    .bind(hash)
    .bind(&token.name)
    .bind(&token.owner_subject)
    .bind(org)
    .bind(project)
    .bind(role_str(token.role))
    .bind(token.expires_at)
    .bind(&token.created_by)
    .bind(token.created_at)
    .bind(token.kind.as_str())
    .bind(&token.operations)
    .bind(&token.audience)
    .bind(&token.oauth_client)
    .execute(db)
    .await
    .map_err(identity_err)?;
    Ok(())
}

#[async_trait]
impl scarab_identity::ApiTokenStore for PostgresDb {
    async fn put(
        &self,
        token: &scarab_identity::ApiToken,
        hash: &str,
    ) -> Result<(), scarab_identity::IdentityError> {
        insert_api_token(self.pool(), token, hash).await
    }

    async fn put_keyed(
        &self,
        token: &scarab_identity::ApiToken,
        hash: &str,
        key: &scarab_identity::MintKey,
    ) -> Result<bool, scarab_identity::IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        // A second request with the key waits at the key's row for this
        // transaction to end.
        insert_api_token(&mut *tx, token, hash).await?;
        let claimed = sqlx::query(
            "INSERT INTO api_token_mint_keys (mint_key, mint_request, token_id)
             VALUES ($1, $2, $3) ON CONFLICT (mint_key) DO NOTHING",
        )
        .bind(&key.key)
        .bind(&key.request)
        .bind(&token.id)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?
        .rows_affected()
            > 0;
        if claimed {
            tx.commit().await.map_err(identity_err)?;
        } else {
            tx.rollback().await.map_err(identity_err)?;
        }
        Ok(claimed)
    }

    async fn by_mint_key(
        &self,
        key: &str,
    ) -> Result<Option<scarab_identity::UsedMintKey>, scarab_identity::IdentityError> {
        let row = sqlx::query(&format!(
            "SELECT {API_TOKEN_COLS}, token_hash, mint_request
               FROM api_token_mint_keys LEFT JOIN api_tokens ON id = token_id
              WHERE mint_key = $1"
        ))
        .bind(key)
        .fetch_optional(self.pool())
        .await
        .map_err(identity_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let request = row.get("mint_request");
        // The key outlives its token (migration 0183).
        let Some(stored_hash) = row.get::<Option<String>, _>("token_hash") else {
            return Ok(Some(scarab_identity::UsedMintKey {
                request,
                token: None,
            }));
        };
        // The key is taken, so a token this binary cannot read is an error
        // here, where a lookup by its hash finds nothing.
        let token = api_token_from_row(&row).ok_or_else(|| {
            scarab_identity::IdentityError::Issuance(
                "the token of this Idempotency key has a role or a kind this server does not know"
                    .into(),
            )
        })?;
        Ok(Some(scarab_identity::UsedMintKey {
            request,
            token: Some(scarab_identity::KeyedToken { token, stored_hash }),
        }))
    }

    async fn replace_unused_value(
        &self,
        id: &str,
        seen: &str,
        hash: &str,
    ) -> Result<bool, scarab_identity::IdentityError> {
        // One statement: a first use recorded before it keeps the value.
        let done = sqlx::query(
            "UPDATE api_tokens SET token_hash = $3
              WHERE id = $1 AND token_hash = $2
                AND last_used_at IS NULL AND revoked_at IS NULL",
        )
        .bind(id)
        .bind(seen)
        .bind(hash)
        .execute(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(done.rows_affected() > 0)
    }

    async fn by_hash(
        &self,
        plain_hash: &str,
        restricted_hash: &str,
    ) -> Result<Option<scarab_identity::ApiToken>, scarab_identity::IdentityError> {
        // A row matches only under the hash its restrictions call for
        // (ADR-0086 §6): a restricted row is stored under the `r1:` hash, so a
        // server built before restrictions, which looks up the plain hash,
        // never finds it.
        let row = sqlx::query(&format!(
            "SELECT {API_TOKEN_COLS} FROM api_tokens
              WHERE (token_hash = $1 AND operations IS NULL AND kind = 'issued'
                     AND audience IS NULL)
                 OR (token_hash = $2 AND (operations IS NOT NULL OR kind <> 'issued'
                     OR audience IS NOT NULL))"
        ))
        .bind(plain_hash)
        .bind(restricted_hash)
        .fetch_optional(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(row.as_ref().and_then(api_token_from_row))
    }

    async fn by_id(
        &self,
        id: &str,
    ) -> Result<Option<scarab_identity::ApiToken>, scarab_identity::IdentityError> {
        let row = sqlx::query(&format!(
            "SELECT {API_TOKEN_COLS} FROM api_tokens WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(row.as_ref().and_then(api_token_from_row))
    }

    async fn list(
        &self,
        org: &str,
    ) -> Result<Vec<scarab_identity::ApiToken>, scarab_identity::IdentityError> {
        let rows = sqlx::query(&format!(
            "SELECT {API_TOKEN_COLS} FROM api_tokens WHERE scope_org = $1 \
             ORDER BY created_at DESC, id"
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows.iter().filter_map(api_token_from_row).collect())
    }

    async fn list_owned(
        &self,
        owner: &str,
    ) -> Result<Vec<scarab_identity::ApiToken>, scarab_identity::IdentityError> {
        // `api_tokens_owner_idx` serves this.
        let rows = sqlx::query(&format!(
            "SELECT {API_TOKEN_COLS} FROM api_tokens WHERE owner_subject = $1 \
             ORDER BY created_at DESC, id"
        ))
        .bind(owner)
        .fetch_all(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(rows.iter().filter_map(api_token_from_row).collect())
    }

    async fn revoke(
        &self,
        id: &str,
        now_ms: i64,
        record: Option<&scarab_identity::ChangeRecord>,
    ) -> Result<bool, scarab_identity::IdentityError> {
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        // `revoked_at IS NULL` makes this idempotent AND honest: a second
        // revoke reports false rather than moving the stamp, so the record of
        // when the credential actually died is never rewritten.
        let done = sqlx::query(
            "UPDATE api_tokens SET revoked_at = $2 WHERE id = $1 AND revoked_at IS NULL",
        )
        .bind(id)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        record_change(&mut tx, record).await.map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(true)
    }

    async fn touch(
        &self,
        id: &str,
        now_ms: i64,
        uses: u64,
    ) -> Result<(), scarab_identity::IdentityError> {
        // Monotonic: two in-flight requests cannot make last_used_at go
        // backwards, which would misreport a token as staler than it is. The
        // count is added in the same statement, so a late batch still counts.
        sqlx::query(
            "UPDATE api_tokens
                SET last_used_at = GREATEST(COALESCE(last_used_at, $2), $2),
                    use_count = use_count + $3
              WHERE id = $1",
        )
        .bind(id)
        .bind(now_ms)
        .bind(i64::try_from(uses).unwrap_or(i64::MAX))
        .execute(self.pool())
        .await
        .map_err(identity_err)?;
        Ok(())
    }

    async fn delete_ended_tokens(
        &self,
        now_ms: i64,
        kept_ms: i64,
        limit: u32,
    ) -> Result<u64, scarab_identity::IdentityError> {
        ended::delete_ended_tokens(self.pool(), now_ms, kept_ms, limit).await
    }

    async fn delete_old_mint_keys(
        &self,
        now_ms: i64,
        kept_ms: i64,
        limit: u32,
    ) -> Result<u64, scarab_identity::IdentityError> {
        ended::delete_old_mint_keys(self.pool(), now_ms, kept_ms, limit).await
    }
}
