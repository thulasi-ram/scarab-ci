//! Which orgs a person belongs to, as their forge reports it at sign-in
//! (git-bug 205c39b).
//!
//! A sign-in through a provider whose identities are accounts on a forge
//! (its `forge_url`) carries that person's own access token. With it the
//! server asks the forge which orgs the person is a member of, and records
//! one membership for each Scarab org whose connection serves one of those
//! forge accounts. The record lists the person on the org's Members page; it
//! grants nothing, since roles come only from bindings.
//!
//! What the forge needs to answer:
//!
//! - **GitHub** `GET /user/orgs`: an OAuth App token needs the `read:org`
//!   (or `user`) scope and gets a 403 without it. What a GitHub App's user
//!   token gets here is not confirmed: an empty list would record nothing.
//! - **Forgejo** `GET /api/v1/user/orgs`: an OAuth2 token carries the
//!   person's full rights, so no scope is needed.
//!
//! Only an answer the forge gave in full replaces what is recorded. A
//! refusal (a missing scope), a timeout or a body that does not parse keeps
//! the earlier record and the sign-in goes on: membership never decides
//! whether someone may sign in.

use std::sync::Arc;
use std::time::Duration;

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{IdentityStore, ProviderIdentity};

/// Pages asked for at most. 10 pages of 100 (GitHub) or 50 (Forgejo) orgs
/// is far more than one person belongs to.
const MAX_PAGES: u32 = 10;

/// The longest a sign-in waits for the whole answer.
const DEADLINE: Duration = Duration::from_secs(15);

/// One forge org the person is a member of.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ForgeOrg {
    /// The forge's immutable id of the org account.
    id: Option<u64>,
    /// Its login (a GitHub `login`, a Forgejo `name`).
    login: String,
}

/// Records, at each sign-in, the Scarab orgs a person belongs to through
/// their forge account.
pub(crate) struct ForgeOrgMemberships {
    connections: Arc<dyn ForgeConnectionStore>,
    http: reqwest::Client,
}

impl ForgeOrgMemberships {
    pub(crate) fn new(connections: Arc<dyn ForgeConnectionStore>) -> Self {
        Self {
            connections,
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(10))
                .build()
                .expect("build the forge org HTTP client"),
        }
    }

    /// Ask the forge at `forge_url` which orgs `account` (signed in as
    /// Principal `principal`, with `token`) belongs to, and replace what is
    /// recorded for that Principal and provider. Every failure is logged
    /// and leaves the record as it was.
    pub(crate) async fn record(
        &self,
        identities: &dyn IdentityStore,
        forge_url: &str,
        account: &ProviderIdentity,
        principal: &str,
        token: &str,
        now_ms: i64,
    ) {
        let served = match self.connections.list_connections().await {
            Ok(all) => serving(all, forge_url),
            Err(e) => {
                tracing::warn!(provider = %account.provider, error = %e, "sign-in: could not list connections to record org memberships");
                return;
            }
        };
        let orgs = match served.first().map(|c| c.kind) {
            // No org is served on this forge: nothing to ask it.
            None => Vec::new(),
            Some(kind) => {
                match tokio::time::timeout(DEADLINE, self.user_orgs(kind, forge_url, token)).await {
                    Ok(Ok(found)) => member_of(&served, account, &found),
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
        if let Err(e) = identities
            .replace_forge_org_memberships(principal, &account.provider, &orgs, now_ms)
            .await
        {
            tracing::warn!(provider = %account.provider, error = %e, "sign-in: could not record org memberships");
        }
    }

    /// Every org the token's owner is a member of, page by page.
    async fn user_orgs(
        &self,
        kind: ForgeKind,
        forge_url: &str,
        token: &str,
    ) -> Result<Vec<ForgeOrg>, String> {
        let base = forge_url.trim_end_matches('/');
        let (path, per_page) = match kind {
            ForgeKind::GitHub => (format!("{base}/user/orgs?per_page=100"), 100),
            ForgeKind::Forgejo => (format!("{base}/api/v1/user/orgs?limit=50"), 50),
        };
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let resp = self
                .http
                .get(format!("{path}&page={page}"))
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
            if n < per_page {
                return Ok(out);
            }
        }
        Ok(out)
    }
}

/// An org as GitHub (`id`, `login`) or Forgejo (`id`, `name`, older
/// `username`) lists it.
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

/// The Scarab orgs `account` belongs to: those whose connection serves a
/// forge account that is one of `orgs`, or that is the person's own
/// account. A connection whose account id is known is matched by id, which
/// a rename cannot change. One whose id is not known (a Forgejo
/// connection, a GitHub row from before ids were recorded) is matched by
/// the account's login, else by the org's name, which on a forge is the
/// owner's login.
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
        let member = match c.account_id {
            Some(id) => {
                orgs.iter().any(|o| o.id == Some(id)) || account.external_id == id.to_string()
            }
            None => {
                let login = c.account_login.as_deref().unwrap_or(org);
                orgs.iter().any(|o| o.login.eq_ignore_ascii_case(login))
                    || account.handle.eq_ignore_ascii_case(login)
            }
        };
        if member && !out.iter().any(|o| o == org) {
            out.push(org.to_string());
        }
    }
    out
}
