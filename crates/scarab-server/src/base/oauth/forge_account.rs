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

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind, ForgePort};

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

/// How many bound repositories a check of the account reads at most
/// (git-bug b8000e9: five, all deleted or created again, once blocked the
/// proof for good).
const OWNERSHIP_READS: usize = 50;

/// The longest the reads of one check take together: under a sign-in's own
/// deadline, so a slow forge leaves the counts in the answer instead of
/// being cut off without them.
const OWNERSHIP_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// How many of those reads are in flight at once: a sign-in reads the
/// account under its 15 s deadline, so 25 reads go in 5 rounds.
const OWNERSHIP_READS_AT_ONCE: usize = 5;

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
    } else if proof == AccountProof::OwnsABoundRepository {
        if let Ownership::NotConfirmed(why) =
            owns_a_bound_repository(connections, adapter, conn, account.id).await
        {
            return unread(format!(
                "connection `{}`: `{name}` on Forgejo (account {}) is not known to be the \
                 account the connection serves, so its id is not recorded and nobody is \
                 offboarded through the connection: {why}. Re-sync the connection, or enable \
                 through it a repository the org owns",
                conn.id, account.id
            ));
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// What [`owns_a_bound_repository`] found.
enum Ownership {
    Confirmed,
    /// Why not, with the counts, for the log line that names the connection.
    NotConfirmed(String),
}

/// Whether account `account_id` owns a repository bound through `conn`
/// whose forge id, recorded while an admin acted
/// ([`ForgeIdRead::ByAdmin`](scarab_forge::ForgeIdRead::ByAdmin)), is
/// the one the forge answers now: read with the connection's own
/// credential, at most [`OWNERSHIP_READS`] repositories, from one bounded
/// store read that leaves out the ones the connection no longer reaches.
/// The first one the forge confirms ends the check; a deleted or recreated
/// repository only uses up one read.
async fn owns_a_bound_repository(
    connections: &dyn ForgeConnectionStore,
    adapter: &dyn ForgePort,
    conn: &ForgeConnection,
    account_id: u64,
) -> Ownership {
    let candidates = match connections
        .admin_read_repo_ids(&conn.id, OWNERSHIP_READS)
        .await
    {
        Ok(candidates) => candidates,
        Err(e) => {
            return Ownership::NotConfirmed(format!(
                "its bound repositories could not be read: {e}"
            ))
        }
    };
    if candidates.is_empty() {
        return Ownership::NotConfirmed(
            "no repository it reaches has a forge id read while an admin enabled it, \
             registered its webhook or re-synced the connection"
                .into(),
        );
    }
    let (mut read, mut other, mut gone, mut unreadable) = (0usize, 0usize, 0usize, 0usize);
    let started = tokio::time::Instant::now();
    for round in candidates.chunks(OWNERSHIP_READS_AT_ONCE) {
        let asked =
            futures::future::join_all(round.iter().map(|(repo, _)| adapter.repository_owner(repo)));
        let Ok(answers) = tokio::time::timeout_at(started + OWNERSHIP_BUDGET, asked).await else {
            return Ownership::NotConfirmed(format!(
                "no answer within {}s after {read} of {} bound repositories read ({other} \
                 have another id or owner on the forge, {gone} are gone, {unreadable} could \
                 not be read)",
                OWNERSHIP_BUDGET.as_secs(),
                candidates.len()
            ));
        };
        for ((repo, id), answer) in round.iter().zip(answers) {
            read += 1;
            match answer {
                Ok(owner) if owner.repo_id == *id && owner.owner_id == account_id => {
                    return Ownership::Confirmed
                }
                Ok(_) => other += 1,
                // The forge says the repository is not there for this
                // credential: later checks leave it out, so deleted
                // repositories stop using up reads.
                Err(ForgeError::NotFound(_)) => {
                    gone += 1;
                    if let Err(e) = connections
                        .mark_repo_unreachable(&conn.id, repo, now_ms())
                        .await
                    {
                        tracing::warn!(connection = %conn.id, error = %e, "could not mark a deleted repository unreachable");
                    }
                }
                Err(_) => unreadable += 1,
            }
        }
    }
    Ownership::NotConfirmed(format!(
        "of {read} bound repositories read (at most {OWNERSHIP_READS}), {other} have another \
         id or owner on the forge, {gone} are gone and {unreadable} could not be read (moved, \
         or the forge did not answer)"
    ))
}
