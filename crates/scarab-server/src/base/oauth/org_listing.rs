//! The background listing of GitHub org members (git-bug 14e1dd0, ADR-0111 §4).
//!
//! Every [`LISTING_EVERY`], one replica lists the members of each GitHub org
//! on a host with a login provider, with the org's own installation token
//! (`GET /orgs/{org}/members`, which needs the Organization permission
//! Members: read) and replaces the org's rows in `forge_org_memberships`
//! from the listing, for each login provider whose `forge_url` is that host.
//! A member nobody has signed in as gets no row; someone who left the org
//! loses theirs without waiting for their next sign-in, and what a forge
//! import gave them there is taken away first ([`super::left_org`]).
//! Each is asked about before anything is taken, under the login their account
//! has now: GitHub pages its list by position, so somebody can slip between two
//! pages while others leave. An answer other than "not a member", or none, keeps them until the
//! next listing, as does a pass that has asked about [`LEAVER_CHECKS`].
//! Someone who signed in while the listing ran keeps their row: the sign-in
//! is the later answer.
//!
//! On a host with few orgs a sign-in asks GitHub about each org as well; on
//! one with more than
//! [`SIGN_IN_CHECKS_UP_TO`](super::member_checks::SIGN_IN_CHECKS_UP_TO) the
//! listing is the only answer (see [`super::forge_orgs`]).
//!
//! An org the listing can never serve but a sign-in can check (a
//! connection of it in token mode, or one App connection of it with no
//! installation recorded beside another that has one) is skipped, and a
//! sign-in checks it on every host ([`listing_serves`]). An installation on a user account is
//! skipped too: a user account has no members but its owner, whom a
//! sign-in records by account id without a call.
//!
//! An org whose members nothing can check (every connection of it a GitHub
//! App connection with no installation recorded, [`members_unchecked`])
//! fails closed: each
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
//! An org that could not be listed is noted with the time it began
//! ([`ForgeConnectionStore::note_members_checked`]), and its Members page says
//! that nobody checks the roles the forge gave; a full listing clears it. A
//! connection that stopped working takes no role by itself. The last one to
//! go does ([`ForgeConnectionStore::delete_connection`]).
//!
//! One replica lists: the holder of the [`ORG_LISTING_LEASE`] lease, renewed
//! before each org, so a pass never outlives it. A replica that takes the
//! lease over lists at once, then every [`LISTING_EVERY`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use scarab_engine::stores::LeaseStore;
use scarab_forge::{ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind};
use scarab_identity::IdentityStore;

use super::left_org::{FoundBy, LeftOrg};
use super::member_checks::{listing_serves, members_unchecked};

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

/// How many times one pass asks GitHub about a person the listing left out.
/// Each is up to four calls, of the installation's 5,000 an hour.
const LEAVER_CHECKS: usize = 200;

/// How long the checks of one org go on, and one of them. With
/// [`ORG_LISTING_TIMEOUT`] within the lease.
const ORG_CHECKS_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);

/// What is left of [`LEAVER_CHECKS`].
struct LeaverChecks {
    left: usize,
    /// Of the org being listed.
    until: tokio::time::Instant,
    rate_limited: bool,
}

/// Why nobody of an org could be said to have left.
enum Undecided {
    /// The listing named nobody, and GitHub lists at least an owner.
    EmptyListing,
    /// Scarab could not read its own rows.
    Unread,
}

/// A person the listing left out.
#[derive(Default)]
struct LeftOut {
    provider: String,
    /// The id of each account, and its login at the last sign-in.
    accounts: Vec<(String, String)>,
}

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

/// Why [`members_unchecked`] is true, as the WARN says it.
const UNCHECKED: &str = "members cannot be checked: the GitHub App is not installed";

/// Lists the members of the GitHub orgs, and fails closed the orgs nobody can
/// check, on the replica that holds [`ORG_LISTING_LEASE`].
pub struct OrgMemberListing {
    connections: Arc<dyn ForgeConnectionStore>,
    adapters: Arc<dyn ForgeAdapters>,
    identities: Arc<dyn IdentityStore>,
    leases: Arc<dyn LeaseStore>,
    /// `(provider id, forge_url)` of each login provider on a forge.
    providers: Vec<(String, String)>,
    /// This replica, as the lease names it.
    owner: String,
    /// What a listing takes away from someone it no longer lists (flow
    /// audit 0.14.0 M9). `None` = nothing is taken away.
    left_org: Option<Arc<LeftOrg>>,
    leaver_checks: usize,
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
            left_org: None,
            leaver_checks: LEAVER_CHECKS,
        }
    }

    /// Ask about fewer people in a pass than [`LEAVER_CHECKS`] (tests).
    pub fn with_leaver_checks(mut self, checks: usize) -> Self {
        self.leaver_checks = checks;
        self
    }

    /// When a listing no longer lists someone who had a membership row for
    /// the org, take away what they held there ([`LeftOrg`]) before their
    /// row goes.
    pub fn with_left_org(mut self, left_org: Arc<LeftOrg>) -> Self {
        self.left_org = Some(left_org);
        self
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

    /// One pass, when this replica holds the lease: on every host with a login
    /// provider, list each GitHub org, and remove the rows of each org whose
    /// members nothing can check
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
        let mut checks = LeaverChecks {
            left: self.leaver_checks,
            until: tokio::time::Instant::now(),
            rate_limited: false,
        };
        for (host, orgs) in github_hosts(all) {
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
                    self.note(&org, Some(now_ms())).await;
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
                if !listing_serves(self.adapters.as_ref(), &connections).await {
                    out.skipped += 1;
                    // No adapter: the App's key cannot be read, say. Otherwise
                    // the sign-ins that check the org say how it goes.
                    if self.unusable(&connections).await {
                        self.note(&org, Some(now_ms())).await;
                    }
                    tracing::info!(org = %org, "org listing: the org's connections cannot list its members; a sign-in checks them");
                    continue;
                }
                let started = now_ms();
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
                    Ok(mut ids) => {
                        let seen = now_ms();
                        checks.until = tokio::time::Instant::now() + ORG_CHECKS_TIMEOUT;
                        let times = (started, seen);
                        let leavers = self.leavers(
                            (&org, &connections),
                            &providers,
                            &ids,
                            times,
                            &mut checks,
                        );
                        match leavers.await {
                            Ok(kept) => ids.extend(kept),
                            Err(why) => {
                                if matches!(why, Undecided::EmptyListing) {
                                    self.note(&org, Some(seen)).await;
                                }
                                out.failed += 1;
                                continue;
                            }
                        }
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
                            self.note(&org, None).await;
                            out.listed += 1;
                        } else {
                            out.failed += 1;
                        }
                        if checks.rate_limited {
                            return out;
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
                        // A rate limit says nothing about the connection.
                        if limited {
                            return out;
                        }
                        self.note(&org, Some(now_ms())).await;
                    }
                }
            }
        }
        out
    }

    /// Take away what each person the listing of `org` (account ids `ids`)
    /// no longer lists held there ([`LeftOrg`]): someone with a row for the
    /// org through one of `providers`, all of whose rows for it the listing
    /// is about to drop. The account ids returned keep their rows: those of
    /// people GitHub does not say are gone when asked ([`Self::is_gone`]) or
    /// whose removals failed, so the next pass tries again, and of
    /// those who signed in after the listing `started`. `Err` keeps every row of the org as it is: the rows could not
    /// be read, or the listing is empty while someone has a row (GitHub
    /// lists at least one owner of an org, so an empty listing is a broken
    /// answer, not everyone leaving).
    async fn leavers(
        &self,
        (org, connections): (&str, &[ForgeConnection]),
        providers: &[&str],
        ids: &[String],
        (started, seen): (i64, i64),
        checks: &mut LeaverChecks,
    ) -> Result<Vec<String>, Undecided> {
        let Some(left_org) = self.left_org.as_deref() else {
            return Ok(Vec::new());
        };
        let listed: BTreeSet<&String> = ids.iter().collect();
        let rows = self
            .identities
            .forge_org_memberships(org)
            .await
            .map_err(|e| tracing::warn!(org = %org, error = %e, "org listing: could not read the org's rows; they are kept until the next listing"))
            .map_err(|()| Undecided::Unread)?;
        let people: Vec<String> = rows.iter().map(|r| r.principal.clone()).collect();
        let identities = self
            .identities
            .identities_of_many(&people)
            .await
            .map_err(|e| tracing::warn!(org = %org, error = %e, "org listing: could not read the members' accounts; the org's rows are kept until the next listing"))
            .map_err(|()| Undecided::Unread)?;
        let mut dropped: BTreeMap<String, LeftOut> = BTreeMap::new();
        let mut stays: BTreeSet<&str> = BTreeSet::new();
        let mut kept = Vec::new();
        for r in &rows {
            if !providers.contains(&r.provider.as_str()) {
                stays.insert(&r.principal);
                continue;
            }
            let account = identities
                .get(&r.principal)
                .into_iter()
                .flatten()
                .find(|i| i.provider == r.provider)
                .map(|i| (i.external_id.clone(), i.handle.clone()));
            match account {
                Some((id, _)) if r.seen_at > started && !listed.contains(&id) => {
                    kept.push(id);
                    stays.insert(&r.principal);
                }
                Some((id, login)) if !listed.contains(&id) => {
                    let who = dropped.entry(r.principal.clone()).or_default();
                    who.provider = r.provider.clone();
                    who.accounts.push((id, login));
                }
                _ => {
                    stays.insert(&r.principal);
                }
            }
        }
        dropped.retain(|principal, _| !stays.contains(principal.as_str()));
        if dropped.is_empty() {
            return Ok(kept);
        }
        if ids.is_empty() {
            tracing::warn!(org = %org, "org listing: GitHub listed no members; the org's rows are kept until the next listing");
            return Err(Undecided::EmptyListing);
        }
        for (principal, who) in dropped {
            let gone = self.is_gone(org, connections, &who.accounts, checks).await
                && left_org
                    .left(org, &principal, &who.provider, FoundBy::Listing, seen)
                    .await;
            if !gone {
                kept.extend(who.accounts.into_iter().map(|(id, _)| id));
            }
        }
        Ok(kept)
    }

    /// Whether GitHub says, for each of a person's `accounts` and through each of
    /// the org's `connections`, that they are not a member. `false` also when it
    /// does not say, or there are no `checks` left. An account GitHub has no
    /// more is asked about under the login it had.
    async fn is_gone(
        &self,
        org: &str,
        connections: &[ForgeConnection],
        accounts: &[(String, String)],
        checks: &mut LeaverChecks,
    ) -> bool {
        for (id, login) in accounts {
            for c in connections {
                if checks.left == 0 || tokio::time::Instant::now() >= checks.until {
                    tracing::info!(org = %org, login = %login, "org listing: the listing left a person out; they are asked about at the next one");
                    return false;
                }
                checks.left -= 1;
                let asked = async {
                    let adapter = self.adapters.adapter_for_connection(c).await?;
                    let now = adapter.login_of(id).await?;
                    let login = now.as_deref().unwrap_or(login);
                    let account = c.account_login.as_deref().unwrap_or(org);
                    adapter.is_org_member(account, login, c.account_id).await
                };
                match tokio::time::timeout(CHECK_TIMEOUT, asked).await {
                    Ok(Ok(false)) => {}
                    Ok(Ok(true)) => {
                        tracing::info!(org = %org, login = %login, "org listing: the listing left out a person GitHub says is a member; they keep what they have");
                        return false;
                    }
                    Ok(Err(e)) => {
                        if matches!(e, ForgeError::RateLimited { .. }) {
                            checks.left = 0;
                            checks.rate_limited = true;
                        }
                        tracing::warn!(org = %org, login = %login, error = %e, "org listing: GitHub did not say whether a person it left out is a member; they keep what they have until the next listing");
                        return false;
                    }
                    // Most likely waiting out a rate limit: no more in this pass.
                    Err(_) => {
                        checks.left = 0;
                        tracing::warn!(org = %org, login = %login, "org listing: no answer whether a person GitHub left out is a member; they keep what they have until the next listing");
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Note whether `org`'s members could be checked. What the Members page
    /// says is not worth a failed pass.
    async fn note(&self, org: &str, failed_at: Option<i64>) {
        if let Err(e) = self.connections.note_members_checked(org, failed_at).await {
            tracing::warn!(org = %org, error = %e, "org listing: could not note whether the org's members are checked");
        }
    }

    /// Whether the server cannot make a call through one of `connections`.
    async fn unusable(&self, connections: &[ForgeConnection]) -> bool {
        for c in connections {
            if self.adapters.adapter_for_connection(c).await.is_err() {
                return true;
            }
        }
        false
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

/// The GitHub orgs on each host, with the connections that serve each.
fn github_hosts(
    all: Vec<ForgeConnection>,
) -> BTreeMap<String, BTreeMap<String, Vec<ForgeConnection>>> {
    let mut hosts: BTreeMap<String, BTreeMap<String, Vec<ForgeConnection>>> = BTreeMap::new();
    for c in all {
        if c.kind != ForgeKind::GitHub {
            continue;
        }
        let Some(org) = c.org.clone() else {
            continue;
        };
        hosts
            .entry(c.base_url.trim_end_matches('/').to_string())
            .or_default()
            .entry(org)
            .or_default()
            .push(c);
    }
    hosts
}
