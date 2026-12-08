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
//! declared in configuration is never re-synced: its operator named the org
//! in `scarab.connections`, so the server records its id at the start and at
//! each repository check while it is unknown
//! ([`AccountProof::DeclaredInConfiguration`], git-bug b8000e9). When the
//! connection has repositories with a recorded id, the account read by name
//! must own one of them, so a name taken over since the configuration was
//! written records nothing. With no id recorded, a sign-in takes nothing
//! away (see [`super::forge_orgs`]).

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
    /// The operator named the account in `scarab.connections`: the
    /// connection is declared in configuration. When it has bound
    /// repositories with a recorded forge id (read at a start or while an
    /// admin acted), the account must own one the forge confirms; with none,
    /// the name alone is taken.
    DeclaredInConfiguration,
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
/// account under its 15 s deadline, so 50 reads go in 10 rounds.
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
    } else if proof != AccountProof::NamedNow {
        let candidates = match proof {
            AccountProof::OwnsABoundRepository => connections
                .admin_read_repo_ids(&conn.id, OWNERSHIP_READS)
                .await
                .map(|c| (c.len(), c))
                .map_err(|e| format!("its bound repositories could not be read: {e}")),
            _ => recorded_repo_ids(connections, &conn.id).await,
        };
        let ownership = match candidates {
            Err(why) => Ownership::NotConfirmed(why),
            // Declared in configuration, with nothing bound to check
            // against: the operator's name is all there is.
            Ok((0, _)) if proof == AccountProof::DeclaredInConfiguration => Ownership::Confirmed,
            // Bound, but no binding has an id that can tell the owner:
            // the name alone is not taken (red team B2).
            Ok((bound, c)) if c.is_empty() && proof == AccountProof::DeclaredInConfiguration => {
                Ownership::NotConfirmed(format!(
                    "{bound} bound repositories, none with an id the forge confirms"
                ))
            }
            Ok((_, c)) => owns_a_bound_repository(adapter, account.id, &c).await,
        };
        if let Ownership::NotConfirmed(why) = ownership {
            let fix = if proof == AccountProof::DeclaredInConfiguration {
                "Check that the connection's `org` in scarab.connections names the account \
                 that owns its repositories; the server tries again within the hour"
            } else {
                "Re-sync the connection, or enable through it a repository the org owns"
            };
            return unread(format!(
                "connection `{}`: `{name}` on Forgejo (account {}) is not known to be the \
                 account the connection serves, so its id is not recorded and nobody is \
                 offboarded through the connection: {why}. {fix}",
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
    if known.is_none() && proof == AccountProof::DeclaredInConfiguration {
        tracing::warn!(
            connection = %conn.id,
            org = %org,
            account_id = account.id,
            login = %account.login,
            "recorded the Forgejo account the connection serves, from the org named in \
             configuration; a sign-in of someone no longer in that Forgejo org now removes \
             their roles in the Scarab org"
        );
    }
    Ok(Some(account.id))
}

/// The account `account_id` the connection serves is known: clear the
/// unproven mark of each binding a Repair set without comparing owners
/// whose repository that account owns (the forge confirms id and owner).
/// A failure leaves the mark: the id stays out of account proof. One read
/// per bound repository and one forge read per marked one, so a sign-in,
/// which has a deadline, never runs it: the hourly repository check and a
/// re-sync do.
pub(crate) async fn prove_unproven_ids(
    connections: &dyn ForgeConnectionStore,
    adapter: &dyn ForgePort,
    connection_id: &str,
    account_id: u64,
) {
    let Ok(repos) = connections.repos_of(connection_id).await else {
        return;
    };
    for repo in repos {
        let Ok(Some(bound)) = connections.resolve(&repo).await else {
            continue;
        };
        let (true, Some(id)) = (bound.forge_repo_id_unproven, bound.forge_repo_id) else {
            continue;
        };
        if bound.connection.id != connection_id {
            continue;
        }
        if let Ok(owner) = adapter.repository_owner(&repo).await {
            if owner.repo_id == id && owner.owner_id == account_id {
                let _ = connections
                    .prove_repo_forge_id(connection_id, &repo, id)
                    .await;
            }
        }
    }
}

/// The repositories bound through `connection_id` with a recorded forge id,
/// however it was read (at most [`OWNERSHIP_READS`]), for
/// [`AccountProof::DeclaredInConfiguration`].
async fn recorded_repo_ids(
    connections: &dyn ForgeConnectionStore,
    connection_id: &str,
) -> Result<(usize, Vec<(scarab_forge::RepoRef, u64)>), String> {
    let repos = connections
        .repos_of(connection_id)
        .await
        .map_err(|e| format!("its bound repositories could not be read: {e}"))?;
    let bound_count = repos.len();
    let mut out = Vec::new();
    for repo in repos {
        if out.len() >= OWNERSHIP_READS {
            break;
        }
        let bound = connections
            .resolve(&repo)
            .await
            .map_err(|e| format!("its bound repositories could not be read: {e}"))?;
        if let Some(id) = bound
            .filter(|b| {
                b.connection.id == connection_id
                    && b.unreachable_since.is_none()
                    && !b.forge_repo_id_unproven
            })
            .and_then(|b| b.forge_repo_id)
        {
            out.push((repo, id));
        }
    }
    Ok((bound_count, out))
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
    adapter: &dyn ForgePort,
    account_id: u64,
    candidates: &[(scarab_forge::RepoRef, u64)],
) -> Ownership {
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
        for ((_, id), answer) in round.iter().zip(answers) {
            read += 1;
            match answer {
                Ok(owner) if owner.repo_id == *id && owner.owner_id == account_id => {
                    return Ownership::Confirmed
                }
                Ok(_) => other += 1,
                // Not there for this credential. Only counted: the stored
                // unreachable mark also stops the repository's webhooks and
                // Runs, and a lapse of access here must not do that. The
                // sync paths own the mark.
                Err(ForgeError::NotFound(_)) => gone += 1,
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
