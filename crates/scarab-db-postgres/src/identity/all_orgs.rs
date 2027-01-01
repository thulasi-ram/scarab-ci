//! The roles people hold on all orgs (ADR-0111 §2, migration 0189), and the
//! parts the role queries share to count them: in an org the server has a
//! record of, one created later included, and in no other name.

use scarab_identity::{AllOrgsRole, IdentityError, Role};
use sqlx::Row;

use crate::{identity_err, role_from_str, role_str, PostgresDb};

/// The orgs a role on all orgs counts in, as `o.name`: those on record. The
/// names that start with `_` are Scarab's own and no org of anybody's.
pub(super) const KNOWN_ORGS: &str = "orgs o WHERE o.name NOT LIKE '\\_%'";

/// Every live role on all orgs, by person.
pub(super) async fn all(db: &PostgresDb) -> Result<Vec<AllOrgsRole>, IdentityError> {
    let rows = sqlx::query(
        "SELECT principal_id, role, granted_by, granted_at FROM all_orgs_roles
         ORDER BY principal_id",
    )
    .fetch_all(db.pool())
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

pub(super) async fn of(db: &PostgresDb, subject: &str) -> Result<Option<Role>, IdentityError> {
    let role: Option<String> =
        sqlx::query_scalar("SELECT role FROM all_orgs_roles WHERE principal_id = $1")
            .bind(subject)
            .fetch_optional(db.pool())
            .await
            .map_err(identity_err)?;
    Ok(role.as_deref().and_then(role_from_str))
}

pub(super) async fn grant(db: &PostgresDb, grant: &AllOrgsRole) -> Result<bool, IdentityError> {
    if !AllOrgsRole::may_be(grant.role) {
        return Err(IdentityError::Conflict(format!(
            "`{}` is no role to hold on all orgs",
            role_str(grant.role)
        )));
    }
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
    .execute(db.pool())
    .await
    .map_err(identity_err)?;
    Ok(written.rows_affected() > 0)
}

pub(super) async fn revoke(db: &PostgresDb, subject: &str) -> Result<bool, IdentityError> {
    let gone = sqlx::query("DELETE FROM all_orgs_roles WHERE principal_id = $1")
        .bind(subject)
        .execute(db.pool())
        .await
        .map_err(identity_err)?;
    Ok(gone.rows_affected() > 0)
}

/// `from`'s role on all orgs becomes `into`'s, whom a link folds it into: the
/// higher of two, as between two imported roles.
pub(super) async fn merge(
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
