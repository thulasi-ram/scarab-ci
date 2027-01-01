//! [`GithubForge`]: the [`ForgePort`] over GitHub's REST API, with token or
//! App authentication.

use async_trait::async_trait;
use scarab_forge::{
    filter_refs, preflight::ForgeCapabilities, ChangedPaths, CheckoutCredential, Collaborator,
    Commit, Event, ForgeError, ForgePort, ForgeRef, ForgeTeam, PathsUnknown, Permissions, RefKind,
    RepoRef, Status, TeamMember, WebhookDelivery,
};
use serde_json::Value;

use crate::app_jwt::{sign_app_jwt, GithubApp};
use crate::changed_paths::{compare_changed_paths, pr_file_paths};
use crate::event::normalize;
use crate::request::{github_request, github_request_within, http_client, now_unix_secs};
use crate::responses::{
    capabilities_from_app, collaborator_from, error_text, installation_account_of, next_link,
    ok_json, permissions_from_str, read_body, read_capped,
};

/// Installation tokens last ~1h; refresh with this much slack remaining.
const TOKEN_REFRESH_SLACK_SECS: i64 = 300;
/// The lifetime we advertise on minted checkout credentials (tokens last 1h;
/// stay conservative rather than parsing the response timestamp).
const CHECKOUT_CRED_TTL_SECS: i64 = 55 * 60;

/// What a token minted to prove reach asks for: what the server does with a
/// repository through a connection (read its code and metadata, post
/// commit statuses). An App without one of them cannot serve the Project.
fn reach_permissions() -> Value {
    serde_json::json!({ "contents": "read", "metadata": "read", "statuses": "write" })
}

/// What an installation needs before GitHub answers who is in a team.
const NEEDS_MEMBERS_READ: &str = "the GitHub App needs the Organization permission Members: read";

/// How the adapter authenticates.
enum Auth {
    /// A fixed token (PAT / pre-minted installation token) — dev and tests.
    Token(String),
    /// App-based: sign a JWT with the App key, exchange it per installation
    /// for a short-lived access token, cache + refresh (adapter-internal
    /// state, ADR-0046).
    App {
        app: GithubApp,
        cache: std::sync::Mutex<AppTokenCache>,
    },
}

#[derive(Default)]
struct AppTokenCache {
    /// `owner/name` → installation id.
    installations: std::collections::HashMap<String, u64>,
    /// installation id → (token, unix-secs expiry).
    tokens: std::collections::HashMap<u64, (String, i64)>,
}

/// A GitHub-backed [`ForgePort`] over real HTTP. Base URL is configurable —
/// `https://api.github.com` or a GHES host (ADR-0046).
pub struct GithubForge {
    client: reqwest::Client,
    base_url: String,
    auth: Auth,
    /// The installation this adapter serves, when its connection is one
    /// (git-bug 19b0a45). App mode then mints only from it and lists only its
    /// repositories; `None` resolves each repo's installation (legacy rows).
    installation: Option<u64>,
    /// The owner this adapter's connection serves (git-bug 19b0a45). In App
    /// mode no token is minted, and no call made, for a repository of
    /// another owner: a pinned token request names the repository by name
    /// only, so the owner is checked here.
    owner: Option<String>,
    /// The last `ETag` and body per GET URL, sent back as `If-None-Match`
    /// (git-bug 5d5fc8a): a `304` does not count against GitHub's rate limit.
    etags: scarab_forge::conditional::EtagCache,
}

/// The account an App installation is on, as GitHub names it now.
struct InstallationAccount {
    login: String,
    /// A user account, which has no org members.
    user: bool,
    /// The installation has approved the Organization permission Members:
    /// read.
    members_read: bool,
}

impl GithubForge {
    /// Construct from a fixed auth token (PAT / pre-minted token) — the dev
    /// path; the HTTP client performs no network I/O until first use.
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            client: http_client(),
            base_url: "https://api.github.com".into(),
            auth: Auth::Token(token.into()),
            installation: None,
            owner: None,
            etags: Default::default(),
        }
    }

    /// Construct with GitHub **App** auth (ADR-0046): JWT → per-installation
    /// access token, cached and refreshed adapter-internally.
    pub fn app(app: GithubApp) -> Self {
        Self {
            client: http_client(),
            base_url: "https://api.github.com".into(),
            auth: Auth::App {
                app,
                cache: std::sync::Mutex::new(AppTokenCache::default()),
            },
            installation: None,
            owner: None,
            etags: Default::default(),
        }
    }

    /// Serve one App installation (git-bug 19b0a45): every token is minted
    /// from `installation_id`, and enumeration lists only its repositories.
    pub fn with_installation(mut self, installation_id: u64) -> Self {
        self.installation = Some(installation_id);
        self
    }

    /// Serve one owner's repositories (git-bug 19b0a45): in App mode a call
    /// for a repository of another owner is refused before any token is
    /// minted for it.
    pub fn with_owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// App mode: refuse `repo` when this adapter serves another owner.
    fn check_owner(&self, repo: &RepoRef) -> Result<(), ForgeError> {
        match (&self.auth, &self.owner) {
            (Auth::App { .. }, Some(owner)) if repo.owner != *owner => {
                Err(ForgeError::Api(format!(
                    "this connection serves `{owner}`; `{}/{}` belongs to another owner, so no \
                     token is minted for it",
                    repo.owner, repo.name
                )))
            }
            _ => Ok(()),
        }
    }

    /// Point at a GHES host (e.g. `https://ghe.example.com/api/v3`).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into().trim_end_matches('/').to_string();
        self
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// App mode: a fresh installation token for `repo`'s installation,
    /// downscoped to that one repository with `permissions`.
    async fn repo_installation_token(
        &self,
        repo: &RepoRef,
        permissions: Value,
    ) -> Result<String, ForgeError> {
        let Auth::App { app, cache } = &self.auth else {
            return Err(ForgeError::Unsupported(
                "a GitHub token connection mints no installation token".into(),
            ));
        };
        self.check_owner(repo)?;
        let now = now_unix_secs();
        let jwt = sign_app_jwt(app, now)?;
        // Resolve the installation: the connection's own when it is pinned,
        // else the cached mapping, else a lookup.
        let cached = self.installation.or_else(|| {
            cache
                .lock()
                .unwrap()
                .installations
                .get(&format!("{}/{}", repo.owner, repo.name))
                .copied()
        });
        let installation_id = match cached {
            Some(id) => id,
            None => {
                let url = self.url(&format!("/repos/{}/{}/installation", repo.owner, repo.name));
                let resp = self.send(|| self.client.get(&url), &jwt).await?;
                let body = ok_json(resp).await?;
                body.get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| ForgeError::Api("installation.id missing".into()))?
            }
        };
        let url = self.url(&format!(
            "/app/installations/{installation_id}/access_tokens"
        ));
        let body = serde_json::json!({
            "repositories": [repo.name],
            "permissions": permissions,
        });
        let resp = self
            .send(|| self.client.post(&url).json(&body), &jwt)
            .await?;
        Ok(ok_json(resp)
            .await?
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| ForgeError::Api("access_tokens.token missing".into()))?
            .to_string())
    }

    /// [`github_request`] with this adapter's `token`.
    async fn send(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
        token: &str,
    ) -> Result<reqwest::Response, ForgeError> {
        github_request(build, token).await
    }

    /// The items of a paged list about teams, through `Link`, until there are
    /// more than `most`. Asked once, with no back-off. A redirect is an error,
    /// as in [`is_org_member`](ForgePort::is_org_member); a `404` is
    /// [`NotFound`](ForgeError::NotFound), and a `403` that is not a rate
    /// limit is [`Forbidden`](ForgeError::Forbidden).
    ///
    /// Not checked against GitHub: which of the two it answers when an
    /// installation loses Members: read. Both read as "nobody", with their
    /// own text.
    async fn team_items(
        &self,
        path: &str,
        token: &str,
        most: usize,
    ) -> Result<Vec<Value>, ForgeError> {
        let mut out = Vec::new();
        let mut next = Some(self.url(path));
        while let Some(url) = next.take().filter(|_| out.len() <= most) {
            let asked = reqwest::Url::parse(&url).map_err(|e| ForgeError::Api(e.to_string()))?;
            let resp = github_request_within(|| self.client.get(asked.clone()), token, 1).await?;
            let answered = resp.url();
            if answered.origin() != asked.origin() || answered.path() != asked.path() {
                return Err(ForgeError::Api(
                    "GitHub redirected a request about a team".into(),
                ));
            }
            let status = resp.status();
            next = next_link(resp.headers());
            match status {
                reqwest::StatusCode::OK => {}
                reqwest::StatusCode::NOT_FOUND => {
                    return Err(ForgeError::NotFound(
                        "GitHub answered 404: no such team, or this connection may not see it"
                            .into(),
                    ))
                }
                reqwest::StatusCode::FORBIDDEN => {
                    // A secondary limit may come with neither `Retry-After`
                    // nor an exhausted window: only its text says so.
                    let body = error_text(resp).await;
                    return Err(if body.to_ascii_lowercase().contains("rate limit") {
                        ForgeError::RateLimited {
                            retry_after_secs: None,
                            detail: "403 for a secondary rate limit".into(),
                        }
                    } else {
                        ForgeError::Forbidden(NEEDS_MEMBERS_READ.into())
                    });
                }
                _ => {
                    return Err(ForgeError::Api(format!(
                        "{status}: {}",
                        scarab_forge::error_body(error_text(resp).await.as_bytes())
                    )))
                }
            }
            let Value::Array(items) = ok_json(resp).await? else {
                return Err(ForgeError::Api("a list about a team is not a list".into()));
            };
            out.extend(items);
        }
        Ok(out)
    }

    /// A conditional GET of the JSON at `url`: a 404 is
    /// [`ForgeError::NotFound`] naming `what` (no such thing for this
    /// credential; GitHub answers a private one it may not read the same
    /// way), told apart from a forge that did not answer, which says nothing
    /// about it.
    async fn get_json_or_not_found(
        &self,
        url: &str,
        token: &str,
        what: impl FnOnce() -> String,
    ) -> Result<Value, ForgeError> {
        let (status, body) = self
            .get_conditional(url, "application/vnd.github+json", token)
            .await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ForgeError::NotFound(what()));
        }
        if !status.is_success() {
            return Err(ForgeError::Api(format!(
                "{status}: {}",
                scarab_forge::error_body(&body)
            )));
        }
        serde_json::from_slice(&body).map_err(|e| ForgeError::Api(format!("bad JSON: {e}")))
    }

    /// A GET through the [`EtagCache`](scarab_forge::conditional::EtagCache):
    /// sends the kept `ETag` as `If-None-Match` and serves the kept body on a
    /// `304`. Returns the status (a `304` reads as `200`) and the body.
    async fn get_conditional(
        &self,
        url: &str,
        accept: &str,
        token: &str,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), ForgeError> {
        let key = format!("{accept} {url}");
        let cached = self.etags.get(&key);
        let etag = cached.as_ref().map(|(tag, _)| tag.clone());
        let resp = self
            .send(
                || {
                    let req = self.client.get(url).header("accept", accept);
                    match &etag {
                        Some(tag) => req.header("if-none-match", tag),
                        None => req,
                    }
                },
                token,
            )
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            if let Some((_, body)) = cached {
                return Ok((reqwest::StatusCode::OK, body));
            }
        }
        let new_etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = read_body(resp).await?;
        match (status.is_success(), new_etag) {
            (true, Some(tag)) => self.etags.store(&key, &tag, &body),
            _ => self.etags.forget(&key),
        }
        Ok((status, body))
    }

    /// [`get_conditional`](Self::get_conditional) for a JSON body; a non-2xx
    /// is an [`Api`](ForgeError::Api) error carrying the status and body.
    async fn get_json_conditional(&self, url: &str, token: &str) -> Result<Value, ForgeError> {
        let (status, body) = self
            .get_conditional(url, "application/vnd.github+json", token)
            .await?;
        if !status.is_success() {
            return Err(ForgeError::Api(format!(
                "{status}: {}",
                scarab_forge::error_body(&body)
            )));
        }
        serde_json::from_slice(&body).map_err(|e| ForgeError::Api(format!("bad JSON: {e}")))
    }

    /// The token to authenticate a call against `repo` with. Fixed-token mode
    /// returns it verbatim; App mode resolves the repo's installation (cached)
    /// and mints/caches an installation access token.
    async fn auth_token_for(&self, repo: &RepoRef) -> Result<String, ForgeError> {
        let Auth::App { app, cache } = &self.auth else {
            let Auth::Token(t) = &self.auth else {
                unreachable!()
            };
            return Ok(t.clone());
        };
        self.check_owner(repo)?;

        let key = format!("{}/{}", repo.owner, repo.name);
        // A pinned installation (the connection's own) wins over the
        // per-repo mapping, so no token is ever minted from another one.
        let known = self
            .installation
            .or_else(|| cache.lock().unwrap().installations.get(&key).copied());
        let installation_id = match known {
            Some(id) => id,
            None => {
                // Which installation serves this repo? (JWT-authenticated.)
                let jwt = sign_app_jwt(app, now_unix_secs())?;
                let url = self.url(&format!("/repos/{}/{}/installation", repo.owner, repo.name));
                let resp = self.send(|| self.client.get(&url), &jwt).await?;
                let body: Value = ok_json(resp).await?;
                let id = body
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| ForgeError::Api("installation.id missing".into()))?;
                cache.lock().unwrap().installations.insert(key.clone(), id);
                id
            }
        };
        self.installation_token(app, cache, installation_id).await
    }

    /// The token for this adapter's own credential, not tied to a repo
    /// (git-bug 205c39b): fixed-token mode's token, or in App mode the pinned
    /// installation's token. An unpinned App adapter has no installation of
    /// its own to ask with.
    async fn connection_token(&self) -> Result<String, ForgeError> {
        match (&self.auth, self.installation) {
            (Auth::Token(t), _) => Ok(t.clone()),
            (Auth::App { app, cache }, Some(id)) => self.installation_token(app, cache, id).await,
            (Auth::App { .. }, None) => Err(ForgeError::Unsupported(
                "this GitHub App connection is not pinned to an installation".into(),
            )),
        }
    }

    /// The account the pinned installation is on, as GitHub names it now
    /// (`GET /app/installations/{id}` with the App JWT), or `None` for a
    /// connection with no installation of its own (token mode, an unpinned
    /// App connection). It must be the account the connection serves: with
    /// `account_id`, the same id (a renamed account answers with its new
    /// login); without it, a login equal to `org`. Any other account is an
    /// error, so an org's old name, taken by someone else after a rename, is
    /// never asked about in its place.
    async fn installation_account(
        &self,
        org: &str,
        account_id: Option<u64>,
    ) -> Result<Option<InstallationAccount>, ForgeError> {
        let (Auth::App { app, .. }, Some(installation)) = (&self.auth, self.installation) else {
            return Ok(None);
        };
        let jwt = sign_app_jwt(app, now_unix_secs())?;
        let url = self.url(&format!("/app/installations/{installation}"));
        let resp = self.send(|| self.client.get(&url), &jwt).await?;
        let granted = ok_json(resp).await?;
        let (login, id) = installation_account_of(&granted);
        match account_id {
            Some(want) if id == Some(want) && !login.is_empty() => {}
            Some(want) => {
                return Err(ForgeError::Api(format!(
                    "installation {installation} belongs to account {} (`{login}`), not the \
                     connection's account {want}",
                    id.map_or_else(|| "unknown".to_string(), |i| i.to_string())
                )))
            }
            None if login.eq_ignore_ascii_case(org) => {}
            None => {
                return Err(ForgeError::Api(format!(
                    "installation {installation} belongs to `{login}`, not `{org}`"
                )))
            }
        }
        Ok(Some(InstallationAccount {
            user: granted.pointer("/account/type").and_then(Value::as_str) == Some("User"),
            members_read: matches!(
                granted
                    .pointer("/permissions/members")
                    .and_then(Value::as_str),
                Some("read" | "write")
            ),
            login,
        }))
    }

    /// Whether GitHub still knows org `org` by that name (`GET /orgs/{org}`,
    /// `200` from the URL asked), with id `account_id` when it is known.
    /// `Ok` when it does; otherwise an error naming why, so a `404` for one
    /// of its members says nothing.
    async fn org_answers(
        &self,
        org: &str,
        account_id: Option<u64>,
        token: &str,
    ) -> Result<(), ForgeError> {
        let url = self.url(&format!(
            "/orgs/{}",
            scarab_forge::encode_url_component(org)
        ));
        let asked = reqwest::Url::parse(&url).map_err(|e| ForgeError::Api(e.to_string()))?;
        let resp = self.send(|| self.client.get(asked.clone()), token).await?;
        let answered = resp.url();
        let moved = answered.origin() != asked.origin() || answered.path() != asked.path();
        if moved || resp.status() != reqwest::StatusCode::OK {
            return Err(ForgeError::Api(format!(
                "GitHub does not answer for the org `{org}` under that name ({}); it may have \
                 been renamed, so a 404 for its member says nothing",
                resp.status()
            )));
        }
        let body = ok_json(resp).await?;
        let id = body.get("id").and_then(Value::as_u64);
        match account_id {
            Some(want) if id != Some(want) => Err(ForgeError::Api(format!(
                "the org GitHub names `{org}` is account {}, not the connection's account {want}",
                id.map_or_else(|| "unknown".to_string(), |i| i.to_string())
            ))),
            _ => Ok(()),
        }
    }

    /// An installation access token (~1h) for `installation_id`: the cached
    /// one while it is fresh, else a new one minted with the App JWT and
    /// cached. Minted with the installation's full permissions.
    async fn installation_token(
        &self,
        app: &GithubApp,
        cache: &std::sync::Mutex<AppTokenCache>,
        installation_id: u64,
    ) -> Result<String, ForgeError> {
        let now = now_unix_secs();
        if let Some((token, exp)) = cache.lock().unwrap().tokens.get(&installation_id) {
            if *exp - now > TOKEN_REFRESH_SLACK_SECS {
                return Ok(token.clone());
            }
        }
        let jwt = sign_app_jwt(app, now)?;
        let url = self.url(&format!(
            "/app/installations/{installation_id}/access_tokens"
        ));
        let resp = self.send(|| self.client.post(&url), &jwt).await?;
        let body: Value = ok_json(resp).await?;
        let token = body
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| ForgeError::Api("access_tokens.token missing".into()))?
            .to_string();
        cache
            .lock()
            .unwrap()
            .tokens
            .insert(installation_id, (token.clone(), now + 3600));
        Ok(token)
    }

    /// `GET /installation/repositories` for whatever installation `token`
    /// belongs to, following pagination.
    ///
    /// Not [`get_paginated`](Self::get_paginated): this endpoint answers with an
    /// **object** (`{total_count, repositories}`), which that helper treats as a
    /// terminal single item — so it would silently stop after the first 100.
    async fn installation_repos(&self, token: &str) -> Result<Vec<RepoRef>, ForgeError> {
        let mut out = Vec::new();
        let mut next = Some(self.url("/installation/repositories?per_page=100"));
        while let Some(url) = next.take() {
            let resp = self.send(|| self.client.get(&url), token).await?;
            next = next_link(resp.headers());
            let page: Value = ok_json(resp).await?;
            let Some(repos) = page.get("repositories").and_then(Value::as_array) else {
                return Err(ForgeError::Api(
                    "installation/repositories: no `repositories` array".into(),
                ));
            };
            for r in repos {
                // `full_name` is "owner/name" — the same shape the installation
                // webhook carries, so both paths parse identically.
                if let Some((owner, name)) = r
                    .get("full_name")
                    .and_then(Value::as_str)
                    .and_then(|f| f.split_once('/'))
                {
                    out.push(RepoRef {
                        owner: owner.to_string(),
                        name: name.to_string(),
                    });
                }
            }
        }
        Ok(out)
    }

    /// GET `path` following `Link: rel="next"` pagination, concatenating JSON
    /// array pages.
    async fn get_paginated(&self, path: &str, token: &str) -> Result<Vec<Value>, ForgeError> {
        let mut out = Vec::new();
        let mut next = Some(format!(
            "{}{}{}per_page=100",
            self.base_url,
            path,
            if path.contains('?') { "&" } else { "?" }
        ));
        while let Some(url) = next.take() {
            let resp = self.send(|| self.client.get(&url), token).await?;
            next = next_link(resp.headers());
            let page: Value = ok_json(resp).await?;
            match page {
                Value::Array(items) => out.extend(items),
                other => {
                    // A non-array page (single object) means the path is not a
                    // collection — hand it back as one item.
                    out.push(other);
                    break;
                }
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl ForgePort for GithubForge {
    async fn latest_commit(&self, repo: &RepoRef, r#ref: &str) -> Result<Commit, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        // The ref is one path segment: a `/`, `?` or `#` in it must not
        // reach another endpoint or add query parameters.
        let url = self.url(&format!(
            "/repos/{}/{}/commits/{}",
            repo.owner,
            repo.name,
            scarab_forge::encode_url_component(r#ref)
        ));
        let body = self.get_json_conditional(&url, &token).await?;
        Ok(Commit {
            sha: body
                .get("sha")
                .and_then(Value::as_str)
                .ok_or_else(|| ForgeError::Api("commit.sha missing".into()))?
                .to_string(),
            message: body
                .pointer("/commit/message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        })
    }

    async fn read_file_at_ref(
        &self,
        repo: &RepoRef,
        r#ref: &str,
        path: &str,
    ) -> Result<Vec<u8>, ForgeError> {
        // Path segments and the ref are encoded: a `?` or `#` in either
        // must not name another ref or cut the URL short, and a `..`
        // segment names no file of the repository.
        let encoded =
            scarab_forge::repo_path_url(path).ok_or_else(|| ForgeError::NotFound(path.into()))?;
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/contents/{encoded}?ref={}",
            repo.owner,
            repo.name,
            scarab_forge::encode_url_component(r#ref)
        ));
        // The raw media type returns file bytes directly (no base64 dance).
        let (status, bytes) = self
            .get_conditional(&url, "application/vnd.github.raw+json", &token)
            .await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ForgeError::NotFound(path.to_string()));
        }
        if !status.is_success() {
            return Err(ForgeError::Api(format!(
                "{status}: {}",
                scarab_forge::error_body(&bytes)
            )));
        }
        Ok(bytes)
    }

    async fn repository_id(&self, repo: &RepoRef) -> Result<u64, ForgeError> {
        Ok(self.repository_identity(repo).await?.id)
    }

    async fn repository_identity(
        &self,
        repo: &RepoRef,
    ) -> Result<scarab_forge::RepoIdentityRead, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!("/repos/{}/{}", repo.owner, repo.name));
        let answer = self
            .get_json_or_not_found(&url, &token, || {
                format!("repository {}/{}", repo.owner, repo.name)
            })
            .await?;
        scarab_forge::repository_identity_from(repo, &answer)
    }

    async fn repository_named_by_id(&self, via: &RepoRef, id: u64) -> Result<RepoRef, ForgeError> {
        let token = self.auth_token_for(via).await?;
        let url = self.url(&format!("/repositories/{id}"));
        let answer = self
            .get_json_or_not_found(&url, &token, || format!("repository id {id}"))
            .await?;
        let full = answer
            .get("full_name")
            .and_then(Value::as_str)
            .ok_or_else(|| ForgeError::Api("the repository's full_name is missing".into()))?;
        let (owner, name) = full
            .split_once('/')
            .ok_or_else(|| ForgeError::Api(format!("`{full}` is not owner/name")))?;
        Ok(RepoRef {
            owner: owner.to_string(),
            name: name.to_string(),
        })
    }

    async fn default_branch(&self, repo: &RepoRef) -> Result<String, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!("/repos/{}/{}", repo.owner, repo.name));
        self.get_json_conditional(&url, &token)
            .await?
            .get("default_branch")
            .and_then(Value::as_str)
            .filter(|b| !b.is_empty())
            .map(str::to_string)
            .ok_or_else(|| ForgeError::Api("repository.default_branch missing".into()))
    }

    async fn list_dir_at_ref(
        &self,
        repo: &RepoRef,
        r#ref: &str,
        dir: &str,
    ) -> Result<Vec<String>, ForgeError> {
        let Some(encoded) = scarab_forge::repo_path_url(dir) else {
            return Ok(vec![]); // no such directory => empty by contract
        };
        let token = self.auth_token_for(repo).await?;
        let path = format!(
            "/repos/{}/{}/contents/{encoded}?ref={}",
            repo.owner,
            repo.name,
            scarab_forge::encode_url_component(r#ref)
        );
        let entries = match self.get_paginated(&path, &token).await {
            Ok(entries) => entries,
            // An absent directory yields an empty list by contract.
            Err(ForgeError::Api(msg)) if msg.starts_with("404") => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        Ok(entries
            .iter()
            .filter_map(|e| e.get("path").and_then(Value::as_str).map(str::to_string))
            .collect())
    }

    async fn list_refs(
        &self,
        repo: &RepoRef,
        query: Option<&str>,
    ) -> Result<Vec<ForgeRef>, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        // Branches and tags share a shape: `{ name, commit: { sha } }`. GitHub's
        // list endpoints have no name-search param, so we page both fully and
        // filter by `query` here.
        let mut refs = Vec::new();
        for (kind, coll) in [(RefKind::Branch, "branches"), (RefKind::Tag, "tags")] {
            let path = format!("/repos/{}/{}/{coll}", repo.owner, repo.name);
            for item in self.get_paginated(&path, &token).await? {
                let (Some(name), Some(sha)) = (
                    item.get("name").and_then(Value::as_str),
                    item.pointer("/commit/sha").and_then(Value::as_str),
                ) else {
                    continue;
                };
                refs.push(ForgeRef {
                    kind,
                    name: name.to_string(),
                    sha: sha.to_string(),
                });
            }
        }
        Ok(filter_refs(refs, query))
    }

    /// `GET /repos/{o}/{r}/compare/{branch}...{sha}?per_page=1`: `behind`
    /// (the branch has `sha` and later commits) or `identical` (the branch
    /// points at `sha`), with `sha` as the merge base, means `sha` is in the
    /// branch's history. Either answer
    /// lists no commits and no files, so a body past
    /// [`FORGE_BODY_MAX_BYTES`](scarab_forge::FORGE_BODY_MAX_BYTES) is
    /// another answer. A `404` (no such branch or commit) is `false`.
    async fn commit_in_branch(
        &self,
        repo: &RepoRef,
        branch: &str,
        sha: &str,
    ) -> Result<bool, ForgeError> {
        let (Some(path), true) = (
            scarab_forge::ref_name_path(branch),
            scarab_forge::is_commit_sha(sha),
        ) else {
            return Ok(false);
        };
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/compare/{path}...{sha}?per_page=1",
            repo.owner, repo.name
        ));
        let resp = self.send(|| self.client.get(&url), &token).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let Some(body) = read_capped(resp, scarab_forge::FORGE_BODY_MAX_BYTES).await? else {
            return Ok(false);
        };
        if !status.is_success() {
            return Err(ForgeError::Api(format!(
                "{status}: {}",
                scarab_forge::error_body(&body)
            )));
        }
        #[derive(serde::Deserialize)]
        struct Compare {
            status: String,
            merge_base_commit: Option<MergeBase>,
        }
        #[derive(serde::Deserialize)]
        struct MergeBase {
            sha: Option<String>,
        }
        let answer: Compare = serde_json::from_slice(&body)
            .map_err(|e| ForgeError::Api(format!("compare answer: {e}")))?;
        // The status and the merge base must agree: `sha` is its own merge
        // base with the branch exactly when it is in the branch's history.
        let merge_base = answer.merge_base_commit.and_then(|m| m.sha);
        Ok(matches!(answer.status.as_str(), "behind" | "identical")
            && merge_base.as_deref() == Some(sha))
    }

    /// `GET /repos/{o}/{r}/git/ref/{heads|tags}/{name}`, which matches the
    /// name exactly (`404` when there is no such ref). An answer whose `ref`
    /// is not `refs/{heads|tags}/{name}` is read as no such ref. An annotated
    /// tag's ref points at a tag object, read with `git/tags/{sha}` to reach
    /// the commit; a tag of a tree or a blob names no commit.
    async fn ref_commit(
        &self,
        repo: &RepoRef,
        kind: RefKind,
        name: &str,
    ) -> Result<Option<String>, ForgeError> {
        let Some(path) = scarab_forge::ref_name_path(name) else {
            return Ok(None);
        };
        let token = self.auth_token_for(repo).await?;
        let namespace = match kind {
            RefKind::Branch => "heads",
            RefKind::Tag => "tags",
        };
        let url = self.url(&format!(
            "/repos/{}/{}/git/ref/{namespace}/{path}",
            repo.owner, repo.name
        ));
        let (status, body) = self
            .get_conditional(&url, "application/vnd.github+json", &token)
            .await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(ForgeError::Api(format!(
                "{status}: {}",
                scarab_forge::error_body(&body)
            )));
        }
        let body: Value =
            serde_json::from_slice(&body).map_err(|e| ForgeError::Api(format!("bad JSON: {e}")))?;
        let full_name = format!("refs/{namespace}/{name}");
        if body.get("ref").and_then(Value::as_str) != Some(full_name.as_str()) {
            return Ok(None);
        }
        let mut object = body.get("object").cloned().unwrap_or(Value::Null);
        // A tag of a tag is read again; a few levels at most.
        for _ in 0..4 {
            let (Some(object_type), Some(sha)) = (
                object.get("type").and_then(Value::as_str),
                object.get("sha").and_then(Value::as_str),
            ) else {
                return Err(ForgeError::Api("ref.object missing".into()));
            };
            match object_type {
                "commit" => return Ok(Some(sha.to_string())),
                "tag" => {
                    let url = self.url(&format!(
                        "/repos/{}/{}/git/tags/{}",
                        repo.owner,
                        repo.name,
                        scarab_forge::encode_url_component(sha)
                    ));
                    object = self
                        .get_json_conditional(&url, &token)
                        .await?
                        .get("object")
                        .cloned()
                        .unwrap_or(Value::Null);
                }
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// A no-op by design (ADR-0046): the GitHub App receives every
    /// installation event through its single App webhook — installing the App
    /// *is* webhook registration. Kept in the port because Forgejo needs it
    /// for real.
    async fn register_webhook(
        &self,
        _repo: &RepoRef,
        _hook: &scarab_forge::HookRegistration,
    ) -> Result<(), ForgeError> {
        Ok(())
    }

    /// The repos this connection's installation covers (ADR-0060) — the same
    /// truth the `installation_repositories` webhook carries, pulled on demand so
    /// a missed delivery can be healed.
    ///
    /// App mode with a pinned installation asks that installation only. An
    /// unpinned (legacy) adapter walks `/app/installations` and asks each
    /// one; fixed-token mode asks once as whatever the token is. Repos
    /// are deduplicated: an App installed on both a user and an org can serve the
    /// same repo twice.
    ///
    /// In App mode an adapter that serves an owner lists that owner's
    /// repositories only. Unpinned, the walk reaches every installation of
    /// the App, and the names of other accounts' private repositories are
    /// not the owner's to see (git-bug 19b0a45).
    async fn list_accessible_repos(&self) -> Result<Vec<RepoRef>, ForgeError> {
        let mut out = std::collections::BTreeSet::new();
        match &self.auth {
            Auth::Token(token) => {
                out.extend(self.installation_repos(token).await?);
            }
            Auth::App { app, cache } => {
                let now = now_unix_secs();
                let jwt = sign_app_jwt(app, now)?;
                // A pinned installation lists its own repositories only, never
                // another installation's (git-bug 19b0a45).
                let ids: Vec<u64> = match self.installation {
                    Some(id) => vec![id],
                    None => self
                        .get_paginated("/app/installations", &jwt)
                        .await?
                        .iter()
                        .filter_map(|inst| inst.get("id").and_then(Value::as_u64))
                        .collect(),
                };
                for id in ids {
                    // Mint (and cache) this installation's token, then ask it
                    // what it covers.
                    let url = self.url(&format!("/app/installations/{id}/access_tokens"));
                    let resp = self.send(|| self.client.post(&url), &jwt).await?;
                    let body: Value = ok_json(resp).await?;
                    let token = body
                        .get("token")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ForgeError::Api("access_tokens.token missing".into()))?
                        .to_string();
                    cache
                        .lock()
                        .unwrap()
                        .tokens
                        .insert(id, (token.clone(), now + 3600));
                    out.extend(self.installation_repos(&token).await?);
                }
                if let Some(owner) = &self.owner {
                    out.retain(|r| r.owner == *owner);
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    /// `GET /app` — the App's own record of what it was granted and what it
    /// subscribed to (ADR-0060 preflight).
    ///
    /// Asked of the **App**, not of an installation: the event subscription is
    /// an App-level setting (an installation cannot narrow it), and the App's
    /// permission set is the ceiling every installation token is minted under.
    /// So this is the configuration an operator would go and change, which is
    /// the only kind worth reporting.
    ///
    /// Fixed-token mode cannot answer: `/app` requires the App JWT, and a PAT
    /// gets a 403 that would read as "your App is broken". Say *unsupported*
    /// instead — the dev/token path has no App to be misconfigured.
    async fn describe_capabilities(&self) -> Result<ForgeCapabilities, ForgeError> {
        let Auth::App { app, .. } = &self.auth else {
            return Err(ForgeError::Unsupported(
                "capability introspection needs GitHub App credentials (this connection uses a \
                 fixed token)"
                    .into(),
            ));
        };
        let jwt = sign_app_jwt(app, now_unix_secs())?;
        let url = self.url("/app");
        let resp = self.send(|| self.client.get(&url), &jwt).await?;
        Ok(capabilities_from_app(&ok_json(resp).await?))
    }

    async fn normalize_event(&self, raw: WebhookDelivery) -> Result<Event, ForgeError> {
        normalize(&raw)
    }

    /// `GET /repos/{o}/{r}/compare/{before}...{after}?per_page=1`, one
    /// request: the file list is on the first page and covers the whole
    /// comparison, and the commit list is not read (ADR-0081 §2). The body is
    /// read up to [`COMPARE_BODY_MAX_BYTES`](scarab_forge::COMPARE_BODY_MAX_BYTES),
    /// then [`compare_changed_paths`] decides. A 404 is
    /// [`NotFound`](PathsUnknown::NotFound); any other failure, a rate limit
    /// past the retries included, is [`ForgeError`](PathsUnknown::ForgeError).
    async fn push_changed_paths(&self, repo: &RepoRef, before: &str, after: &str) -> ChangedPaths {
        if let Some(answer) = scarab_forge::push_ids_answer(before, after) {
            return answer;
        }
        let unknown = ChangedPaths::Unknown;
        let Ok(token) = self.auth_token_for(repo).await else {
            return unknown(PathsUnknown::ForgeError);
        };
        let url = self.url(&format!(
            "/repos/{}/{}/compare/{before}...{after}?per_page=1",
            repo.owner, repo.name
        ));
        let Ok(resp) = self.send(|| self.client.get(&url), &token).await else {
            return unknown(PathsUnknown::ForgeError);
        };
        match resp.status() {
            s if s.is_success() => {}
            reqwest::StatusCode::NOT_FOUND => return unknown(PathsUnknown::NotFound),
            _ => return unknown(PathsUnknown::ForgeError),
        }
        match read_capped(resp, scarab_forge::COMPARE_BODY_MAX_BYTES).await {
            // Parsing up to 16 MiB is CPU work the caller's timeout cannot
            // cut: off the async workers.
            Ok(Some(body)) => tokio::task::spawn_blocking(move || compare_changed_paths(&body))
                .await
                .unwrap_or(unknown(PathsUnknown::ForgeError)),
            Ok(None) => unknown(PathsUnknown::TooLarge),
            Err(_) => unknown(PathsUnknown::ForgeError),
        }
    }

    /// `GET /repos/{o}/{r}/pulls/{n}/files`, 100 per page, following `Link`
    /// until the last page or [`CHANGED_PATHS_MAX`](scarab_forge::CHANGED_PATHS_MAX)
    /// files, which is also where GitHub itself stops listing.
    async fn pull_request_files(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<Vec<String>>, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let mut paths = Vec::new();
        let mut files = 0usize;
        let mut next = Some(self.url(&format!(
            "/repos/{}/{}/pulls/{number}/files?per_page=100",
            repo.owner, repo.name
        )));
        while let Some(url) = next.take() {
            let resp = self.send(|| self.client.get(&url), &token).await?;
            next = next_link(resp.headers());
            let page = ok_json(resp).await?;
            let items = page
                .as_array()
                .ok_or_else(|| ForgeError::Api("pull request files: expected a list".into()))?;
            files += items.len();
            if files >= scarab_forge::CHANGED_PATHS_MAX {
                return Ok(None);
            }
            paths.extend(items.iter().flat_map(pr_file_paths));
        }
        Ok(Some(paths))
    }

    async fn pull_request_head(&self, repo: &RepoRef, number: u64) -> Result<String, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/pulls/{number}",
            repo.owner, repo.name
        ));
        let body = ok_json(self.send(|| self.client.get(&url), &token).await?).await?;
        scarab_forge::pull_request_head_sha(&body)
    }

    /// `GET /repos/{o}/{r}/pulls/{n}`: where the head lives, for fork
    /// detection at dispatch (ADR-0086 §9).
    async fn pull_request_origin(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<scarab_forge::PullRequestOrigin, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/pulls/{number}",
            repo.owner, repo.name
        ));
        let body = ok_json(self.send(|| self.client.get(&url), &token).await?).await?;
        scarab_forge::pull_request_origin(&body)
    }

    async fn set_status(
        &self,
        repo: &RepoRef,
        commit: &Commit,
        status: Status,
    ) -> Result<(), ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/statuses/{}",
            repo.owner, repo.name, commit.sha
        ));
        let mut body = serde_json::json!({
            "state": status.state.as_wire(),
            "context": status.context,
            "target_url": status.target_url,
        });
        if let Some(description) = &status.description {
            body["description"] = scarab_forge::cap_status_description(description).into();
        }
        let resp = self
            .send(|| self.client.post(&url).json(&body), &token)
            .await?;
        ok_json(resp).await.map(|_| ())
    }

    async fn create_deployment(&self, repo: &RepoRef, environment: &str) -> Result<(), ForgeError> {
        let token = self.auth_token_for(repo).await?;
        // A deployment needs a ref; use the repo's default branch.
        let url = self.url(&format!("/repos/{}/{}", repo.owner, repo.name));
        let resp = self.send(|| self.client.get(&url), &token).await?;
        let default_branch = ok_json(resp)
            .await?
            .get("default_branch")
            .and_then(Value::as_str)
            .unwrap_or("main")
            .to_string();

        let url = self.url(&format!("/repos/{}/{}/deployments", repo.owner, repo.name));
        let body = serde_json::json!({
            "ref": default_branch,
            "environment": environment,
            "auto_merge": false,
            "required_contexts": [],
        });
        let resp = self
            .send(|| self.client.post(&url).json(&body), &token)
            .await?;
        ok_json(resp).await.map(|_| ())
    }

    async fn post_comment(&self, repo: &RepoRef, issue: u64, body: &str) -> Result<(), ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/issues/{issue}/comments",
            repo.owner, repo.name
        ));
        let payload = serde_json::json!({ "body": body });
        let resp = self
            .send(|| self.client.post(&url).json(&payload), &token)
            .await?;
        ok_json(resp).await.map(|_| ())
    }

    /// `GET /orgs/{org}/members/{user}` with the connection's own token (in
    /// App mode its installation's token, which needs the Organization
    /// permission Members: read to see private memberships). `204` is a
    /// member. Anything else but a `404` is an error: a `403` (the App
    /// lacks Members: read), and a `302`, which GitHub sends when the
    /// requester is not in the org. The client follows redirects, so a
    /// response from another URL than the one asked (another path, or the
    /// same path on another host) counts as that `302`: the public-members
    /// answer it leads to is not the full one, and another host's is not
    /// GitHub's.
    ///
    /// GitHub answers `404` for an org name it no longer knows, as after a
    /// rename, as well as for someone who is not a member. An App
    /// connection pinned to an installation asks under the account's login
    /// now, read from the installation ([`installation_account`]
    /// (Self::installation_account)); a user account has no members. And a
    /// `404` is "not a member" only when the org still answers under the
    /// name asked (`GET /orgs/{org}`), with `account_id` when it is known:
    /// otherwise it is an error.
    async fn login_of(&self, account_id: &str) -> Result<Option<String>, ForgeError> {
        let id: u64 = account_id
            .parse()
            .map_err(|_| ForgeError::Api(format!("`{account_id}` is no GitHub account id")))?;
        let token = self.connection_token().await?;
        let url = self.url(&format!("/user/{id}"));
        let resp = self.send(|| self.client.get(&url), &token).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let account = ok_json(resp).await?;
        let login = account.get("login").and_then(Value::as_str);
        match login {
            Some(login) if account.get("id").and_then(Value::as_u64) == Some(id) => {
                Ok(Some(login.to_string()))
            }
            _ => Err(ForgeError::Api(format!(
                "GitHub answered for another account than {id}"
            ))),
        }
    }

    async fn is_org_member(
        &self,
        org: &str,
        user: &str,
        account_id: Option<u64>,
    ) -> Result<bool, ForgeError> {
        let org = match self.installation_account(org, account_id).await? {
            Some(account) if account.user => return Ok(false),
            Some(account) => account.login,
            None => org.to_string(),
        };
        let org = org.as_str();
        let token = self.connection_token().await?;
        let url = self.url(&format!(
            "/orgs/{}/members/{}",
            scarab_forge::encode_url_component(org),
            scarab_forge::encode_url_component(user)
        ));
        let asked = reqwest::Url::parse(&url).map_err(|e| ForgeError::Api(e.to_string()))?;
        let resp = self.send(|| self.client.get(asked.clone()), &token).await?;
        // Scheme, host, port and path: a redirect to the same path on another
        // host is not GitHub's answer either.
        let answered = resp.url();
        if answered.origin() != asked.origin() || answered.path() != asked.path() {
            return Err(ForgeError::Api(format!(
                "GitHub redirected the membership check of `{org}`: the installation is not \
                 in that org"
            )));
        }
        match resp.status() {
            reqwest::StatusCode::NO_CONTENT => Ok(true),
            reqwest::StatusCode::NOT_FOUND => {
                self.org_answers(org, account_id, &token).await?;
                Ok(false)
            }
            status => Err(ForgeError::Api(format!(
                "{status}: {}",
                scarab_forge::error_body(error_text(resp).await.as_bytes())
            ))),
        }
    }

    /// Only an App connection pinned to an installation lists (see
    /// [`list_org_members`](Self::list_org_members)).
    fn lists_org_members(&self) -> bool {
        matches!(self.auth, Auth::App { .. }) && self.installation.is_some()
    }

    /// `GET /orgs/{org}/members`, 100 a page through `Link`, with the pinned
    /// installation's token. Only an App connection pinned to an installation
    /// lists: GitHub lists concealed members only to a requester that may
    /// see them, and a shorter list would drop them. So the installation's
    /// approved permissions are read first (`GET /app/installations/{id}`)
    /// and the call fails unless they hold Members: read. Any page that is
    /// not a `200` list from the URL asked (a redirect, a `403`, a rate limit
    /// after [`send`](Self::send)'s retries) fails the whole call, as does a
    /// member without an id.
    ///
    /// The installation read also names its account. It must be an
    /// organization (a user account has no members to list: `Unsupported`),
    /// and the account the connection serves: with `account_id`, the same
    /// id, and the org listed is the account's login now, so a renamed org
    /// is listed under its new name; without it, the login must be `org`.
    /// Any other account fails the call, so an org's old name, taken over
    /// by someone else after a rename, is never listed in its place.
    async fn list_org_members(
        &self,
        org: &str,
        account_id: Option<u64>,
    ) -> Result<Vec<String>, ForgeError> {
        let Some(account) = self.installation_account(org, account_id).await? else {
            return Err(ForgeError::Unsupported(
                "listing org members needs a GitHub App connection pinned to an installation"
                    .into(),
            ));
        };
        if account.user {
            return Err(ForgeError::Unsupported(format!(
                "the installation is on the user account `{}`, which has no org members",
                account.login
            )));
        }
        if !account.members_read {
            return Err(ForgeError::Api(
                "the installation has not approved the Organization permission Members: read"
                    .into(),
            ));
        }
        let org = account.login;
        let org = org.as_str();
        let token = self.connection_token().await?;
        let mut out = Vec::new();
        let mut next = Some(self.url(&format!(
            "/orgs/{}/members?per_page=100",
            scarab_forge::encode_url_component(org)
        )));
        while let Some(url) = next.take() {
            let asked = reqwest::Url::parse(&url).map_err(|e| ForgeError::Api(e.to_string()))?;
            let resp = self.send(|| self.client.get(asked.clone()), &token).await?;
            let answered = resp.url();
            if answered.origin() != asked.origin() || answered.path() != asked.path() {
                return Err(ForgeError::Api(format!(
                    "GitHub redirected the member listing of `{org}`: the installation is not \
                     in that org"
                )));
            }
            if resp.status() != reqwest::StatusCode::OK {
                let status = resp.status();
                return Err(ForgeError::Api(format!(
                    "{status}: {}",
                    scarab_forge::error_body(error_text(resp).await.as_bytes())
                )));
            }
            next = next_link(resp.headers());
            let page = ok_json(resp).await?;
            let Value::Array(items) = page else {
                return Err(ForgeError::Api(format!(
                    "the member listing of `{org}` is not a list"
                )));
            };
            for item in &items {
                let id = item
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| ForgeError::Api(format!("a member of `{org}` has no id")))?;
                out.push(id.to_string());
            }
        }
        Ok(out)
    }

    /// `GET /orgs/{org}/teams`, 100 a page. An App connection pinned to an
    /// installation asks under its account's login now, once it has Members:
    /// read; a token connection confirms that the org named `org` has id
    /// `account_id` first. A team owned by the enterprise, not the org
    /// (`organization_id` missing beside an `enterprise_id`), is left out.
    ///
    /// GitHub's documentation shows a secret team to the org's owners and the
    /// team's members, and does not say whether an App sees it. One it does
    /// not see is not in the list.
    async fn list_teams(&self, org: &str, account_id: u64) -> Result<Vec<ForgeTeam>, ForgeError> {
        let account = self.installation_account(org, Some(account_id)).await?;
        let token = self.connection_token().await?;
        let org = match account {
            Some(a) if a.user => {
                return Err(ForgeError::Unsupported(format!(
                    "`{}` is a user account, which has no teams",
                    a.login
                )))
            }
            Some(a) if !a.members_read => {
                return Err(ForgeError::Forbidden(NEEDS_MEMBERS_READ.into()))
            }
            Some(a) => a.login,
            None => {
                self.org_answers(org, Some(account_id), &token).await?;
                org.to_string()
            }
        };
        let path = format!(
            "/orgs/{}/teams?per_page=100",
            scarab_forge::encode_url_component(&org)
        );
        let items = self.team_items(&path, &token, usize::MAX).await?;
        let mut teams = Vec::with_capacity(items.len());
        for t in &items {
            let owner = t.get("organization_id").and_then(Value::as_u64);
            let enterprise = t.get("enterprise_id").is_some_and(|e| !e.is_null());
            if owner.map_or(enterprise, |id| id != account_id) {
                continue;
            }
            let (Some(id), Some(slug)) = (
                t.get("id").and_then(Value::as_u64),
                t.get("slug").and_then(Value::as_str),
            ) else {
                return Err(ForgeError::Api(format!(
                    "a team of `{org}` has no id or no slug"
                )));
            };
            teams.push(ForgeTeam {
                id,
                path: format!("{org}/{slug}"),
            });
        }
        Ok(teams)
    }

    /// `GET /organizations/{account}/team/{team}/members`, 100 a page: by
    /// numeric ids, so renaming the org or the team changes nothing. GitHub's
    /// documentation gives the route as another form of the one by slug, which
    /// takes an installation token with Members: read, and says the members of
    /// child teams are in the list.
    ///
    /// Not tried against GitHub. If it refuses the numeric form, each read
    /// fails and nobody's approval counts through the team.
    async fn team_members(
        &self,
        account_id: u64,
        team_id: u64,
        most: usize,
    ) -> Result<Vec<TeamMember>, ForgeError> {
        let token = self.connection_token().await?;
        let path = format!("/organizations/{account_id}/team/{team_id}/members?per_page=100");
        self.team_items(&path, &token, most)
            .await?
            .iter()
            .map(|m| {
                let id = m.get("id").and_then(Value::as_u64);
                let login = m.get("login").and_then(Value::as_str);
                match (id, login) {
                    (Some(id), Some(login)) => Ok(TeamMember {
                        external_id: id.to_string(),
                        login: login.to_string(),
                    }),
                    _ => Err(ForgeError::Api(
                        "a member of a team has no id or no login".into(),
                    )),
                }
            })
            .collect()
    }

    /// `affiliation=all`: outside collaborators, org members with access, and
    /// team-derived access — the whole set, paged through `Link`. Any failed
    /// page fails the call (`get_paginated` propagates), so a re-sync never
    /// prunes on a partial list.
    async fn list_collaborators(&self, repo: &RepoRef) -> Result<Vec<Collaborator>, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        self.get_paginated(
            &format!(
                "/repos/{}/{}/collaborators?affiliation=all",
                repo.owner, repo.name
            ),
            &token,
        )
        .await?
        .iter()
        .map(collaborator_from)
        .collect()
    }

    async fn get_permissions(&self, repo: &RepoRef, user: &str) -> Result<Permissions, ForgeError> {
        let token = self.auth_token_for(repo).await?;
        let url = self.url(&format!(
            "/repos/{}/{}/collaborators/{user}/permission",
            repo.owner, repo.name
        ));
        let resp = self.send(|| self.client.get(&url), &token).await?;
        let body = ok_json(resp).await?;
        Ok(permissions_from_str(
            body.get("permission")
                .and_then(Value::as_str)
                .unwrap_or("none"),
        ))
    }

    /// App mode: mint a fresh installation token **downscoped** to this one
    /// repository with `contents: read` — a checkout only ever READS the tree
    /// (ADR-0045 clone credential), so it never requests write, regardless of
    /// `read_only` (which governs the fork-PR lockdown downstream, not the
    /// token scope). Requesting write would 422 on any install granted only
    /// `contents: read`. Fixed-token mode hands back the configured token
    /// (dev only: a PAT cannot be downscoped, so `read_only` is advisory there).
    async fn mint_checkout_credential(
        &self,
        repo: &RepoRef,
        read_only: bool,
    ) -> Result<CheckoutCredential, ForgeError> {
        let now = now_unix_secs();
        let (token, minted) = match &self.auth {
            Auth::Token(t) => (t.clone(), false),
            Auth::App { .. } => (
                self.repo_installation_token(repo, serde_json::json!({ "contents": "read" }))
                    .await?,
                true,
            ),
        };
        Ok(CheckoutCredential {
            username: "x-access-token".into(),
            token,
            expires_at: (now + CHECKOUT_CRED_TTL_SECS) * 1000,
            read_only,
            minted,
        })
    }

    /// App mode mints a token for each request, scoped to one repository
    /// (ADR-0076 §9). A fixed token is one long-lived credential.
    async fn mints_repo_tokens(&self, _repo: &RepoRef) -> Result<bool, ForgeError> {
        Ok(matches!(self.auth, Auth::App { .. }))
    }

    /// App mode: an installation token scoped to this one repository with
    /// `contents: write` (ADR-0076 §9). A fixed token cannot be narrowed to
    /// one repository, so it is refused.
    async fn mint_write_credential(
        &self,
        repo: &RepoRef,
    ) -> Result<CheckoutCredential, ForgeError> {
        if !matches!(self.auth, Auth::App { .. }) {
            return Err(ForgeError::Unsupported(
                "a GitHub token connection cannot mint a write token; use GitHub App mode".into(),
            ));
        }
        let token = self
            .repo_installation_token(repo, serde_json::json!({ "contents": "write" }))
            .await?;
        Ok(CheckoutCredential {
            username: "x-access-token".into(),
            token,
            expires_at: (now_unix_secs() + CHECKOUT_CRED_TTL_SECS) * 1000,
            read_only: false,
            minted: true,
        })
    }

    /// App mode, pinned to an installation: mint a token on that
    /// installation for the repository with id `forge_repo_id` only, with
    /// the permissions the server uses (git-bug ea2fa30). GitHub refuses the
    /// mint for a repository the installation does not include, or for a
    /// permission the App lacks; a refusal is `Ok(false)`. It names the
    /// repository by id, so a repository renamed onto the name, or a public
    /// one any token reads, does not pass. The token is revoked at once.
    /// An unpinned App connection or a fixed token proves nothing:
    /// [`Unsupported`](ForgeError::Unsupported).
    async fn prove_reach(&self, repo: &RepoRef, forge_repo_id: u64) -> Result<bool, ForgeError> {
        let (Auth::App { app, .. }, Some(installation_id)) = (&self.auth, self.installation) else {
            return Err(ForgeError::Unsupported(
                "only a GitHub App connection pinned to an installation can prove it reaches a repository"
                    .into(),
            ));
        };
        self.check_owner(repo)?;
        let jwt = sign_app_jwt(app, now_unix_secs())?;
        let url = self.url(&format!(
            "/app/installations/{installation_id}/access_tokens"
        ));
        let body = serde_json::json!({
            "repository_ids": [forge_repo_id],
            "permissions": reach_permissions(),
        });
        let resp = self
            .send(|| self.client.post(&url).json(&body), &jwt)
            .await?;
        let status = resp.status();
        if matches!(status.as_u16(), 403 | 404 | 422) {
            // A secondary rate limit GitHub sent without `Retry-After` is a
            // 403 too: it says nothing of the repository, so it is no
            // refusal.
            let body = error_text(resp).await;
            if status.as_u16() == 403 && body.to_ascii_lowercase().contains("rate limit") {
                return Err(ForgeError::RateLimited {
                    retry_after_secs: None,
                    detail: format!("{status}: {}", scarab_forge::error_body(body.as_bytes())),
                });
            }
            return Ok(false);
        }
        let token = ok_json(resp)
            .await?
            .get("token")
            .and_then(Value::as_str)
            .ok_or_else(|| ForgeError::Api("access_tokens.token missing".into()))?
            .to_string();
        // Not revoked (GitHub did not answer): it expires within the hour,
        // and nothing holds it.
        let _ = self.revoke_credential(repo, &token).await;
        Ok(true)
    }

    /// App mode: `DELETE /installation/token`, authenticated with the token
    /// itself, ends it before its hour is up (ADR-0076 §9). A fixed token
    /// was not minted, and revoking it would break the connection: nothing
    /// is sent.
    async fn revoke_credential(&self, _repo: &RepoRef, token: &str) -> Result<(), ForgeError> {
        if !matches!(self.auth, Auth::App { .. }) {
            return Ok(());
        }
        let url = self.url("/installation/token");
        let resp = self.send(|| self.client.delete(&url), token).await?;
        let status = resp.status();
        // 401: the token expired or was revoked already.
        if status.is_success() || status == reqwest::StatusCode::UNAUTHORIZED {
            Ok(())
        } else {
            Err(ForgeError::Api(format!(
                "revoking an installation token: GitHub answered {status}"
            )))
        }
    }

    /// GHCR (ADR-0018 amendment): derive a push credential for github.com's
    /// own registry. App mode mints an installation token asking for
    /// `packages: write`; token mode hands back the PAT (its scopes are the
    /// operator's contract). Best-effort — GHES (no ghcr.io) and Apps without
    /// the packages permission yield `None`, never an error.
    async fn registry_credential(
        &self,
        repo: &RepoRef,
    ) -> Result<Option<scarab_forge::RegistryCredential>, ForgeError> {
        if self.url("").trim_end_matches('/') != "https://api.github.com" {
            return Ok(None); // GHES: registry host is instance-specific
        }
        let token = match &self.auth {
            Auth::Token(t) => t.clone(),
            Auth::App { app, cache } => {
                if self.check_owner(repo).is_err() {
                    return Ok(None);
                }
                let now = now_unix_secs();
                let jwt = match sign_app_jwt(app, now) {
                    Ok(j) => j,
                    Err(_) => return Ok(None),
                };
                let installation_id = {
                    let cached = self.installation.or_else(|| {
                        cache
                            .lock()
                            .unwrap()
                            .installations
                            .get(&format!("{}/{}", repo.owner, repo.name))
                            .copied()
                    });
                    match cached {
                        Some(id) => id,
                        None => {
                            let url = self
                                .url(&format!("/repos/{}/{}/installation", repo.owner, repo.name));
                            let Ok(resp) = self.send(|| self.client.get(&url), &jwt).await else {
                                return Ok(None);
                            };
                            let Ok(body) = ok_json(resp).await else {
                                return Ok(None);
                            };
                            match body.get("id").and_then(Value::as_u64) {
                                Some(id) => id,
                                None => return Ok(None),
                            }
                        }
                    }
                };
                let url = self.url(&format!(
                    "/app/installations/{installation_id}/access_tokens"
                ));
                let body = serde_json::json!({
                    "repositories": [repo.name],
                    "permissions": { "packages": "write" },
                });
                let Ok(resp) = self.send(|| self.client.post(&url).json(&body), &jwt).await else {
                    return Ok(None);
                };
                let Ok(json) = ok_json(resp).await else {
                    return Ok(None);
                };
                match json.get("token").and_then(Value::as_str) {
                    Some(t) => t.to_string(),
                    None => return Ok(None),
                }
            }
        };
        Ok(Some(scarab_forge::RegistryCredential {
            registry: "ghcr.io".into(),
            username: "x-access-token".into(),
            token,
        }))
    }
}
