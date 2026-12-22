//! [`ForgePort`] for [`ForgejoForge`]: each port call as Forgejo REST
//! requests, and the pure readers and builders of the JSON they exchange.

use async_trait::async_trait;
use scarab_forge::{
    filter_refs, ChangedPaths, CheckoutCredential, Collaborator, Commit, Event, ForgeError,
    ForgePort, ForgeRef, PathsUnknown, Permissions, RefKind, RepoRef, Status, WebhookDelivery,
};
use serde_json::Value;

use crate::client::{more_pages, ok_json, read_capped, refused, refused_answer, MAX_PAGES, PAGE};
use crate::compare::{compare_changed_paths, compare_lists_child_of};
use crate::webhook::normalize;
use crate::ForgejoForge;

/// The `POST /repos/{owner}/{name}/hooks` body — pure, so the one thing that
/// must not be forgotten is assertable without a Forgejo instance: the **secret**
/// in the hook config. Absent it, Forgejo sends unsigned deliveries and the
/// server's endpoint rejects every one with 401.
fn hook_create_body(callback_url: &str, secret: Option<&str>) -> Value {
    let mut config = serde_json::json!({ "url": callback_url, "content_type": "json" });
    if let Some(secret) = secret {
        config["secret"] = serde_json::json!(secret);
    }
    serde_json::json!({
        "type": "forgejo",
        "active": true,
        // The events `normalize` can turn into a canonical Event. Subscribing to
        // more would mean deliveries we answer with `UnsupportedEvent`.
        "events": ["push", "pull_request", "release", "issue_comment"],
        "config": config,
    })
}

/// The callback URL of a hook as returned by `GET /repos/{owner}/{name}/hooks`.
/// Pure, and read from BOTH spellings on purpose.
///
/// Forgejo's published API schema (`swagger.v1.json`, v16 —
/// `16.0.0-dev-626-32363b81+gitea-1.22.0`) declares `Hook.url` at the top level
/// and annotates `Hook.config` with *"Deprecated: use Metadata instead"*. Reading
/// only `config.url` — the shape this adapter originally guessed — means that on
/// an instance which has stopped populating the deprecated map the idempotency
/// check never matches, and every bind/re-bind silently stacks another hook on
/// the repo (each push then fans out into duplicate runs).
fn hook_callback_url(hook: &Value) -> Option<&str> {
    hook.get("url")
        .and_then(Value::as_str)
        .or_else(|| hook.pointer("/config/url").and_then(Value::as_str))
        .filter(|u| !u.is_empty())
}

/// The ids of the hooks a registration deletes, from the repo's hooks
/// listed (every page) after it made its own (`made`, the id Forgejo answered the create
/// with): every hook at a URL it replaces, and every hook at its callback
/// URL but the one with the highest id. Pure.
///
/// Forgejo numbers hooks in the order they are made, so the highest id at
/// the callback URL is the last hook made there. Every registration of the
/// repo lists after its create, so the last one made is in every listing
/// made after it and is never deleted, and the last registration's listing
/// holds every hook made before. Two registrations at once agree on which
/// stays, and the repo keeps one hook. A rule that kept the hook each made
/// would have each delete the other's and leave none.
fn superseded_hooks(
    listed: &[Value],
    made: Option<u64>,
    hook: &scarab_forge::HookRegistration,
) -> Vec<u64> {
    let listed: Vec<(u64, &str)> = listed
        .iter()
        .filter_map(|h| Some((h.get("id")?.as_u64()?, hook_callback_url(h)?)))
        .collect();
    let newest = listed
        .iter()
        .filter(|(_, url)| *url == hook.callback_url)
        .map(|(id, _)| *id)
        .chain(made)
        .max();
    listed
        .into_iter()
        .filter(|(id, url)| match *url == hook.callback_url {
            true => Some(*id) != newest,
            false => hook.replaces.iter().any(|r| r == url),
        })
        .map(|(id, _)| id)
        .collect()
}

/// One page of `/user/repos` as forge coordinates. Pure. Entries missing an owner
/// or name are skipped rather than failing the page — one odd row must not hide
/// every other repo from the pick-list.
fn repos_from_page(body: &Value) -> Vec<RepoRef> {
    body.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    // The same `login`-or-`username` tolerance the webhook
                    // payloads need — Forgejo is inconsistent about which it
                    // sends, and a pick-list that silently drops org repos is
                    // worse than no pick-list.
                    let owner = item
                        .pointer("/owner/login")
                        .or_else(|| item.pointer("/owner/username"))
                        .and_then(Value::as_str)?;
                    let name = item.get("name").and_then(Value::as_str)?;
                    Some(RepoRef {
                        owner: owner.to_string(),
                        name: name.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The lifetime advertised on checkout credentials (the bot token itself does
/// not expire; consumers treat the credential as short-lived regardless).
const CHECKOUT_CRED_TTL_SECS: i64 = 55 * 60;

/// A Forgejo user object → `(numeric id, login)`. Older instances spell the
/// login `username`. An object with no numeric id cannot be pinned, which is an
/// error: dropping it would let a re-sync revoke someone who still has access.
fn user_key(u: &Value) -> Result<(String, String), ForgeError> {
    let id = u
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| ForgeError::Api("user.id missing".into()))?;
    let login = u
        .get("login")
        .or_else(|| u.get("username"))
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| ForgeError::Api("user.login missing".into()))?;
    Ok((id.to_string(), login.to_string()))
}

/// Map Forgejo's permission token to the agnostic flags (same vocabulary as
/// Gitea/GitHub).
fn permissions_from_str(p: &str) -> Permissions {
    match p {
        "admin" | "owner" => Permissions {
            read: true,
            write: true,
            admin: true,
        },
        "write" => Permissions {
            read: true,
            write: true,
            admin: false,
        },
        "read" => Permissions {
            read: true,
            write: false,
            admin: false,
        },
        _ => Permissions {
            read: false,
            write: false,
            admin: false,
        },
    }
}

#[async_trait]
impl ForgePort for ForgejoForge {
    async fn latest_commit(&self, repo: &RepoRef, r#ref: &str) -> Result<Commit, ForgeError> {
        // The commits list accepts any ref in `sha=`; limit=1 gives the tip.
        // The ref is one query value: a `&` or `#` in it must not add
        // parameters or cut the query short.
        let url = self.url(&format!(
            "/repos/{}/{}/commits?sha={}&limit=1&stat=false",
            repo.owner,
            repo.name,
            scarab_forge::encode_url_component(r#ref)
        ));
        let body = self.get_json_conditional(&url).await?;
        let first = body
            .as_array()
            .and_then(|a| a.first())
            .ok_or_else(|| ForgeError::Api(format!("ref {} has no commits", r#ref)))?;
        Ok(Commit {
            sha: first
                .get("sha")
                .and_then(Value::as_str)
                .ok_or_else(|| ForgeError::Api("commit.sha missing".into()))?
                .to_string(),
            message: first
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
        // The raw endpoint serves file bytes directly. Path segments and the
        // ref are encoded: a `?` or `#` in either must not name another ref
        // or cut the URL short, and a `..` segment names no file of the
        // repository.
        let encoded =
            scarab_forge::repo_path_url(path).ok_or_else(|| ForgeError::NotFound(path.into()))?;
        let url = self.url(&format!(
            "/repos/{}/{}/raw/{encoded}?ref={}",
            repo.owner,
            repo.name,
            scarab_forge::encode_url_component(r#ref)
        ));
        let (status, bytes) = self.get_conditional(&url).await?;
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ForgeError::NotFound(path.to_string()));
        }
        if !status.is_success() {
            return Err(refused(status, &bytes));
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
        let url = self.url(&format!("/repos/{}/{}", repo.owner, repo.name));
        let resp = self.send(|| self.client.get(&url)).await?;
        // No repository has the name for this credential: told apart from a
        // forge that did not answer, which says nothing about the name.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ForgeError::NotFound(format!(
                "repository {}/{}",
                repo.owner, repo.name
            )));
        }
        scarab_forge::repository_identity_from(repo, &ok_json(resp).await?)
    }

    async fn repository_named_by_id(&self, _via: &RepoRef, id: u64) -> Result<RepoRef, ForgeError> {
        let url = self.url(&format!("/repositories/{id}"));
        let resp = self.send(|| self.client.get(&url)).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ForgeError::NotFound(format!("repository id {id}")));
        }
        let answer = ok_json(resp).await?;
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

    async fn repository_owner(
        &self,
        repo: &RepoRef,
    ) -> Result<scarab_forge::RepoOwner, ForgeError> {
        let url = self.url(&format!("/repos/{}/{}", repo.owner, repo.name));
        let resp = self.send(|| self.client.get(&url)).await?;
        // A repository the credential cannot see (deleted, or no longer
        // shared) is told apart from a forge that did not answer, so a
        // caller can stop reading it.
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(ForgeError::NotFound(format!(
                "repository {}/{}",
                repo.owner, repo.name
            )));
        }
        let answer = ok_json(resp).await?;
        let repo_id = scarab_forge::repository_id_from(repo, &answer)?;
        let owner_id = answer
            .pointer("/owner/id")
            .and_then(Value::as_u64)
            .ok_or_else(|| ForgeError::Api("the repository's owner id is missing".into()))?;
        Ok(scarab_forge::RepoOwner { repo_id, owner_id })
    }

    async fn default_branch(&self, repo: &RepoRef) -> Result<String, ForgeError> {
        let url = self.url(&format!("/repos/{}/{}", repo.owner, repo.name));
        self.get_json_conditional(&url)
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
        let url = self.url(&format!(
            "/repos/{}/{}/contents/{encoded}?ref={}",
            repo.owner,
            repo.name,
            scarab_forge::encode_url_component(r#ref)
        ));
        let resp = self.send(|| self.client.get(&url)).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(vec![]); // absent directory => empty by contract
        }
        let body = ok_json(resp).await?;
        Ok(body
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| e.get("path").and_then(Value::as_str).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    async fn list_refs(
        &self,
        repo: &RepoRef,
        query: Option<&str>,
    ) -> Result<Vec<ForgeRef>, ForgeError> {
        // Forgejo has no name-search param and paginates at `limit=50`; page each
        // collection until an EMPTY page (see [`more_pages`]). Branch tips live at
        // `commit.id`, tag tips at `commit.sha` — accept either (the published
        // schema types `Branch.commit` as `PayloadCommit` with `id`, and
        // `Tag.commit` as `CommitMeta` with `sha`). Filter by `query` after fetch.
        let mut refs = Vec::new();
        for (kind, coll) in [(RefKind::Branch, "branches"), (RefKind::Tag, "tags")] {
            let mut page = 1;
            loop {
                let url = self.url(&format!(
                    "/repos/{}/{}/{coll}?page={page}&limit={PAGE}",
                    repo.owner, repo.name
                ));
                let resp = self.send(|| self.client.get(&url)).await?;
                let body = ok_json(resp).await?;
                let items = body.as_array().cloned().unwrap_or_default();
                let n = items.len();
                for item in items {
                    let name = item.get("name").and_then(Value::as_str);
                    let sha = item
                        .pointer("/commit/sha")
                        .or_else(|| item.pointer("/commit/id"))
                        .and_then(Value::as_str);
                    if let (Some(name), Some(sha)) = (name, sha) {
                        refs.push(ForgeRef {
                            kind,
                            name: name.to_string(),
                            sha: sha.to_string(),
                        });
                    }
                }
                if !more_pages(page, n) {
                    break;
                }
                page += 1;
            }
        }
        Ok(filter_refs(refs, query))
    }

    /// Whether `sha` is in `branch`'s history, on positive evidence only:
    /// the branch points at it, or `GET /repos/{o}/{r}/compare/{sha}...{branch}`
    /// lists a commit whose parents include it ([`compare_lists_child_of`]).
    /// An empty list proves nothing: Forgejo answers one when the two share
    /// no history (an orphan commit pushed with a pull request), and that
    /// commit must stay fork code. A `404`, or an answer past
    /// [`COMPARE_BODY_MAX_BYTES`](scarab_forge::COMPARE_BODY_MAX_BYTES), is
    /// `false`.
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
        if self
            .ref_commit(repo, RefKind::Branch, branch)
            .await?
            .as_deref()
            == Some(sha)
        {
            return Ok(true);
        }
        let url = self.url(&format!(
            "/repos/{}/{}/compare/{sha}...{path}?verification=false",
            repo.owner, repo.name
        ));
        let resp = self.send(|| self.client.get(&url)).await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        let Some(body) = read_capped(resp, scarab_forge::COMPARE_BODY_MAX_BYTES).await? else {
            return Ok(false);
        };
        if !status.is_success() {
            return Err(ForgeError::Api(format!(
                "{status}: {}",
                String::from_utf8_lossy(&body)
            )));
        }
        let sha = sha.to_string();
        tokio::task::spawn_blocking(move || compare_lists_child_of(&body, &sha))
            .await
            .map_err(|e| ForgeError::Api(e.to_string()))?
    }

    /// `GET /repos/{o}/{r}/branches/{name}` or `/tags/{name}` (`404` when there
    /// is no such ref). The tip is read as [`list_refs`](Self::list_refs) reads
    /// it: `commit.id` for a branch, `commit.sha` for a tag, which is the
    /// commit an annotated tag points at. An answer for another name is read
    /// as no such ref.
    async fn ref_commit(
        &self,
        repo: &RepoRef,
        kind: RefKind,
        name: &str,
    ) -> Result<Option<String>, ForgeError> {
        let Some(path) = scarab_forge::ref_name_path(name) else {
            return Ok(None);
        };
        let coll = match kind {
            RefKind::Branch => "branches",
            RefKind::Tag => "tags",
        };
        let url = self.url(&format!(
            "/repos/{}/{}/{coll}/{path}",
            repo.owner, repo.name
        ));
        let resp = self.send(|| self.client.get(&url)).await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = ok_json(resp).await?;
        if body.get("name").and_then(Value::as_str) != Some(name) {
            return Ok(None);
        }
        body.pointer("/commit/sha")
            .or_else(|| body.pointer("/commit/id"))
            .and_then(Value::as_str)
            .map(|sha| Some(sha.to_string()))
            .ok_or_else(|| ForgeError::Api(format!("{coll} entry `{name}` has no commit")))
    }

    /// REAL webhook registration (ADR-0046): Forgejo has no single-app
    /// webhook, so each repo gets one. Idempotent: the repo ends with exactly
    /// one hook for the callback URL, and none for a URL it replaces.
    ///
    /// The hook carries the secret in its config, which is what makes its
    /// deliveries verifiable; without it the server answers every delivery
    /// with 401. Forgejo never returns a hook's secret, and its hook edit
    /// (`PATCH`) answers 200 but keeps the old secret (measured on Forgejo
    /// 16.0.1), so an existing hook is replaced, not edited (git-bug
    /// 27006cc). The new hook is created before the old ones are deleted: a
    /// failure part way leaves a hook that delivers, and the server's startup
    /// pass, which moves every repository's hook, does not leave a repository
    /// with none. A push in the moment between may be delivered twice.
    ///
    /// The hooks are listed after the create, and [`superseded_hooks`]
    /// decides which go, so two registrations of one repository at once
    /// (the startup move and Register webhook, or a mover whose lease lapsed
    /// and the replica that took it over) leave one hook between them
    /// (review A1). Listed before the create, each kept the hook it made,
    /// and the repository was left with two, each delivering every event.
    async fn register_webhook(
        &self,
        repo: &RepoRef,
        hook: &scarab_forge::HookRegistration,
    ) -> Result<(), ForgeError> {
        let hooks_path = format!("/repos/{}/{}/hooks", repo.owner, repo.name);
        let hooks_url = self.url(&hooks_path);
        let body = hook_create_body(&hook.callback_url, hook.secret.as_deref());
        let resp = self
            .send(|| self.client.post(&hooks_url).json(&body))
            .await?;
        let made = ok_json(resp).await?.get("id").and_then(Value::as_u64);
        let hooks = self.get_all_pages(&hooks_path).await?;
        for id in superseded_hooks(&hooks, made, hook) {
            let hook_url = format!("{hooks_url}/{id}");
            let resp = self.send(|| self.client.delete(&hook_url)).await?;
            let status = resp.status();
            // Gone already (a concurrent delete) is what was wanted.
            if !status.is_success() && status != reqwest::StatusCode::NOT_FOUND {
                return Err(refused_answer(resp).await);
            }
        }
        Ok(())
    }

    async fn remove_webhooks(&self, repo: &RepoRef, urls: &[String]) -> Result<(), ForgeError> {
        let hooks_path = format!("/repos/{}/{}/hooks", repo.owner, repo.name);
        let hooks_url = self.url(&hooks_path);
        let hooks = self.get_all_pages(&hooks_path).await?;
        let doomed: Vec<u64> = hooks
            .iter()
            .filter(|h| hook_callback_url(h).is_some_and(|url| urls.iter().any(|u| u == url)))
            .filter_map(|h| h.get("id").and_then(Value::as_u64))
            .collect();
        for id in doomed {
            let hook_url = format!("{hooks_url}/{id}");
            let resp = self.send(|| self.client.delete(&hook_url)).await?;
            let status = resp.status();
            // Gone already (a concurrent delete) is what was wanted.
            if !status.is_success() && status != reqwest::StatusCode::NOT_FOUND {
                return Err(refused_answer(resp).await);
            }
        }
        Ok(())
    }

    async fn webhook_urls(&self, repo: &RepoRef) -> Result<Vec<String>, ForgeError> {
        let hooks = self
            .get_all_pages(&format!("/repos/{}/{}/hooks", repo.owner, repo.name))
            .await?;
        Ok(hooks
            .iter()
            .filter_map(hook_callback_url)
            .map(str::to_string)
            .collect())
    }

    /// Every repo the configured token can reach, via `/user/repos` — the
    /// token-holder's own repos plus those its org memberships and collaborations
    /// grant. Paginated to the end.
    ///
    /// This is the Forgejo half of the capability GitHub already had (ADR-0060):
    /// it is what lets the bind UI offer a **pick-list** instead of asking an
    /// admin to type `owner/name` correctly, and what makes re-sync mean something
    /// on a Forgejo connection.
    async fn list_accessible_repos(&self) -> Result<Vec<RepoRef>, ForgeError> {
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let url = self.url(&format!("/user/repos?page={page}&limit={PAGE}"));
            let resp = self.send(|| self.client.get(&url)).await?;
            let body = ok_json(resp).await?;
            let n = body.as_array().map(Vec::len).unwrap_or(0);
            out.extend(repos_from_page(&body));
            if !more_pages(page, n) {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    async fn normalize_event(&self, raw: WebhookDelivery) -> Result<Event, ForgeError> {
        normalize(&raw)
    }

    /// `GET /repos/{o}/{r}/compare/{before}...{after}?verification=false`,
    /// one request (signature checks are the expensive part of the answer
    /// and are not needed). The body is read up to
    /// [`COMPARE_BODY_MAX_BYTES`](scarab_forge::COMPARE_BODY_MAX_BYTES), then
    /// [`compare_changed_paths`] decides. A 404 is
    /// [`NotFound`](PathsUnknown::NotFound): after a forced push Forgejo may
    /// no longer have `before`. Any other failure is
    /// [`ForgeError`](PathsUnknown::ForgeError).
    async fn push_changed_paths(&self, repo: &RepoRef, before: &str, after: &str) -> ChangedPaths {
        if let Some(answer) = scarab_forge::push_ids_answer(before, after) {
            return answer;
        }
        let unknown = ChangedPaths::Unknown;
        let url = self.url(&format!(
            "/repos/{}/{}/compare/{before}...{after}?verification=false",
            repo.owner, repo.name
        ));
        let Ok(resp) = self.send(|| self.client.get(&url)).await else {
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
            Ok(Some(body)) => {
                let (before, after) = (before.to_string(), after.to_string());
                tokio::task::spawn_blocking(move || compare_changed_paths(&before, &after, &body))
                    .await
                    .unwrap_or(unknown(PathsUnknown::ForgeError))
            }
            Ok(None) => unknown(PathsUnknown::TooLarge),
            Err(_) => unknown(PathsUnknown::ForgeError),
        }
    }

    /// `GET /repos/{o}/{r}/pulls/{index}`: the pull request's head commit.
    async fn pull_request_head(&self, repo: &RepoRef, number: u64) -> Result<String, ForgeError> {
        let url = self.url(&format!(
            "/repos/{}/{}/pulls/{number}",
            repo.owner, repo.name
        ));
        let body = ok_json(self.send(|| self.client.get(&url)).await?).await?;
        scarab_forge::pull_request_head_sha(&body)
    }

    /// `GET /repos/{o}/{r}/pulls/{n}`: where the head lives, for fork
    /// detection at dispatch (ADR-0086 §9).
    async fn pull_request_origin(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<scarab_forge::PullRequestOrigin, ForgeError> {
        let url = self.url(&format!(
            "/repos/{}/{}/pulls/{number}",
            repo.owner, repo.name
        ));
        let body = ok_json(self.send(|| self.client.get(&url)).await?).await?;
        scarab_forge::pull_request_origin(&body)
    }

    /// `GET /repos/{o}/{r}/pulls/{index}/files`, walked to an empty page
    /// ([`more_pages`]), or until [`CHANGED_PATHS_MAX`](scarab_forge::CHANGED_PATHS_MAX)
    /// files. A walk that hits the page ceiling first is an error: the list
    /// would not be whole.
    async fn pull_request_files(
        &self,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Option<Vec<String>>, ForgeError> {
        let mut paths = Vec::new();
        let mut files = 0usize;
        let mut page = 1;
        loop {
            let url = self.url(&format!(
                "/repos/{}/{}/pulls/{number}/files?page={page}&limit={PAGE}",
                repo.owner, repo.name
            ));
            let body = ok_json(self.send(|| self.client.get(&url)).await?).await?;
            let items = body
                .as_array()
                .ok_or_else(|| ForgeError::Api("pull request files: expected a list".into()))?;
            files += items.len();
            if files >= scarab_forge::CHANGED_PATHS_MAX {
                return Ok(None);
            }
            for file in items {
                for key in ["filename", "previous_filename"] {
                    if let Some(p) = file.get(key).and_then(Value::as_str) {
                        paths.push(p.to_string());
                    }
                }
            }
            if items.is_empty() {
                return Ok(Some(paths));
            }
            if !more_pages(page, items.len()) {
                return Err(ForgeError::Api(format!(
                    "pull request files: more than {MAX_PAGES} pages"
                )));
            }
            page += 1;
        }
    }

    async fn set_status(
        &self,
        repo: &RepoRef,
        commit: &Commit,
        status: Status,
    ) -> Result<(), ForgeError> {
        let url = self.url(&format!(
            "/repos/{}/{}/statuses/{}",
            repo.owner, repo.name, commit.sha
        ));
        // Forgejo speaks the same four commit-status tokens.
        let mut body = serde_json::json!({
            "state": status.state.as_wire(),
            "context": status.context,
            "target_url": status.target_url,
        });
        if let Some(description) = &status.description {
            body["description"] = scarab_forge::cap_status_description(description).into();
        }
        let resp = self.send(|| self.client.post(&url).json(&body)).await?;
        ok_json(resp).await.map(|_| ())
    }

    /// Forgejo has no deployments API — accepted and ignored ("Forgejo
    /// ignores what it can't render", ADR-0046). Deployment history is
    /// Scarab's own durable record (ADR-0024) either way.
    async fn create_deployment(
        &self,
        _repo: &RepoRef,
        _environment: &str,
    ) -> Result<(), ForgeError> {
        Ok(())
    }

    async fn post_comment(&self, repo: &RepoRef, issue: u64, body: &str) -> Result<(), ForgeError> {
        let url = self.url(&format!(
            "/repos/{}/{}/issues/{issue}/comments",
            repo.owner, repo.name
        ));
        let payload = serde_json::json!({ "body": body });
        let resp = self.send(|| self.client.post(&url).json(&payload)).await?;
        ok_json(resp).await.map(|_| ())
    }

    /// An org first, then a user: `/orgs/{name}` answers 404 for a user.
    /// Forgejo answers a renamed account's old name with a redirect to the
    /// new one, which is followed, so the answer names the account now.
    async fn account(&self, login: &str) -> Result<scarab_forge::ForgeAccount, ForgeError> {
        let name = scarab_forge::encode_url_component(login);
        let org_url = self.url(&format!("/orgs/{name}"));
        let org = self.send(|| self.client.get(&org_url)).await?;
        let (body, keys) = if org.status() == reqwest::StatusCode::NOT_FOUND {
            let user_url = self.url(&format!("/users/{name}"));
            let user = ok_json(self.send(|| self.client.get(&user_url)).await?).await?;
            (user, ["login", "username"])
        } else {
            (ok_json(org).await?, ["username", "name"])
        };
        let id = body
            .get("id")
            .and_then(Value::as_u64)
            .filter(|id| *id > 0)
            .ok_or_else(|| ForgeError::Api(format!("account `{login}`: id missing")))?;
        let login = keys
            .iter()
            .find_map(|k| {
                body.get(k)
                    .and_then(Value::as_str)
                    .filter(|l| !l.is_empty())
            })
            .ok_or_else(|| ForgeError::Api(format!("account `{login}`: login missing")))?;
        Ok(scarab_forge::ForgeAccount {
            id,
            login: login.to_string(),
        })
    }

    /// `GET /orgs/{org}/teams`, once the account named `org` answers with id
    /// `account_id`, so a name another account took over lists nothing.
    async fn list_teams(
        &self,
        org: &str,
        account_id: u64,
    ) -> Result<Vec<scarab_forge::ForgeTeam>, ForgeError> {
        let account = self.account(org).await?;
        if account.id != account_id {
            return Err(ForgeError::Api(format!(
                "the account Forgejo names `{org}` is not the one the connection serves"
            )));
        }
        let org = account.login;
        self.get_team_pages(
            &format!("/orgs/{}/teams", scarab_forge::encode_url_component(&org)),
            usize::MAX,
        )
        .await?
        .iter()
        .map(|t| {
            let id = t.get("id").and_then(Value::as_u64);
            let name = t.get("name").and_then(Value::as_str);
            match (id, name) {
                (Some(id), Some(name)) => Ok(scarab_forge::ForgeTeam {
                    id,
                    path: format!("{org}/{name}"),
                }),
                _ => Err(ForgeError::Api("a team has no id or no name".into())),
            }
        })
        .collect()
    }

    /// `GET /teams/{id}/members`, to an empty page, once `GET /teams/{id}`
    /// says the team belongs to organization `account_id`. A team's id is
    /// unique on the instance, not in the organization, and the token may
    /// read teams of several.
    async fn team_members(
        &self,
        account_id: u64,
        team_id: u64,
        most: usize,
    ) -> Result<Vec<scarab_forge::TeamMember>, ForgeError> {
        let team = self.get_team(team_id).await?;
        let owner = team.pointer("/organization/id").and_then(Value::as_u64);
        if owner != Some(account_id) {
            return Err(ForgeError::NotFound(format!(
                "Forgejo does not say team {team_id} belongs to the organization the connection \
                 serves"
            )));
        }
        self.get_team_pages(&format!("/teams/{team_id}/members"), most)
            .await?
            .iter()
            .map(|u| {
                let (external_id, login) = user_key(u)?;
                Ok(scarab_forge::TeamMember { external_id, login })
            })
            .collect()
    }

    /// Forgejo has no single "everyone with access" list, so this assembles
    /// one: explicit collaborators, plus — for an org-owned repo — the members
    /// of every team on it, or — for a user-owned repo — its owner. Each
    /// person's EFFECTIVE level then comes from the per-user permission
    /// endpoint, which sees team- and owner-derived access the collaborators
    /// list does not. Without the teams, everyone with team access would be
    /// absent and a re-sync would revoke them.
    async fn list_collaborators(&self, repo: &RepoRef) -> Result<Vec<Collaborator>, ForgeError> {
        let base = format!("/repos/{}/{}", repo.owner, repo.name);
        let mut users: std::collections::BTreeMap<String, String> = Default::default();
        for u in self.get_all_pages(&format!("{base}/collaborators")).await? {
            let (id, login) = user_key(&u)?;
            users.insert(id, login);
        }
        // Org or user? `/orgs/{name}` answers 404 for a user — the one status
        // here that is an answer rather than a failure.
        let org_url = self.url(&format!("/orgs/{}", repo.owner));
        let org = self.send(|| self.client.get(&org_url)).await?;
        if org.status() == reqwest::StatusCode::NOT_FOUND {
            let owner_url = self.url(&format!("/users/{}", repo.owner));
            let owner = ok_json(self.send(|| self.client.get(&owner_url)).await?).await?;
            let (id, login) = user_key(&owner)?;
            users.insert(id, login);
        } else {
            ok_json(org).await?;
            for team in self.get_list(&format!("{base}/teams")).await? {
                let team_id = team
                    .get("id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| ForgeError::Api("team.id missing".into()))?;
                for u in self
                    .get_all_pages(&format!("/teams/{team_id}/members"))
                    .await?
                {
                    let (id, login) = user_key(&u)?;
                    users.insert(id, login);
                }
            }
        }
        let mut out = Vec::with_capacity(users.len());
        for (external_id, login) in users {
            let permissions = self.get_permissions(repo, &login).await?;
            out.push(Collaborator {
                external_id,
                login,
                permissions,
            });
        }
        Ok(out)
    }

    async fn get_permissions(&self, repo: &RepoRef, user: &str) -> Result<Permissions, ForgeError> {
        let url = self.url(&format!(
            "/repos/{}/{}/collaborators/{user}/permission",
            repo.owner, repo.name
        ));
        let resp = self.send(|| self.client.get(&url)).await?;
        let body = ok_json(resp).await?;
        Ok(permissions_from_str(
            body.get("permission")
                .and_then(Value::as_str)
                .unwrap_or("none"),
        ))
    }

    /// The checkout credential is the configured **repo-scoped access token**
    /// (ADR-0046: "repo-scoped access token / short OAuth token"). Forgejo
    /// cannot downscope a token per call, so the admin registers a token with
    /// the right scope (a read-only bot for fork isolation); `read_only` is
    /// the contract the admin's token must satisfy.
    async fn mint_checkout_credential(
        &self,
        _repo: &RepoRef,
        read_only: bool,
    ) -> Result<CheckoutCredential, ForgeError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Ok(CheckoutCredential {
            // Forgejo accepts the token as the basic-auth username with any
            // password, or as the password with the bot's name — use the
            // token-as-password convention with a fixed username.
            username: "scarab".into(),
            token: self.token.clone(),
            expires_at: (now + CHECKOUT_CRED_TTL_SECS) * 1000,
            read_only,
            // The configured token itself: long-lived.
            minted: false,
        })
    }

    /// Forgejo serves its container registry on the instance host itself
    /// (ADR-0018 amendment): the configured token pushes there — its
    /// `write:package` scope is the operator's contract.
    async fn registry_credential(
        &self,
        _repo: &RepoRef,
    ) -> Result<Option<scarab_forge::RegistryCredential>, ForgeError> {
        let host = self
            .base_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_string();
        Ok(Some(scarab_forge::RegistryCredential {
            registry: host,
            username: "scarab".into(),
            token: self.token.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_registered_hook_carries_the_verification_secret() {
        // The whole point of registration is a delivery the server ACCEPTS. Ours
        // are HMAC-verified, so a hook without the secret is a hook whose every
        // delivery 401s — registration would look successful and no push would
        // ever start a run.
        let body = hook_create_body("https://scarab.example/webhooks/forgejo", Some("s3cret"));
        assert_eq!(body["config"]["secret"], "s3cret");
        assert_eq!(
            body["config"]["url"],
            "https://scarab.example/webhooks/forgejo"
        );
        assert_eq!(body["config"]["content_type"], "json", "JSON, not form");
        assert_eq!(body["active"], true);
        // Exactly the events `normalize` can map; anything else would be a
        // delivery we answer with UnsupportedEvent.
        let events: Vec<&str> = body["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e.as_str().unwrap())
            .collect();
        assert_eq!(
            events,
            vec!["push", "pull_request", "release", "issue_comment"]
        );

        // With no secret configured the key is absent rather than empty — an
        // empty-string secret would make Forgejo sign with "" and the mismatch
        // would read as tampering instead of misconfiguration.
        let unsigned = hook_create_body("https://scarab.example/webhooks/forgejo", None);
        assert!(unsigned["config"].get("secret").is_none());
    }

    #[test]
    fn accessible_repos_accept_either_owner_spelling_and_skip_junk() {
        // Forgejo is inconsistent about `login` vs `username`; a pick-list that
        // dropped every org repo because of that would be worse than none.
        let page = json!([
            { "name": "web", "owner": { "login": "acme" } },
            { "name": "api", "owner": { "username": "acme" } },
            { "name": "orphan" },
            { "owner": { "login": "acme" } },
        ]);
        assert_eq!(
            repos_from_page(&page),
            vec![
                RepoRef {
                    owner: "acme".into(),
                    name: "web".into()
                },
                RepoRef {
                    owner: "acme".into(),
                    name: "api".into()
                },
            ]
        );
        // A non-array body (an error object) yields nothing, not a panic.
        assert!(repos_from_page(&json!({ "message": "unauthorized" })).is_empty());
    }

    /// Pins the `Hook` shape against Forgejo's PUBLISHED schema
    /// (`https://codeberg.org/swagger.v1.json`, reported version
    /// `16.0.0-dev-626-32363b81+gitea-1.22.0`), where `Hook` carries `url` at the
    /// top level and `config` is documented as *"Deprecated: use Metadata
    /// instead"*. Reading only the deprecated map is how re-binding a repo ends up
    /// stacking duplicate hooks — the idempotency check silently never matches.
    #[test]
    fn a_listed_hook_is_matched_by_either_url_spelling() {
        let modern = json!({
            "id": 7,
            "type": "forgejo",
            "url": "https://scarab.example/webhooks/forgejo",
            "active": true,
        });
        let legacy = json!({
            "id": 8,
            "type": "gitea",
            "config": { "url": "https://scarab.example/webhooks/forgejo", "content_type": "json" },
        });
        for hook in [&modern, &legacy] {
            assert_eq!(
                hook_callback_url(hook),
                Some("https://scarab.example/webhooks/forgejo"),
                "both spellings must match, or bind stacks duplicate hooks: {hook}"
            );
        }
        // A hook with neither (or an empty url) matches nothing rather than
        // matching everything — a false positive would SKIP registration.
        assert_eq!(hook_callback_url(&json!({ "id": 9 })), None);
        assert_eq!(hook_callback_url(&json!({ "url": "" })), None);
    }

    #[test]
    fn permission_tokens_map_to_agnostic_flags() {
        assert!(permissions_from_str("owner").admin);
        assert!(permissions_from_str("admin").admin);
        let w = permissions_from_str("write");
        assert!(w.write && !w.admin);
        assert!(!permissions_from_str("none").read);
    }
}
