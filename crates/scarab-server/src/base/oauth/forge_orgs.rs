//! Which orgs a person belongs to, as their forge reports it at sign-in
//! (git-bug 205c39b).
//!
//! At each sign-in through a provider whose identities are accounts on a
//! forge (its `forge_url`), the server checks the person against each
//! Scarab org whose connection is on that forge, and records one membership
//! for each org they are in. The record lists the person on the org's
//! Members page; it grants nothing, since roles come only from bindings.
//!
//! How each forge is asked:
//!
//! - **GitHub**: each connection's own GitHub App installation token asks
//!   `GET /orgs/{org}/members/{login}` with the login the sign-in just
//!   verified (GitHub has no form of this call that takes an account id).
//!   The App needs the Organization permission Members: read. The person's
//!   own token is not used, so the login provider needs no extra scope.
//! - **Forgejo** `GET /api/v1/user/orgs` with the person's own token: an
//!   OAuth2 token carries the person's full rights, so no scope is needed.
//!
//! A connection that serves the person's own account counts without asking.
//!
//! An org the forge did not answer for (a `403` because the installation
//! has not approved Members: read, a redirect, an error, no answer within
//! [`DEADLINE`]) keeps its earlier row, and a sign-in is never refused over
//! it: membership never decides whether someone may sign in.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use scarab_forge::{ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{IdentityStore, ProviderIdentity};

/// Pages asked for at most. 10 pages of 50 Forgejo orgs is far more than
/// one person belongs to.
const MAX_PAGES: u32 = 10;

/// Forgejo's page size for `GET /api/v1/user/orgs`.
const FORGEJO_PAGE: usize = 50;

/// The longest a sign-in waits for the forge's answers.
const DEADLINE: Duration = Duration::from_secs(15);

/// GitHub orgs checked at once.
const CONCURRENT_CHECKS: usize = 8;

/// One GitHub org's check: the org, and whether the person is a member
/// (`Err`: GitHub did not say, and why).
type GithubCheck<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = (String, Result<bool, String>)> + Send + 'a>,
>;

/// One forge org the person is a member of, as Forgejo lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ForgeOrg {
    /// The forge's immutable id of the org account.
    id: Option<u64>,
    /// Its login (a Forgejo `name`).
    login: String,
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
                .build()
                .expect("build the forge org HTTP client"),
        }
    }

    /// Check which orgs on the forge at `forge_url` `account` (signed in as
    /// Principal `principal`, with the person's own `token`) belongs to, and
    /// replace what is recorded for that Principal and provider. An org the
    /// forge did not answer for keeps its row. Every failure is logged.
    pub(crate) async fn record(
        &self,
        identities: &dyn IdentityStore,
        forge_url: &str,
        account: &ProviderIdentity,
        principal: &str,
        token: Option<&str>,
        now_ms: i64,
    ) {
        let served = match self.connections.list_connections().await {
            Ok(all) => serving(all, forge_url),
            Err(e) => {
                tracing::warn!(provider = %account.provider, error = %e, "sign-in: could not list connections to record org memberships");
                return;
            }
        };
        let verdicts = match served.first().map(|c| c.kind) {
            // No org is served on this forge: nothing to ask it.
            None => Verdicts::default(),
            Some(ForgeKind::GitHub) => self.github(&served, account).await,
            Some(ForgeKind::Forgejo) => {
                let Some(token) = token else {
                    tracing::warn!(provider = %account.provider, "sign-in: the provider issued no access token to list the person's Forgejo orgs; org memberships left as they were");
                    return;
                };
                match tokio::time::timeout(DEADLINE, self.forgejo_user_orgs(forge_url, token)).await
                {
                    Ok(Ok(found)) => Verdicts::all_answered(member_of(&served, account, &found)),
                    Ok(Err(why)) => {
                        tracing::warn!(provider = %account.provider, error = %why, "sign-in: the forge did not list the person's orgs; org memberships left as they were");
                        return;
                    }
                    Err(_) => {
                        tracing::warn!(provider = %account.provider, "sign-in: the forge took too long to list the person's orgs; org memberships left as they were");
                        return;
                    }
                }
            }
        };
        for (org, why) in &verdicts.unknown {
            tracing::warn!(provider = %account.provider, org = %org, error = %why, "sign-in: GitHub did not say whether the person is a member of the org; its membership row left as it was");
        }
        let kept: Vec<String> = verdicts.unknown.into_keys().collect();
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

    /// Check `account` against every GitHub connection in `served`, each
    /// with its own installation token, a few at once, all within
    /// [`DEADLINE`].
    async fn github(&self, served: &[ForgeConnection], account: &ProviderIdentity) -> Verdicts {
        let deadline = tokio::time::Instant::now() + DEADLINE;
        let login = github_login(&account.handle);
        let mut checks: Vec<GithubCheck<'_>> = Vec::new();
        for c in served {
            let Some(org) = c.org.clone() else {
                continue;
            };
            checks.push(Box::pin(async move {
                let answer = if serves_own_account(c, &org, account) {
                    Ok(true)
                } else if let Some(login) = login {
                    match tokio::time::timeout_at(deadline, self.github_member(c, &org, login))
                        .await
                    {
                        Ok(answer) => answer,
                        Err(_) => Err(format!("no answer within {}s", DEADLINE.as_secs())),
                    }
                } else {
                    Err("the sign-in carried no GitHub login".to_string())
                };
                (org, answer)
            }));
        }
        let answers: Vec<(String, Result<bool, String>)> = futures::stream::iter(checks)
            .buffer_unordered(CONCURRENT_CHECKS)
            .collect()
            .await;
        let mut verdicts = Verdicts::default();
        for (org, answer) in answers {
            verdicts.add(org, answer);
        }
        verdicts.settle();
        verdicts
    }

    /// Ask GitHub, with connection `c`'s installation token, whether
    /// `login` is a member of the account it serves.
    async fn github_member(
        &self,
        c: &ForgeConnection,
        org: &str,
        login: &str,
    ) -> Result<bool, String> {
        let adapter = self
            .adapters
            .adapter_for_connection(c)
            .await
            .map_err(|e| e.to_string())?;
        // The account's current login, kept up to date by installation
        // deliveries; the org's name is the login it had when assigned.
        let account = c.account_login.as_deref().unwrap_or(org);
        adapter
            .is_org_member(account, login)
            .await
            .map_err(|e| e.to_string())
    }

    /// Every Forgejo org the token's owner is a member of, page by page.
    async fn forgejo_user_orgs(
        &self,
        forge_url: &str,
        token: &str,
    ) -> Result<Vec<ForgeOrg>, String> {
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
                .map_err(|e| format!("request: {e}"))?;
            let status = resp.status();
            if !status.is_success() {
                return Err(format!("the forge answered {status}"));
            }
            let body: Vec<serde_json::Value> =
                resp.json().await.map_err(|e| format!("body: {e}"))?;
            let n = body.len();
            out.extend(body.iter().filter_map(forge_org));
            if n < FORGEJO_PAGE {
                return Ok(out);
            }
        }
        Ok(out)
    }
}

/// What a sign-in learned: the orgs the person is in, and the orgs the
/// forge did not answer for, with why.
#[derive(Debug, Default)]
struct Verdicts {
    members: Vec<String>,
    unknown: BTreeMap<String, String>,
}

impl Verdicts {
    /// Every served org answered: the person is in `members` and in no other.
    fn all_answered(members: Vec<String>) -> Self {
        Self {
            members,
            unknown: BTreeMap::new(),
        }
    }

    /// One connection's answer for `org`. Several connections can serve one
    /// org: one that says member is enough.
    fn add(&mut self, org: String, answer: Result<bool, String>) {
        match answer {
            Ok(true) => {
                if !self.members.contains(&org) {
                    self.members.push(org);
                }
            }
            Ok(false) => {}
            Err(why) => {
                self.unknown.entry(org).or_insert(why);
            }
        }
    }

    /// An org another connection answered "member" for is not unknown.
    fn settle(&mut self) {
        let members = &self.members;
        self.unknown.retain(|org, _| !members.contains(org));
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

/// Connection `c` (serving Scarab org `org`) serves the person's own forge
/// account. A connection whose account id is known is matched by id, which
/// a rename cannot change. One whose id is not known (a Forgejo connection,
/// a GitHub row from before ids were recorded) is matched by the account's
/// login, else by the org's name, which on a forge is the owner's login.
fn serves_own_account(c: &ForgeConnection, org: &str, account: &ProviderIdentity) -> bool {
    match c.account_id {
        Some(id) => account.external_id == id.to_string(),
        None => account
            .handle
            .eq_ignore_ascii_case(c.account_login.as_deref().unwrap_or(org)),
    }
}

/// The Scarab orgs `account` belongs to, given the forge `orgs` the person
/// is a member of: those whose connection serves one of those accounts, or
/// the person's own. Matched by account id when the connection knows it,
/// else by login, as in [`serves_own_account`].
fn member_of(
    served: &[ForgeConnection],
    account: &ProviderIdentity,
    orgs: &[ForgeOrg],
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for c in served {
        let Some(org) = c.org.as_deref() else {
            continue;
        };
        let in_org = match c.account_id {
            Some(id) => orgs.iter().any(|o| o.id == Some(id)),
            None => {
                let login = c.account_login.as_deref().unwrap_or(org);
                orgs.iter().any(|o| o.login.eq_ignore_ascii_case(login))
            }
        };
        if (in_org || serves_own_account(c, org, account)) && !out.iter().any(|o| o == org) {
            out.push(org.to_string());
        }
    }
    out
}
