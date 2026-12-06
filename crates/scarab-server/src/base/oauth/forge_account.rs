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
//!
//! The first id is read by name, so it is recorded only when the name is
//! known to mean the account the connection serves
//! ([`AccountProof`], pre-release verification 0.14.0 N4). When a
//! connection is created or assigned, an admin chose the name just now. At
//! a re-sync or a sign-in, the org may have been renamed and its old name
//! taken by another account since the connection was set up, so the
//! account read must own a repository bound through the connection whose
//! forge id, read while an admin acted (enabled it, registered its webhook
//! or re-synced the connection), the forge confirms. An id the server's
//! start read with nobody acting was read by name as well, after the same
//! possible takeover, so it proves nothing
//! ([`ForgeIdRead`](scarab_forge::ForgeIdRead), pre-release verification
//! 0.14.0 F2); a re-sync reads it again as an admin's act. A connection
//! declared in configuration is never re-synced, so it records no account
//! id. With no id recorded, a sign-in takes nothing away (see
//! [`super::forge_orgs`]).

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, ForgePort, RepoRef};

/// Why a first account id read by name may be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccountProof {
    /// An admin named the account just now: the connection is being
    /// created, or assigned to an Org.
    NamedNow,
    /// Nobody named it now (a re-sync, a sign-in): the account must own a
    /// repository bound through the connection whose forge id, recorded
    /// while an admin acted, the forge confirms.
    OwnsABoundRepository,
}

/// How many bound repositories a check of the account reads at most.
const OWNERSHIP_READS: usize = 5;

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
    proof: AccountProof,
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
    } else if proof == AccountProof::OwnsABoundRepository
        && !owns_a_bound_repository(connections, adapter, conn, account.id).await
    {
        return unread(format!(
            "`{name}` on Forgejo (account {}) owns no repository enabled through the connection \
             whose id, read when an admin enabled it, registered its webhook or re-synced the \
             connection, the forge confirms, so it is not known to be the account the \
             connection serves; its id is not recorded",
            account.id
        ));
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

/// Whether account `account_id` owns a repository bound through `conn`
/// whose forge id, recorded while an admin acted
/// ([`ForgeIdRead::ByAdmin`](scarab_forge::ForgeIdRead::ByAdmin)), is
/// the one the forge answers now: read with the connection's own
/// credential, at most [`OWNERSHIP_READS`] repositories.
async fn owns_a_bound_repository(
    connections: &dyn ForgeConnectionStore,
    adapter: &dyn ForgePort,
    conn: &ForgeConnection,
    account_id: u64,
) -> bool {
    let Ok(repos) = connections.repos_of(&conn.id).await else {
        return false;
    };
    let mut recorded: Vec<(RepoRef, u64)> = Vec::new();
    for repo in repos {
        if recorded.len() == OWNERSHIP_READS {
            break;
        }
        if let Ok(Some(bound)) = connections.resolve(&repo).await {
            if let (Some(id), true) = (bound.forge_repo_id, bound.forge_repo_id_by_admin) {
                recorded.push((repo, id));
            }
        }
    }
    for (repo, id) in recorded {
        if let Ok(owner) = adapter.repository_owner(&repo).await {
            if owner.repo_id == id && owner.owner_id == account_id {
                return true;
            }
        }
    }
    false
}
