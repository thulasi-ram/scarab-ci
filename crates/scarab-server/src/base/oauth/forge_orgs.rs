//! Which orgs a person belongs to, as their forge reports it at sign-in
//! (git-bug 205c39b).
//!
//! At each sign-in through a provider whose identities are accounts on a
//! forge (its `forge_url`), the server checks the person against each
//! Scarab org whose connection is on that forge, and records one membership
//! for each org they are in. The record lists the person on the org's
//! Members page; it grants nothing, since roles come only from bindings.
//! When the forge says someone with a row is not a member, they left: what
//! a forge import gave them in the org is taken away before the row goes
//! ([`super::left_org`]).
//!
//! How each forge is asked:
//!
//! - **GitHub**: each connection's own GitHub App installation token asks
//!   `GET /orgs/{org}/members/{login}` with the login the sign-in just
//!   verified (GitHub has no form of this call that takes an account id).
//!   The App needs the Organization permission Members: read. The person's
//!   own token is not used, so the login provider needs no extra scope.
//!   The org is asked about under the login its installation names now
//!   (`GET /app/installations/{id}`), so a renamed org is asked about under
//!   its new name before any delivery says so. GitHub answers `404` for an
//!   org name it no longer knows as well as for a non-member, so a `404`
//!   counts as "not a member" only when the org still answers under that
//!   name with the connection's account id (`GET /orgs/{org}`); otherwise
//!   the org is unknown for this sign-in.
//! - **Forgejo** `GET /api/v1/user/orgs` with the person's own token: an
//!   OAuth2 token carries the person's full rights, so no scope is needed.
//!   The list is read to an empty page; one that does not end within
//!   [`MAX_PAGES`] is no answer.
//!   An org it lists is matched to a connection by the account's immutable
//!   id, which the connection records from the forge with its own
//!   credential ([`super::forge_account`]); a connection that has not
//!   recorded it yet reads it first. Renaming the org on Forgejo changes
//!   nothing: the person is still listed in an org with that id. When the id
//!   cannot be read (the forge does not answer the connection's credential),
//!   an org listed under the connection's login is a member, and a login
//!   not listed is no answer (the org may have been renamed): the row is
//!   kept, nothing is taken away, and the next sign-in asks again.
//!
//! Each connection is asked by its own kind, so one forge URL served by
//! both kinds asks both.
//!
//! A connection that serves the person's own account counts without asking
//! only when the connection knows the account's id and it is the person's:
//! a login can pass to someone else after a rename, an id cannot. A GitHub
//! connection without the id asks GitHub, which says `404` for a user
//! account; a Forgejo one reads the id first (a user account's too), and
//! without it does not list the person's own account.
//!
//! An org the forge did not answer for (a `403` because the installation
//! has not approved Members: read, a redirect, an error, no answer within
//! [`DEADLINE`]) keeps its earlier row with its earlier `seen_at`, and a
//! sign-in is never refused over it: membership never decides whether
//! someone may sign in.
//!
//! Of an org only a sign-in checks (Forgejo, a connection in token mode, an
//! App connection with no installation recorded) the sign-in also notes
//! whether the check works ([`ForgeConnectionStore::note_members_checked`]),
//! which the org's Members page shows. Only the connection or the forge
//! decides that, never the person's own token or login ([`Check`]).
//!
//! A forge host with more than [`SIGN_IN_CHECKS_UP_TO`](super::member_checks::SIGN_IN_CHECKS_UP_TO) GitHub org
//! connections is listed in the background instead (git-bug 14e1dd0, see
//! [`super::org_listing`]): a sign-in there asks GitHub nothing, and keeps
//! the person's rows for those orgs as they are, unless the person has no
//! row for any of them yet. Then it asks as above, so a new member is
//! listed at once. An org there that the listing cannot serve (a token-mode
//! connection, or an App connection with no installation recorded beside
//! one that has it) is asked about at every sign-in, so someone who left it
//! does not keep its row.
//!
//! An org whose members nothing can check (a GitHub App connection with no
//! installation recorded, [`members_unchecked`]) fails closed on any host:
//! a sign-in counts the person as not a member, so their row goes, unless
//! the connection serves their own account. The listing pass removes the
//! rows of such an org for people who do not sign in, and warns once
//! naming it; a sign-in does not warn.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use scarab_forge::{ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind};
use scarab_identity::{IdentityStore, ProviderIdentity};

use super::forge_account::{record_forgejo_account, AccountProof};
use super::left_org::{FoundBy, LeftOrg};
use super::member_checks::{busy_host, listing_serves, members_unchecked};

/// Pages asked for at most. A list not ended by an empty page within them
/// is no answer: an org past them would read as left.
const MAX_PAGES: u32 = 10;

/// The page size asked of `GET /api/v1/user/orgs`. Forgejo may put fewer
/// on a page (its `[api] MAX_RESPONSE_ITEMS`), so only an empty page ends
/// the list.
const FORGEJO_PAGE: usize = 50;

/// The longest a sign-in waits for the forge's answers.
const DEADLINE: Duration = Duration::from_secs(15);

/// How long a connection whose account could not be proved is not tried
/// again at sign-ins: a sign-in with an unreadable or unprovable connection
/// otherwise repeats the proof's reads every time. An admin's re-sync does
/// not go through it.
const UNPROVEN_FOR_MS: i64 = 60_000;

/// GitHub orgs checked at once.
const CONCURRENT_CHECKS: usize = 8;

/// What one connection said about the person and its org.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    Member,
    NotMember,
    /// Nothing can check the org's members ([`members_unchecked`]): counted
    /// as not a member, but not an answer that they left.
    Unchecked,
}

/// What a sign-in shows about the check of one connection's org, whoever
/// signs in. Of an org's connections the greatest counts: while one of them
/// does not answer, nobody is taken as having left the org.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Check {
    /// Nothing: no call was made, or what failed is the person's own token or
    /// login, a rate limit, or the time all checks share.
    Silent,
    /// Nothing can check the org through it ([`members_unchecked`]).
    Impossible,
    /// The forge answered.
    Answered,
    /// The connection has no working credential, or the forge failed.
    Failed,
}

/// What one connection answered.
struct Answer {
    org: String,
    /// `Err`: the forge did not say, and why.
    said: Result<Said, String>,
    check: Check,
}

/// Why the forge did not say, and what that shows about the check.
type Unsaid = (Check, String);

/// One GitHub org's check.
type GithubCheck<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = Answer> + Send + 'a>>;

/// One forge org the person is a member of, as Forgejo lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ForgeOrg {
    /// The forge's immutable id of the org account.
    id: Option<u64>,
    /// Its login (a Forgejo `name`).
    login: String,
}

/// What the proof of a connection's account depends on, so a connection
/// pointed at another org is tried at once.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ProofKey {
    connection: String,
    org: Option<String>,
    account_login: Option<String>,
}

/// A person who signed in through a forge account.
pub(crate) struct SignedIn<'a> {
    pub(crate) account: &'a ProviderIdentity,
    pub(crate) principal: &'a str,
    /// The person's own access token, when the forge gave one.
    pub(crate) token: Option<&'a str>,
}

/// Records, at each sign-in, the Scarab orgs a person belongs to through
/// their forge account.
pub(crate) struct ForgeOrgMemberships {
    connections: Arc<dyn ForgeConnectionStore>,
    /// The adapter of each connection, which asks GitHub with that
    /// connection's installation token.
    adapters: Arc<dyn ForgeAdapters>,
    /// Asks Forgejo with the person's own token.
    http: reqwest::Client,
    /// Connections whose account was just tried and not proved, until when
    /// (unix ms), with why.
    unproven: std::sync::Mutex<BTreeMap<ProofKey, (i64, String)>>,
}

impl ForgeOrgMemberships {
    pub(crate) fn new(
        connections: Arc<dyn ForgeConnectionStore>,
        adapters: Arc<dyn ForgeAdapters>,
    ) -> Self {
        Self {
            connections,
            adapters,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .redirect(super::no_redirect_to_plain_http())
                .build()
                .expect("build the forge org HTTP client"),
            unproven: std::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Check which orgs on the forge at `forge_url` the account of
    /// `signed_in` belongs to, and
    /// replace what is recorded for that Principal and provider. An org the
    /// forge did not answer for keeps its row. Every failure is logged.
    pub(crate) async fn record(
        &self,
        identities: &dyn IdentityStore,
        left_org: Option<&LeftOrg>,
        forge_url: &str,
        signed_in: SignedIn<'_>,
        now_ms: i64,
    ) {
        let SignedIn {
            account,
            principal,
            token,
        } = signed_in;
        let served = match self.connections.list_connections().await {
            Ok(all) => serving(all, forge_url),
            Err(e) => {
                tracing::warn!(provider = %account.provider, error = %e, "sign-in: could not list connections to record org memberships");
                return;
            }
        };
        let mut of_org: BTreeMap<String, Vec<ForgeConnection>> = BTreeMap::new();
        for c in &served {
            if let Some(org) = &c.org {
                of_org.entry(org.clone()).or_default().push(c.clone());
            }
        }
        let (mut github, forgejo): (Vec<ForgeConnection>, Vec<ForgeConnection>) = served
            .into_iter()
            .partition(|c| c.kind == ForgeKind::GitHub);
        // On a host listed in the background, a person it already lists
        // somewhere is not asked about the orgs it lists; their rows stay as
        // the listing left them, except one for their own account, which
        // costs no call. An org the listing cannot serve is asked about.
        let listed = match self
            .listed_in_background(identities, &github, account, principal)
            .await
        {
            Some(served) => {
                let (asked, listed): (Vec<ForgeConnection>, Vec<ForgeConnection>) =
                    github.into_iter().partition(|c| {
                        serves_own_account(c, account)
                            || c.org.as_ref().is_none_or(|o| !served.contains(o))
                    });
                github = asked;
                listed.into_iter().filter_map(|c| c.org).collect()
            }
            None => Vec::new(),
        };
        let deadline = tokio::time::Instant::now() + DEADLINE;
        let (github, forgejo) = tokio::join!(
            self.github(&github, account, deadline),
            self.forgejo(&forgejo, forge_url, account, token, deadline, now_ms),
        );
        let mut verdicts = Verdicts::default();
        let mut checks: BTreeMap<String, Check> = BTreeMap::new();
        for a in github.into_iter().chain(forgejo) {
            let check = checks.entry(a.org.clone()).or_insert(Check::Silent);
            *check = a.check.max(*check);
            verdicts.add(a.org, a.said);
        }
        verdicts.settle();
        for (org, why) in &verdicts.unknown {
            tracing::warn!(provider = %account.provider, org = %org, error = %why, "sign-in: the forge did not say whether the person is a member of the org; its membership row left as it was");
        }
        self.note_checks(&of_org, checks, now_ms).await;
        let mut kept: Vec<String> = verdicts.unknown.into_keys().collect();
        kept.extend(listed);
        if let Some(left_org) = left_org {
            for org in &verdicts.not_members {
                if !self
                    .took_away(identities, left_org, org, account, principal, now_ms)
                    .await
                {
                    kept.push(org.clone());
                }
            }
        }
        if let Err(e) = identities
            .replace_forge_org_memberships(
                principal,
                &account.provider,
                &verdicts.members,
                &kept,
                now_ms,
            )
            .await
        {
            tracing::warn!(provider = %account.provider, error = %e, "sign-in: could not record org memberships");
        }
    }

    /// Note what this sign-in showed about the check of each org in `of_org`
    /// the background listing does not serve.
    async fn note_checks(
        &self,
        of_org: &BTreeMap<String, Vec<ForgeConnection>>,
        checks: BTreeMap<String, Check>,
        now_ms: i64,
    ) {
        for (org, check) in checks {
            let failed_at = match check {
                Check::Silent => continue,
                Check::Answered => None,
                Check::Impossible | Check::Failed => Some(now_ms),
            };
            let connections = of_org.get(&org).map(Vec::as_slice).unwrap_or_default();
            if listing_serves(self.adapters.as_ref(), connections).await {
                continue;
            }
            if let Err(e) = self.connections.note_members_checked(&org, failed_at).await {
                tracing::warn!(org = %org, error = %e, "sign-in: could not note whether the org's members are checked");
            }
        }
    }

    /// The forge said `principal` is not a member of `org`. When they had a
    /// row for it through `account`'s provider and none through another,
    /// they left: take away what they held there ([`LeftOrg`]). `false`
    /// when that failed, or the rows could not be read; the row is then
    /// kept, so the next sign-in tries again.
    async fn took_away(
        &self,
        identities: &dyn IdentityStore,
        left_org: &LeftOrg,
        org: &str,
        account: &ProviderIdentity,
        principal: &str,
        now_ms: i64,
    ) -> bool {
        let rows = match identities.forge_org_memberships(org).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(provider = %account.provider, org = %org, error = %e, "sign-in: could not read the org's membership rows; the person's row kept");
                return false;
            }
        };
        let theirs: Vec<_> = rows.iter().filter(|r| r.principal == principal).collect();
        let had = theirs.iter().any(|r| r.provider == account.provider);
        let elsewhere = theirs.iter().any(|r| r.provider != account.provider);
        if !had || elsewhere {
            return true;
        }
        left_org
            .left(org, principal, &account.provider, FoundBy::SignIn, now_ms)
            .await
    }

    /// The GitHub orgs in `github`, all on one host, that are listed in the
    /// background for this sign-in, or `None` when the sign-in asks about
    /// every org. There must be more than [`SIGN_IN_CHECKS_UP_TO`](super::member_checks::SIGN_IN_CHECKS_UP_TO)
    /// connections; the orgs are those the listing can serve
    /// ([`listing_serves`]); and `principal` must already have a row for one
    /// of them through `account`'s provider. A failed read counts as no row,
    /// so the sign-in asks.
    async fn listed_in_background(
        &self,
        identities: &dyn IdentityStore,
        github: &[ForgeConnection],
        account: &ProviderIdentity,
        principal: &str,
    ) -> Option<BTreeSet<String>> {
        if !busy_host(github.len()) {
            return None;
        }
        let mut by_org: BTreeMap<String, Vec<ForgeConnection>> = BTreeMap::new();
        for c in github {
            if let Some(org) = &c.org {
                by_org.entry(org.clone()).or_default().push(c.clone());
            }
        }
        let mut served = BTreeSet::new();
        for (org, connections) in by_org {
            if listing_serves(self.adapters.as_ref(), &connections).await {
                served.insert(org);
            }
        }
        let orgs: Vec<String> = served.iter().cloned().collect();
        if orgs.is_empty() {
            return None;
        }
        match identities
            .has_forge_org_membership(principal, &account.provider, &orgs)
            .await
        {
            Ok(true) => Some(served),
            Ok(false) => None,
            Err(e) => {
                tracing::warn!(provider = %account.provider, error = %e, "sign-in: could not read the person's org memberships; asking the forge");
                None
            }
        }
    }

    /// Check `account` against every GitHub connection in `served`, each
    /// with its own installation token, a few at once, all by `deadline`.
    /// A connection whose members nothing can check answers "not a member".
    async fn github(
        &self,
        served: &[ForgeConnection],
        account: &ProviderIdentity,
        deadline: tokio::time::Instant,
    ) -> Vec<Answer> {
        let login = github_login(&account.handle);
        let mut checks: Vec<GithubCheck<'_>> = Vec::new();
        for c in served {
            let Some(org) = c.org.clone() else {
                continue;
            };
            checks.push(Box::pin(async move {
                let answer = if serves_own_account(c, account) {
                    Ok((Said::Member, Check::Silent))
                } else if members_unchecked(self.adapters.as_ref(), c).await {
                    // Fails closed: no installation, no answer ever.
                    Ok((Said::Unchecked, Check::Impossible))
                } else if let Some(login) = login {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    match tokio::time::timeout_at(deadline, self.github_member(c, &org, login))
                        .await
                    {
                        Ok(answer) => answer.map(|member| (said(member), Check::Answered)),
                        // One that began late may only have waited for others.
                        Err(_) if left < DEADLINE / 2 => Err((Check::Silent, no_answer())),
                        Err(_) => Err((Check::Failed, no_answer())),
                    }
                } else {
                    let why = "the sign-in carried no GitHub login".to_string();
                    Err((Check::Silent, why))
                };
                let (said, check) = match answer {
                    Ok((said, check)) => (Ok(said), check),
                    Err((check, why)) => (Err(why), check),
                };
                Answer { org, said, check }
            }));
        }
        futures::stream::iter(checks)
            .buffer_unordered(CONCURRENT_CHECKS)
            .collect()
            .await
    }

    /// Check `account` against every Forgejo connection in `served`, from
    /// one listing of the person's orgs made with their own `token` by
    /// `deadline`. Without an answer every one of those orgs is unknown,
    /// except one whose connection serves the person's own account. A
    /// connection that has not recorded its account's id yet reads it first,
    /// with its own credential ([`record_forgejo_account`]).
    async fn forgejo(
        &self,
        served: &[ForgeConnection],
        forge_url: &str,
        account: &ProviderIdentity,
        token: Option<&str>,
        deadline: tokio::time::Instant,
        now_ms: i64,
    ) -> Vec<Answer> {
        if served.is_empty() {
            return Vec::new();
        }
        let listing = async {
            match token {
                None => Err((
                    Check::Silent,
                    "the provider issued no access token to list the person's Forgejo orgs"
                        .to_string(),
                )),
                Some(token) => {
                    match tokio::time::timeout_at(
                        deadline,
                        self.forgejo_user_orgs(forge_url, token),
                    )
                    .await
                    {
                        Ok(listed) => listed,
                        Err(_) => Err((Check::Failed, no_answer())),
                    }
                }
            }
        };
        let (listed, served) =
            tokio::join!(listing, self.forgejo_accounts(served, deadline, now_ms));
        served
            .into_iter()
            .filter_map(|(c, unread)| {
                let org = c.org.clone()?;
                let own = serves_own_account(&c, account);
                let said = match &listed {
                    _ if own => Ok(Said::Member),
                    Ok(orgs) => in_listed_org(&c, &org, orgs, unread.as_deref()),
                    Err((_, why)) => Err(why.clone()),
                };
                let check = match &listed {
                    _ if own => Check::Silent,
                    // Without its account's id nobody is taken as having left.
                    _ if unread.is_some() => Check::Failed,
                    Ok(_) => Check::Answered,
                    Err((check, _)) => *check,
                };
                Some(Answer { org, said, check })
            })
            .collect()
    }

    /// Each Forgejo connection in `served`, with the account id it has
    /// recorded, read now ([`record_forgejo_account`]) when it had none. A
    /// connection whose id is still unknown comes with why.
    async fn forgejo_accounts(
        &self,
        served: &[ForgeConnection],
        deadline: tokio::time::Instant,
        now_ms: i64,
    ) -> Vec<(ForgeConnection, Option<String>)> {
        let reads = served.iter().map(|c| async move {
            if c.account_id.is_some() || c.org.is_none() {
                return (c.clone(), None);
            }
            let key = ProofKey {
                connection: c.id.clone(),
                org: c.org.clone(),
                account_login: c.account_login.clone(),
            };
            if let Some((_, why)) = self
                .unproven
                .lock()
                .unwrap()
                .get(&key)
                .filter(|(until, _)| now_ms < *until)
            {
                return (c.clone(), Some(why.clone()));
            }
            let read = async {
                let adapter = self
                    .adapters
                    .adapter_for_connection(c)
                    .await
                    .map_err(|e| format!("no adapter for the connection: {e}"))?;
                record_forgejo_account(
                    self.connections.as_ref(),
                    adapter.as_ref(),
                    c,
                    AccountProof::OwnsABoundRepository,
                )
                .await
            };
            let read = match tokio::time::timeout_at(deadline, read).await {
                Ok(read) => read,
                Err(_) => Err(no_answer()),
            };
            {
                let mut unproven = self.unproven.lock().unwrap();
                match &read {
                    Err(why) => {
                        unproven.insert(key, (now_ms + UNPROVEN_FOR_MS, why.clone()));
                    }
                    Ok(_) => {
                        unproven.remove(&key);
                    }
                }
            }
            match read {
                Ok(Some(id)) => (
                    ForgeConnection {
                        account_id: Some(id),
                        ..c.clone()
                    },
                    None,
                ),
                Ok(None) => (c.clone(), Some("the connection serves no org".into())),
                Err(why) => (c.clone(), Some(why)),
            }
        });
        futures::future::join_all(reads).await
    }

    /// Ask GitHub, with connection `c`'s installation token, whether
    /// `login` is a member of the account it serves.
    async fn github_member(
        &self,
        c: &ForgeConnection,
        org: &str,
        login: &str,
    ) -> Result<bool, Unsaid> {
        let adapter = self
            .adapters
            .adapter_for_connection(c)
            .await
            .map_err(|e| (Check::Failed, e.to_string()))?;
        // The account's login as the last installation delivery recorded
        // it, else the org's name; the adapter asks under the login the
        // installation has now, and confirms a 404 is about the member.
        let account = c.account_login.as_deref().unwrap_or(org);
        adapter
            .is_org_member(account, login, c.account_id)
            .await
            .map_err(|e| {
                let check = match e {
                    ForgeError::RateLimited { .. } => Check::Silent,
                    _ => Check::Failed,
                };
                (check, e.to_string())
            })
    }

    /// Every Forgejo org the token's owner is a member of, page by page to
    /// an empty page. A short page is not the end: Forgejo caps a page at
    /// its `MAX_RESPONSE_ITEMS`, which may be under [`FORGEJO_PAGE`]. A list
    /// with no empty page within [`MAX_PAGES`] is an `Err`, since an org cut
    /// off would read as one the person left.
    async fn forgejo_user_orgs(
        &self,
        forge_url: &str,
        token: &str,
    ) -> Result<Vec<ForgeOrg>, Unsaid> {
        let base = forge_url.trim_end_matches('/');
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let resp = self
                .http
                .get(format!(
                    "{base}/api/v1/user/orgs?limit={FORGEJO_PAGE}&page={page}"
                ))
                .header(reqwest::header::ACCEPT, "application/json")
                .header(reqwest::header::USER_AGENT, "scarab")
                .bearer_auth(token)
                .send()
                .await
                .map_err(|e| (Check::Failed, format!("request: {}", e.without_url())))?;
            let status = resp.status();
            if !status.is_success() {
                // A refusal is about the person's token.
                let check = if status.is_client_error() {
                    Check::Silent
                } else {
                    Check::Failed
                };
                return Err((check, format!("the forge answered {status}")));
            }
            let body = super::read_json(resp)
                .await
                .map_err(|e| (Check::Failed, format!("body: {e}")))?;
            let body = body
                .as_array()
                .ok_or_else(|| (Check::Failed, "body: not a list".to_string()))?;
            if body.is_empty() {
                return Ok(out);
            }
            out.extend(body.iter().filter_map(forge_org));
        }
        Err((
            Check::Silent,
            format!("the person's orgs did not end within {MAX_PAGES} pages"),
        ))
    }
}

/// Why a call cut off at [`DEADLINE`] says nothing.
fn no_answer() -> String {
    format!("no answer within {}s", DEADLINE.as_secs())
}

/// A membership check's answer as [`Said`].
fn said(member: bool) -> Said {
    if member {
        Said::Member
    } else {
        Said::NotMember
    }
}

/// What a sign-in learned: the orgs the person is in, the orgs the forge
/// said they are not in, and the orgs the forge did not answer for, with
/// why.
#[derive(Debug, Default)]
struct Verdicts {
    members: Vec<String>,
    not_members: BTreeSet<String>,
    unknown: BTreeMap<String, String>,
}

impl Verdicts {
    /// One connection's answer for `org`. Several connections can serve one
    /// org: one that says member is enough.
    fn add(&mut self, org: String, answer: Result<Said, String>) {
        match answer {
            Ok(Said::Member) => {
                if !self.members.contains(&org) {
                    self.members.push(org);
                }
            }
            Ok(Said::NotMember) => {
                self.not_members.insert(org);
            }
            Ok(Said::Unchecked) => {}
            Err(why) => {
                self.unknown.entry(org).or_insert(why);
            }
        }
    }

    /// An org another connection answered "member" for is not unknown, and
    /// the person has not left an org a connection said they are in or did
    /// not answer for.
    fn settle(&mut self) {
        let members = &self.members;
        self.unknown.retain(|org, _| !members.contains(org));
        let unknown = &self.unknown;
        self.not_members
            .retain(|org| !members.contains(org) && !unknown.contains_key(org));
    }
}

/// `handle` when it is a GitHub login. A sign-in whose userinfo had no
/// `login` carries an email there, or nothing. Logins may hold `_` (an
/// Enterprise Managed User's `handle_shortcode`); the adapter encodes the
/// path, so nothing else is screened.
fn github_login(handle: &str) -> Option<&str> {
    (!handle.is_empty() && !handle.contains('@')).then_some(handle)
}

/// An org as Forgejo (`id`, `name`, older `username`) lists it.
fn forge_org(v: &serde_json::Value) -> Option<ForgeOrg> {
    let login = ["login", "name", "username"]
        .iter()
        .find_map(|k| v.get(k).and_then(|s| s.as_str()).filter(|s| !s.is_empty()))?;
    Some(ForgeOrg {
        id: v.get("id").and_then(serde_json::Value::as_u64),
        login: login.to_string(),
    })
}

/// The connections that serve an org on the forge at `forge_url`.
fn serving(all: Vec<ForgeConnection>, forge_url: &str) -> Vec<ForgeConnection> {
    let forge_url = forge_url.trim_end_matches('/');
    all.into_iter()
        .filter(|c| c.org.is_some() && c.base_url.trim_end_matches('/') == forge_url)
        .collect()
}

/// Connection `c` serves the person's own forge account: its account id is
/// known and is the person's. A login is never enough: after a rename
/// someone else can hold it.
fn serves_own_account(c: &ForgeConnection, account: &ProviderIdentity) -> bool {
    c.account_id
        .is_some_and(|id| account.external_id == id.to_string())
}

/// What the forge `orgs` Forgejo listed for the person say about Scarab org
/// `org`, served by connection `c`. With the account id the connection
/// recorded, the person is a member when one of the orgs has that id, and
/// not one otherwise: a rename does not change the id. Without it (the forge
/// could not be read for it, `unread` says why), an org listed under the
/// connection's login (or the org's name when no login is recorded) is a
/// member, and a login not listed is no answer: the org may have been
/// renamed, so nobody is taken as having left it.
fn in_listed_org(
    c: &ForgeConnection,
    org: &str,
    orgs: &[ForgeOrg],
    unread: Option<&str>,
) -> Result<Said, String> {
    if let Some(id) = c.account_id {
        return Ok(said(orgs.iter().any(|o| o.id == Some(id))));
    }
    let login = c.account_login.as_deref().unwrap_or(org);
    if orgs.iter().any(|o| o.login.eq_ignore_ascii_case(login)) {
        return Ok(Said::Member);
    }
    Err(format!(
        "the connection has not recorded the id of the Forgejo account `{login}` ({}), and \
         the person's orgs do not list that login; a rename looks the same, so it is not \
         taken as leaving",
        unread.unwrap_or("not read yet")
    ))
}
