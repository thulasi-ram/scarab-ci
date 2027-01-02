//! The roles the forge gave in an Org, which end with its last connection
//! (git-bug 22a5941, ADR-0111 §7).

use scarab_forge::{ConnectionChange, GivenRoles, OrgGivenRoles, RegistryError};
use scarab_identity::security_event_kind as kind;
use sqlx::Row;

use crate::identity::{lock_org_roles, nobody_can_act_as};
use crate::reg_err;

/// The `caller` of every event this writes.
const CALLER: &str = "server:forge_connection";

/// SQL: of the roles `b` the forge gave in an Org, one that stays. It
/// administers the Org, and nobody who was made an admin by hand can: the same
/// rule about placeholders as for an Org's last Owner. An import writes
/// repository roles only, so these are rows of older servers.
fn stays() -> String {
    format!(
        "(b.project = '' AND b.role IN ('admin', 'owner')
          AND NOT EXISTS (SELECT 1 FROM rbac_bindings n
                           WHERE n.org = b.org AND n.project = '' AND n.origin = 'native'
                             AND n.role IN ('admin', 'owner')
                             AND NOT {}))",
        nobody_can_act_as("n.subject")
    )
}

/// End the roles the forge gave in `org`, each with an event, when no
/// connection serves it any more. `connection` is the one that went.
///
/// What those people hold otherwise stays as it is. They did not leave, so
/// this is not `LeftOrg`, and nothing they keep works by itself: an API token
/// allows what its owner's role allows when it is used, and an approval
/// counts while its approver holds Writer. Someone with no other role can
/// therefore do nothing with either, and a re-sync after the Org is connected
/// again gives back all of it with the role. Taken off the lists, they would
/// have to be named again one by one, and an Environment could lose its
/// approvers.
///
/// The caller holds the Org's lock, so no other connection of it comes or goes
/// meanwhile.
pub(super) async fn end_with_last_connection(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    connection: &str,
    change: ConnectionChange<'_>,
) -> Result<(), RegistryError> {
    // Only these check who is a member: the listing and the sign-in pass over a
    // connection with no Org, also where it holds one of its repositories.
    let served: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM forge_connections WHERE org = $1)")
            .bind(org)
            .fetch_one(&mut **tx)
            .await
            .map_err(reg_err)?;
    if served {
        return Ok(());
    }
    // As every append to the log waits: not for long, with a connection held.
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut **tx)
        .await
        .map_err(reg_err)?;
    lock_org_roles(tx, org)
        .await
        .map_err(|e| RegistryError::Store(e.to_string()))?;
    // One statement, as an Org can have thousands of these roles and its locks
    // are held meanwhile.
    sqlx::query(&format!(
        "WITH ended AS (
             DELETE FROM rbac_bindings b
              WHERE b.org = $1 AND b.origin = 'import' AND b.role IS NOT NULL AND NOT {stays}
             RETURNING b.subject, b.project, b.role, b.imported_via, $2::text AS kind),
         kept AS (
             SELECT b.subject, b.project, b.role, b.imported_via, $3::text AS kind
               FROM rbac_bindings b
              WHERE b.org = $1 AND b.origin = 'import' AND b.role IS NOT NULL AND {stays})
         INSERT INTO org_security_events (id, org, at, kind, subject, caller, target, detail)
         SELECT replace(gen_random_uuid()::text, '-', ''), $1, $4, kind, subject, $5,
                $1 || CASE project WHEN '' THEN '' ELSE '/' || project END,
                jsonb_build_object('role', role, 'provider', imported_via,
                                   'connection', $6::text, 'removed_by', $7::text)
           FROM (SELECT * FROM ended UNION ALL SELECT * FROM kept) r
          ORDER BY subject, project",
        stays = stays()
    ))
    .bind(org)
    .bind(kind::FORGE_ROLE_ENDED)
    .bind(kind::FORGE_ROLE_KEPT)
    .bind(change.at)
    .bind(CALLER)
    .bind(connection)
    .bind(change.by)
    .execute(&mut **tx)
    .await
    .map_err(reg_err)?;
    note_checked(&mut **tx, org, Some(change.at)).await
}

/// [`ForgeConnectionStore::given_roles`](scarab_forge::ForgeConnectionStore::given_roles).
pub(super) async fn of_org(pool: &sqlx::PgPool, org: &str) -> Result<OrgGivenRoles, RegistryError> {
    let given = sqlx::query(&format!(
        "SELECT DISTINCT b.subject, b.imported_via, {} AS stays FROM rbac_bindings b
         WHERE b.org = $1 AND b.origin = 'import' AND b.role IS NOT NULL
         ORDER BY 1, 2, 3",
        stays()
    ))
    .bind(org)
    .fetch_all(pool)
    .await
    .map_err(reg_err)?
    .into_iter()
    .map(|r| GivenRoles {
        person: r.get("subject"),
        provider: r.get("imported_via"),
        stays: r.get("stays"),
    })
    .collect();
    let unchecked_since: Option<Option<i64>> =
        sqlx::query_scalar("SELECT members_unchecked_since FROM orgs WHERE name = $1")
            .bind(org)
            .fetch_optional(pool)
            .await
            .map_err(reg_err)?;
    Ok(OrgGivenRoles {
        given,
        unchecked_since: unchecked_since.flatten(),
    })
}

/// [`ForgeConnectionStore::note_members_checked`](scarab_forge::ForgeConnectionStore::note_members_checked).
/// Writes only when it changes something, as each sign-in comes here.
pub(super) async fn note_checked<'e, E: sqlx::PgExecutor<'e>>(
    ex: E,
    org: &str,
    failed_at: Option<i64>,
) -> Result<(), RegistryError> {
    sqlx::query(
        "UPDATE orgs SET members_unchecked_since = $2
          WHERE name = $1 AND (members_unchecked_since IS NULL) <> ($2::bigint IS NULL)",
    )
    .bind(org)
    .bind(failed_at)
    .execute(ex)
    .await
    .map_err(reg_err)?;
    Ok(())
}
