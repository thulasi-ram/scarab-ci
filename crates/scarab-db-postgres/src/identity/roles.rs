//! `RbacStore` (ADR-0049 C2): role bindings in Postgres, and the roles people
//! hold on all orgs (ADR-0111 §2, migration 0189). In `rbac_bindings`,
//! project='' is an org-scoped binding and role NULL a native revoke
//! tombstone.

use async_trait::async_trait;
use scarab_identity::{AllOrgsRole, IdentityError, Role};
use sqlx::{PgPool, Row};

use super::environment_maintainers::{self, EndedBy, MaintainerEnd};
use super::refuse_removed;
use super::{lock_org, lock_org_roles};
use crate::{identity_err, role_from_str, role_str, scope_cols, PostgresDb};

/// The orgs a role on all orgs counts in, as `o.name`: those on record. The
/// names that start with `_` are Scarab's own and no org of anybody's.
const KNOWN_ORGS: &str = "orgs o WHERE o.name NOT LIKE '\\_%'";

/// Every live role on all orgs, by person.
async fn all_orgs_roles(pool: &PgPool) -> Result<Vec<AllOrgsRole>, IdentityError> {
    let rows = sqlx::query(
        "SELECT principal_id, role, granted_by, granted_at FROM all_orgs_roles
         ORDER BY principal_id",
    )
    .fetch_all(pool)
    .await
    .map_err(identity_err)?;
    Ok(rows
        .iter()
        .filter_map(|r| {
            Some(AllOrgsRole {
                subject: r.get("principal_id"),
                role: role_from_str(&r.get::<String, _>("role"))?,
                granted_by: r.get("granted_by"),
                granted_at: r.get("granted_at"),
            })
        })
        .collect())
}

async fn all_orgs_role_of(pool: &PgPool, subject: &str) -> Result<Option<Role>, IdentityError> {
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM all_orgs_roles WHERE principal_id = $1")
            .bind(subject)
            .fetch_optional(pool)
            .await
            .map_err(identity_err)?;
    Ok(role.as_deref().and_then(role_from_str))
}

async fn grant_all_orgs_role(pool: &PgPool, grant: &AllOrgsRole) -> Result<bool, IdentityError> {
    if !AllOrgsRole::may_be(grant.role) {
        return Err(IdentityError::Conflict(format!(
            "`{}` is no role to hold on all orgs",
            role_str(grant.role)
        )));
    }
    let mut tx = pool.begin().await.map_err(identity_err)?;
    refuse_removed(&mut tx, &[&grant.subject]).await?;
    let written = sqlx::query(
        "INSERT INTO all_orgs_roles (principal_id, role, granted_by, granted_at)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (principal_id)
         DO UPDATE SET role = EXCLUDED.role, granted_by = EXCLUDED.granted_by,
                       granted_at = EXCLUDED.granted_at
         WHERE all_orgs_roles.role <> EXCLUDED.role",
    )
    .bind(&grant.subject)
    .bind(role_str(grant.role))
    .bind(&grant.granted_by)
    .bind(grant.granted_at)
    .execute(&mut *tx)
    .await
    .map_err(identity_err)?;
    tx.commit().await.map_err(identity_err)?;
    Ok(written.rows_affected() > 0)
}

async fn revoke_all_orgs_role(pool: &PgPool, subject: &str) -> Result<bool, IdentityError> {
    let gone = sqlx::query("DELETE FROM all_orgs_roles WHERE principal_id = $1")
        .bind(subject)
        .execute(pool)
        .await
        .map_err(identity_err)?;
    Ok(gone.rows_affected() > 0)
}

/// `from`'s role on all orgs becomes `into`'s, whom a link folds it into: the
/// higher of two, as between two imported roles.
pub(super) async fn merge_all_orgs_role(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    from: &str,
    into: &str,
) -> Result<(), IdentityError> {
    sqlx::query(
        "INSERT INTO all_orgs_roles (principal_id, role, granted_by, granted_at)
         SELECT $2, role, granted_by, granted_at FROM all_orgs_roles WHERE principal_id = $1
         ON CONFLICT (principal_id)
         DO UPDATE SET role = EXCLUDED.role, granted_by = EXCLUDED.granted_by,
                       granted_at = EXCLUDED.granted_at
         WHERE all_orgs_roles.role = 'viewer' AND EXCLUDED.role = 'admin'",
    )
    .bind(from)
    .bind(into)
    .execute(&mut **tx)
    .await
    .map_err(identity_err)?;
    sqlx::query("DELETE FROM all_orgs_roles WHERE principal_id = $1")
        .bind(from)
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
    let known = KNOWN_ORGS;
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
/// nobody can act as is not one ([`super::nobody_can_act_as`]).
pub(super) async fn has_another_owner(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    subject: &str,
) -> Result<bool, scarab_identity::IdentityError> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS (
             SELECT 1 FROM rbac_bindings b
             WHERE b.org = $1 AND b.project = '' AND b.role = $3 AND b.subject <> $2
               AND NOT {})",
        super::nobody_can_act_as("b.subject")
    ))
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

#[async_trait]
impl scarab_identity::RbacStore for PostgresDb {
    async fn change_role(
        &self,
        change: &scarab_identity::RoleChange,
    ) -> Result<scarab_identity::RoleChangeOutcome, scarab_identity::IdentityError> {
        let (org, project) = scope_cols(&change.scope);
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        lock_org_roles(&mut tx, org).await?;
        if change.to.is_some() {
            refuse_removed(&mut tx, &[&change.subject]).await?;
        }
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
        all_orgs_roles(self.pool()).await
    }

    async fn all_orgs_role_of(
        &self,
        subject: &str,
    ) -> Result<Option<scarab_identity::Role>, scarab_identity::IdentityError> {
        all_orgs_role_of(self.pool(), subject).await
    }

    async fn grant_all_orgs_role(
        &self,
        grant: &scarab_identity::AllOrgsRole,
    ) -> Result<bool, scarab_identity::IdentityError> {
        grant_all_orgs_role(self.pool(), grant).await
    }

    async fn revoke_all_orgs_role(
        &self,
        subject: &str,
    ) -> Result<bool, scarab_identity::IdentityError> {
        revoke_all_orgs_role(self.pool(), subject).await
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
        let known = KNOWN_ORGS;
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
        let known = KNOWN_ORGS;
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
        // The removal of the Org's last connection holds the same lock while it
        // ends what imports gave. So either that comes after these rows and
        // takes them, or there is no connection to import through any more.
        lock_org(&mut tx, org).await.map_err(identity_err)?;
        // One with no Org counts too while it holds a repository of this one: it
        // reads who may use that repository. It does not check who is a member,
        // so it does not keep these roles when the Org's own connection goes.
        let served: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS (SELECT 1 FROM forge_connections c WHERE {})",
            crate::forge::serves("c", "$1")
        ))
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .map_err(identity_err)?;
        if !served {
            return Err(scarab_identity::IdentityError::Conflict(format!(
                "no forge connection serves org `{org}` any more, so nothing was imported"
            )));
        }
        // Everyone listed but who was removed, each held until this commits.
        let subjects: Vec<&str> = seeds.iter().map(|(s, _)| s.as_str()).collect();
        let removed: std::collections::HashSet<String> =
            sqlx::query_as::<_, (String, Option<i64>)>(
                "SELECT id, removed_at FROM principals WHERE id = ANY($1) ORDER BY id FOR SHARE",
            )
            .bind(&subjects)
            .fetch_all(&mut *tx)
            .await
            .map_err(identity_err)?
            .into_iter()
            .filter_map(|(id, at)| at.map(|_| id))
            .collect();
        // One row for each person, in one order, so that two imports at once do
        // not wait for each other.
        let seeded: std::collections::BTreeMap<&str, &str> = seeds
            .iter()
            .filter(|(subject, _)| !removed.contains(subject))
            .map(|(subject, role)| (subject.as_str(), role_str(*role)))
            .collect();
        let (people, roles): (Vec<&str>, Vec<&str>) = seeded.into_iter().unzip();
        if !people.is_empty() {
            // `origin = 'import'` guard: a native grant or tombstone is never
            // touched.
            sqlx::query(
                "INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via)
                 SELECT subject, $2, $3, role, 'import', $5
                   FROM unnest($1::text[], $4::text[]) AS s(subject, role) ORDER BY subject
                 ON CONFLICT (subject, org, (lower(project COLLATE \"C\")))
                 DO UPDATE SET role = EXCLUDED.role, imported_via = EXCLUDED.imported_via,
                               project = EXCLUDED.project
                 WHERE rbac_bindings.origin = 'import'",
            )
            .bind(&people)
            .bind(org)
            .bind(project)
            .bind(&roles)
            .bind(via)
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        }
        let mut pruned = 0;
        if prune {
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
            .bind(&subjects)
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
