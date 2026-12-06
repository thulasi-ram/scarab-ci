//! The background listing of GitHub org members (git-bug 14e1dd0).
//!
//! On a forge host with more than [`SIGN_IN_CHECKS_UP_TO`] GitHub org
//! connections, a sign-in does not ask GitHub about each org (see
//! [`super::forge_orgs`]). Instead, every [`LISTING_EVERY`], one replica
//! lists each such org's members with the org's own installation token
//! (`GET /orgs/{org}/members`, which needs the Organization permission
//! Members: read) and replaces the org's rows in `forge_org_memberships`
//! from the listing, for each login provider whose `forge_url` is that host.
//! A member nobody has signed in as gets no row; someone who left the org
//! loses theirs without waiting for their next sign-in.
//!
//! An org the listing can never serve but a sign-in can check (a
//! connection of it in token mode, or one App connection of it with no
//! installation recorded beside another that has one) is skipped, and a
//! sign-in checks it as on a smaller host ([`listing_serves`]). An installation on a user account is
//! skipped too: a user account has no members but its owner, whom a
//! sign-in records by account id without a call.
//!
//! An org whose members nothing can check (every connection of it a GitHub
//! App connection with no installation recorded, [`members_unchecked`])
//! fails closed, on every host with a login provider, busy or not: each
//! pass removes its rows (keeping only the connection's own account, by
//! id), in the same transaction a listing replaces rows with, and warns
//! once naming the org. A sign-in counts such an org as "not a member"
//! (see [`super::forge_orgs`]), so the table stays the one record.
//!
//! An org whose listing fails, on any page and on any of its connections
//! (an error, a redirect, a rate limit, no answer within
//! [`ORG_LISTING_TIMEOUT`], an installation that has not approved Members:
//! read), keeps its rows as they are and is listed again next period. A
//! rate limit ends the pass: the orgs not reached wait for the next one.
//!
//! One replica lists: the holder of the [`ORG_LISTING_LEASE`] lease, renewed
//! before each org, so a pass never outlives it. A replica that takes the
//! lease over lists at once, then every [`LISTING_EVERY`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use scarab_engine::stores::LeaseStore;
use scarab_forge::{
    installation_id_of, ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind,
};
use scarab_identity::IdentityStore;

use super::forge_orgs::SIGN_IN_CHECKS_UP_TO;

/// The lease one replica holds to list org members.
pub const ORG_LISTING_LEASE: &str = "forge-org-listing";

/// How often each org is listed.
pub const LISTING_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// How often a replica asks for the lease.
const TICK: Duration = Duration::from_secs(60);

/// The longest one org's listing (every page, every connection) runs.
pub const ORG_LISTING_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The lease's TTL: longer than one org's listing, so the holder renews it
/// before each org and no other replica lists meanwhile.
const LEASE_TTL_MS: i64 = 10 * 60 * 1000;

/// What one pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ListingPass {
    /// Whether this replica held the lease. When it did not, nothing was
    /// listed.
    pub led: bool,
    /// Orgs whose rows were replaced from a full listing.
    pub listed: usize,
    /// Orgs whose listing failed; their rows were kept.
    pub failed: usize,
    /// Orgs the listing cannot serve (see [`listing_serves`]); a sign-in
    /// checks them.
    pub skipped: usize,
    /// Orgs whose members nothing can check (see [`members_unchecked`]),
    /// on any host; their rows were removed.
    pub unchecked: usize,
}

/// Whether the background listing can list an org served by `connections`:
/// each is a connection whose adapter can list org members (a GitHub App
/// connection pinned to an installation). Decided from the stored
/// connections and the server's App setting, without a call, so a sign-in
/// on any replica decides as the listing does; an org it does not serve is
/// checked at sign-in.
pub(crate) async fn listing_serves(
    adapters: &dyn ForgeAdapters,
    connections: &[ForgeConnection],
) -> bool {
    for c in connections {
        match adapters.adapter_for_connection(c).await {
            Ok(adapter) if adapter.lists_org_members() => {}
            _ => return false,
        }
    }
    !connections.is_empty()
}

/// Whether nothing can check who is in the org connection `c` serves: it is
/// a GitHub App connection with no installation recorded. Without an
/// installation there is no token to ask GitHub with, at sign-in or in a
/// listing, so such an org counts nobody as a member but the connection's
/// own account (by id). Decided from the stored connection and whether the
/// server runs in App mode, without a call to the forge. In token mode every connection
/// can be checked with its own token.
pub(crate) async fn members_unchecked(adapters: &dyn ForgeAdapters, c: &ForgeConnection) -> bool {
    c.kind == ForgeKind::GitHub
        && c.installation_id
            .or_else(|| installation_id_of(&c.id))
            .is_none()
        // `Ok(None)` only in token mode: an `Err` (the App's key not
        // readable) is still App mode, and the org still cannot be checked.
        && !matches!(adapters.github_app().await, Ok(None))
}

/// Why [`members_unchecked`] is true, as the WARN says it.
const UNCHECKED: &str = "members cannot be checked: the GitHub App is not installed";

/// Lists the members of the GitHub orgs on busy forge hosts, and fails
/// closed the orgs nobody can check on any host, on the replica
/// that holds [`ORG_LISTING_LEASE`].
pub struct OrgMemberListing {
    connections: Arc<dyn ForgeConnectionStore>,
    adapters: Arc<dyn ForgeAdapters>,
    identities: Arc<dyn IdentityStore>,
    leases: Arc<dyn LeaseStore>,
    /// `(provider id, forge_url)` of each login provider on a forge.
    providers: Vec<(String, String)>,
    /// This replica, as the lease names it.
    owner: String,
}

impl OrgMemberListing {
    /// `providers`: each login provider's id and `forge_url`; a provider
    /// without one is left out by the caller.
    pub fn new(
        connections: Arc<dyn ForgeConnectionStore>,
        adapters: Arc<dyn ForgeAdapters>,
        identities: Arc<dyn IdentityStore>,
        leases: Arc<dyn LeaseStore>,
        providers: Vec<(String, String)>,
        owner: String,
    ) -> Self {
        let providers = providers
            .into_iter()
            .map(|(id, url)| (id, url.trim_end_matches('/').to_string()))
            .collect();
        Self {
            connections,
            adapters,
            identities,
            leases,
            providers,
            owner,
        }
    }

    /// Take or renew the lease. `Some(term)` while this replica holds it.
    async fn lead(&self) -> Option<i64> {
        match self
            .leases
            .lease(ORG_LISTING_LEASE, &self.owner, LEASE_TTL_MS)
            .await
        {
            Ok(lease) if lease.owner == self.owner => Some(lease.term),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!(error = %e, "org listing: could not take the lease");
                None
            }
        }
    }

    /// One pass, when this replica holds the lease: list every org on each
    /// host with more than [`SIGN_IN_CHECKS_UP_TO`] GitHub org connections
    /// and a login provider, and, on every host with a login provider,
    /// remove the rows of each org whose members nothing can check
    /// ([`members_unchecked`]). Each org's rows are seen at `now_ms()` read
    /// when its listing finished, not when the pass began: a pass can run
    /// for hours.
    pub async fn pass(&self, now_ms: impl Fn() -> i64) -> ListingPass {
        let mut out = ListingPass::default();
        if self.lead().await.is_none() {
            return out;
        }
        out.led = true;
        let all = match self.connections.list_connections().await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "org listing: could not list connections");
                return out;
            }
        };
        for (host, (busy, orgs)) in github_hosts(all) {
            let providers: Vec<&str> = self
                .providers
                .iter()
                .filter(|(_, url)| *url == host)
                .map(|(id, _)| id.as_str())
                .collect();
            if providers.is_empty() {
                continue;
            }
            for (org, connections) in orgs {
                // Renewed before each org: a pass never outlives the lease.
                if self.lead().await.is_none() {
                    return out;
                }
                if self.unchecked(&connections).await {
                    if self
                        .fail_closed(&org, &connections, &providers, now_ms())
                        .await
                    {
                        out.unchecked += 1;
                    } else {
                        out.failed += 1;
                    }
                    continue;
                }
                if !busy {
                    continue;
                }
                if !listing_serves(self.adapters.as_ref(), &connections).await {
                    out.skipped += 1;
                    tracing::info!(org = %org, "org listing: the org's connections cannot list its members; a sign-in checks them");
                    continue;
                }
                let listed =
                    tokio::time::timeout(ORG_LISTING_TIMEOUT, self.list(&org, &connections))
                        .await
                        .unwrap_or_else(|_| {
                            Err(ForgeError::Api(format!(
                                "no full listing within {}s",
                                ORG_LISTING_TIMEOUT.as_secs()
                            )))
                        });
                match listed {
                    Ok(ids) => {
                        let seen = now_ms();
                        let mut stored = true;
                        for provider in &providers {
                            if let Err(e) = self
                                .identities
                                .replace_org_forge_members(&org, provider, &ids, seen)
                                .await
                            {
                                tracing::warn!(org = %org, provider = %provider, error = %e, "org listing: could not record the org's members");
                                stored = false;
                            }
                        }
                        if stored {
                            out.listed += 1;
                        } else {
                            out.failed += 1;
                        }
                    }
                    Err(ForgeError::Unsupported(why)) => {
                        out.skipped += 1;
                        tracing::info!(org = %org, reason = %why, "org listing: not listed");
                    }
                    Err(e) => {
                        out.failed += 1;
                        let limited = matches!(e, ForgeError::RateLimited { .. });
                        tracing::warn!(org = %org, error = %e, "org listing: GitHub did not list the org's members; its rows left as they were until the next listing");
                        if limited {
                            return out;
                        }
                    }
                }
            }
        }
        out
    }

    /// Whether every one of an org's `connections` is
    /// [`members_unchecked`].
    async fn unchecked(&self, connections: &[ForgeConnection]) -> bool {
        for c in connections {
            if !members_unchecked(self.adapters.as_ref(), c).await {
                return false;
            }
        }
        !connections.is_empty()
    }

    /// Remove the rows of `org`, whose members nothing can check, for each
    /// of `providers`: only the connections' own accounts (by id) keep
    /// theirs, as at sign-in. Warns once, naming the org. `false` when a
    /// store write failed.
    async fn fail_closed(
        &self,
        org: &str,
        connections: &[ForgeConnection],
        providers: &[&str],
        seen: i64,
    ) -> bool {
        tracing::warn!(org = %org, reason = UNCHECKED, "org listing: nobody is counted as a member of the org until its GitHub App installation is recorded; its rows removed");
        let own: Vec<String> = connections
            .iter()
            .filter_map(|c| c.account_id.map(|id| id.to_string()))
            .collect();
        let mut stored = true;
        for provider in providers {
            if let Err(e) = self
                .identities
                .replace_org_forge_members(org, provider, &own, seen)
                .await
            {
                tracing::warn!(org = %org, provider = %provider, error = %e, "org listing: could not remove the rows of an org whose members cannot be checked");
                stored = false;
            }
        }
        stored
    }

    /// Every member of `org` (account ids) across all its `connections`, or
    /// the first failure.
    async fn list(
        &self,
        org: &str,
        connections: &[ForgeConnection],
    ) -> Result<Vec<String>, ForgeError> {
        let mut ids = Vec::new();
        for c in connections {
            let adapter = self.adapters.adapter_for_connection(c).await?;
            // The account's current login; the org's name is the login it
            // had when assigned.
            let account = c.account_login.as_deref().unwrap_or(org);
            ids.extend(adapter.list_org_members(account, c.account_id).await?);
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Run [`pass`](Self::pass) every [`LISTING_EVERY`] on the replica that
    /// holds the lease, and at once on a replica that takes it over. Its own
    /// task, until dropped with the process.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut last: Option<(i64, tokio::time::Instant)> = None;
            loop {
                if let Some(term) = self.lead().await {
                    let due = match last {
                        Some((t, at)) => t != term || at.elapsed() >= LISTING_EVERY,
                        None => true,
                    };
                    if due {
                        let pass = self.pass(super::now_ms).await;
                        if pass.led {
                            last = Some((term, tokio::time::Instant::now()));
                        }
                    }
                }
                tokio::time::sleep(TICK).await;
            }
        })
    }
}

/// Every host with a GitHub org connection: whether it has more than
/// [`SIGN_IN_CHECKS_UP_TO`] of them (busy: its orgs are listed), and its
/// orgs with the connections that serve each.
fn github_hosts(
    all: Vec<ForgeConnection>,
) -> BTreeMap<String, (bool, BTreeMap<String, Vec<ForgeConnection>>)> {
    let mut hosts: BTreeMap<String, (usize, BTreeMap<String, Vec<ForgeConnection>>)> =
        BTreeMap::new();
    for c in all {
        if c.kind != ForgeKind::GitHub {
            continue;
        }
        let Some(org) = c.org.clone() else {
            continue;
        };
        let host = hosts
            .entry(c.base_url.trim_end_matches('/').to_string())
            .or_default();
        host.0 += 1;
        host.1.entry(org).or_default().push(c);
    }
    hosts
        .into_iter()
        .map(|(host, (n, orgs))| (host, (n > SIGN_IN_CHECKS_UP_TO, orgs)))
        .collect()
}
