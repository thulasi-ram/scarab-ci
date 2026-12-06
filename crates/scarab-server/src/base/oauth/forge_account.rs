//! The forge account a Forgejo connection serves: the org (or user) its
//! `org` names, recorded by the forge's immutable id
//! ([`ForgeConnection::account_id`]) and its current login.
//!
//! A sign-in matches the orgs a person's Forgejo token lists to a
//! connection by this id ([`super::forge_orgs`]), so renaming the org on Forgejo
//! changes nothing in Scarab. The id is read only from the forge, with the
//! connection's own credential: never from a delivery body or from a
//! person's token. It is read when a connection is created or assigned to
//! an org, at each re-sync, and at a sign-in that needs it while it is
//! still unknown (connections made before this was recorded, and
//! config-declared ones).
//!
//! A known id is never replaced: once the name passes to another account,
//! a read by name finds that account, and the connection keeps the one it
//! had. A read that finds the same id records the login it has now.

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, ForgePort};

/// Read and record the account Forgejo connection `conn` serves, asking the
/// forge with `adapter` (built from the connection's own credential).
/// Returns the id recorded after the read: `Ok(None)` for a connection that
/// is not a Forgejo one or serves no org, `Err` (why) when no id is known
/// and the forge could not be read. A failure to record is an `Err` too,
/// unless an id was known before.
pub(crate) async fn record_forgejo_account(
    connections: &dyn ForgeConnectionStore,
    adapter: &dyn ForgePort,
    conn: &ForgeConnection,
) -> Result<Option<u64>, String> {
    if conn.kind != ForgeKind::Forgejo {
        return Ok(conn.account_id);
    }
    let Some(org) = conn.org.as_deref() else {
        return Ok(conn.account_id);
    };
    let name = conn.account_login.as_deref().unwrap_or(org);
    let known = conn.account_id;
    let unread = |why: String| match known {
        Some(id) => {
            tracing::warn!(connection = %conn.id, org = %org, error = %why, "could not read the connection's Forgejo account; it keeps account id {id}");
            Ok(Some(id))
        }
        None => Err(why),
    };
    let account = match adapter.account(name).await {
        Ok(account) => account,
        Err(e) => {
            return unread(format!(
                "the forge did not say which account `{name}` is: {e}"
            ))
        }
    };
    if let Some(id) = known {
        if account.id != id {
            tracing::warn!(connection = %conn.id, org = %org, name = %name, found = account.id, "`{name}` on Forgejo is now another account than the one the connection serves; it keeps account id {id}");
            return Ok(Some(id));
        }
    }
    // The org may have changed while the forge was asked; the account read
    // is the old org's then, and is not recorded.
    match connections.get_connection(&conn.id).await {
        Ok(Some(now)) if now.org == conn.org && now.account_id == known => {}
        Ok(_) => return unread("the connection changed while its account was read".into()),
        Err(e) => return unread(format!("could not read the connection: {e}")),
    }
    if let Err(e) = connections
        .set_connection_account(&conn.id, Some(account.id), &account.login)
        .await
    {
        return unread(format!("could not record the account: {e}"));
    }
    Ok(Some(account.id))
}
