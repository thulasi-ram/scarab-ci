//! The roles the forge gave in an Org, which end with its last connection
//! (git-bug 22a5941, ADR-0111 §7).

use scarab_forge::{ConnectionChange, GivenRoles, OrgGivenRoles, RegistryError};
use scarab_identity::{security_event_kind as kind, SecurityEvent};
use sqlx::Row;

use crate::reg_err;
use crate::security_events::insert_security_event;

/// The `caller` of every event this writes.
const CALLER: &str = "server:forge_connection";

/// Of the roles `b` the forge gave in an Org: one that administers it while
/// nobody was made an admin by hand. An import writes repository roles only,
/// so these are rows of older servers; ending them could leave the Org with
/// nobody to administer it.
const STAYS: &str = "(b.project = '' AND b.role IN ('admin', 'owner')
     AND NOT EXISTS (SELECT 1 FROM rbac_bindings n
                      WHERE n.org = b.org AND n.project = '' AND n.origin = 'native'
                        AND n.role IN ('admin', 'owner')))";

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
    let served: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM forge_connections WHERE org = $1)")
            .bind(org)
            .fetch_one(&mut **tx)
            .await
            .map_err(reg_err)?;
    if served {
        return Ok(());
    }
    // No admin is made or unmade between the two statements.
    crate::identity::lock_org_roles(tx, org)
        .await
        .map_err(|e| RegistryError::Store(e.to_string()))?;
    let columns = "b.subject, b.project, b.role, b.imported_via,
         replace(gen_random_uuid()::text, '-', '') AS event_id";
    let ended = sqlx::query(&format!(
        "DELETE FROM rbac_bindings b
         WHERE b.org = $1 AND b.origin = 'import' AND b.role IS NOT NULL AND NOT {STAYS}
         RETURNING {columns}"
    ))
    .bind(org)
    .fetch_all(&mut **tx)
    .await
    .map_err(reg_err)?;
    let kept = sqlx::query(&format!(
        "SELECT {columns} FROM rbac_bindings b
         WHERE b.org = $1 AND b.origin = 'import' AND b.role IS NOT NULL"
    ))
    .bind(org)
    .fetch_all(&mut **tx)
    .await
    .map_err(reg_err)?;
    let event = |kind: &str, r: &sqlx::postgres::PgRow| {
        let project: String = r.get("project");
        SecurityEvent {
            seq: 0,
            id: r.get("event_id"),
            org: Some(org.to_string()),
            at: change.at,
            kind: kind.to_string(),
            subject: r.get("subject"),
            caller: CALLER.to_string(),
            op: None,
            target: Some(if project.is_empty() {
                org.to_string()
            } else {
                format!("{org}/{project}")
            }),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail: serde_json::json!({
                "role": r.get::<String, _>("role"),
                "provider": r.get::<Option<String>, _>("imported_via"),
                "connection": connection,
                "removed_by": change.by,
            }),
        }
    };
    let events = (ended.iter().map(|r| event(kind::FORGE_ROLE_ENDED, r)))
        .chain(kept.iter().map(|r| event(kind::FORGE_ROLE_KEPT, r)));
    for event in events {
        insert_security_event(&mut **tx, &event)
            .await
            .map_err(reg_err)?;
    }
    note_checked(&mut **tx, org, Some(change.at)).await
}

/// [`ForgeConnectionStore::given_roles`](scarab_forge::ForgeConnectionStore::given_roles).
pub(super) async fn of_org(pool: &sqlx::PgPool, org: &str) -> Result<OrgGivenRoles, RegistryError> {
    let given = sqlx::query(&format!(
        "SELECT DISTINCT b.subject, b.imported_via, {STAYS} AS stays FROM rbac_bindings b
         WHERE b.org = $1 AND b.origin = 'import' AND b.role IS NOT NULL
         ORDER BY 1, 2, 3"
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
