//! [`ForgePort`]: the outbound port to a code forge.

use async_trait::async_trait;

use crate::access::{
    CheckoutCredential, Collaborator, ForgeTeam, Permissions, RegistryCredential, TeamMember,
};
use crate::changed_paths::{ChangedPaths, PathsUnknown};
use crate::error::ForgeError;
use crate::event::{Event, WebhookDelivery};
use crate::preflight;
use crate::pull_request::PullRequestOrigin;
use crate::refs::{Commit, ForgeRef, RefKind, RepoRef};
use crate::status::Status;

/// A repository hook Scarab asks a forge to deliver to.
///
/// Not `Debug`: it holds the secret the forge signs deliveries with.
pub struct HookRegistration {
    /// Where the forge posts deliveries.
    pub callback_url: String,
    /// The HMAC secret the forge signs each delivery with. `None` makes a hook
    /// whose deliveries are unsigned, which no Scarab endpoint accepts.
    pub secret: Option<String>,
    /// Earlier callback URLs of this Scarab whose hooks on the repo this one
    /// replaces: they are removed once it is created.
    pub replaces: Vec<String>,
}

/// The id in a forge's answer for repository `repo` (`GET
/// /repos/{owner}/{name}` on GitHub and Forgejo), checked against the name
/// asked for: both forges answer for a renamed repository's old name with
/// the repository it is now, whose id is not the one asked about (flow
/// audit B11). Names compare ignoring ASCII case, as the forges do.
pub fn repository_id_from(repo: &RepoRef, answer: &serde_json::Value) -> Result<u64, ForgeError> {
    let asked = format!("{}/{}", repo.owner, repo.name);
    let named = answer
        .get("full_name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ForgeError::Api("the repository's full_name is missing".into()))?;
    if !named.eq_ignore_ascii_case(&asked) {
        return Err(ForgeError::Api(format!(
            "the forge answered for `{asked}` with `{named}`: renamed on the forge"
        )));
    }
    answer
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| ForgeError::Api("the repository's id is missing".into()))
}

/// What the forge says of the repository a name points at now: its id, and
/// what the same answer tells about it ([`ForgePort::repository_identity`]).
/// A field the forge did not report is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoIdentityRead {
    /// The forge's own id of the repository.
    pub id: u64,
    /// The id of the account that owns it.
    pub owner_id: Option<u64>,
    /// That account's login now.
    pub owner_login: Option<String>,
    /// When it was created, as the forge reports it (RFC 3339).
    pub created_at: Option<String>,
}

/// [`RepoIdentityRead`] from a forge's answer for repository `repo` (`GET
/// /repos/{owner}/{name}` on GitHub and Forgejo), the id checked as
/// [`repository_id_from`] checks it.
pub fn repository_identity_from(
    repo: &RepoRef,
    answer: &serde_json::Value,
) -> Result<RepoIdentityRead, ForgeError> {
    let id = repository_id_from(repo, answer)?;
    let text = |pointer: &str| {
        answer
            .pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    Ok(RepoIdentityRead {
        id,
        owner_id: answer
            .pointer("/owner/id")
            .and_then(serde_json::Value::as_u64),
        owner_login: text("/owner/login").or_else(|| text("/owner/username")),
        created_at: text("/created_at"),
    })
}

/// A repository's id and its owner's id, from one answer of the forge
/// ([`ForgePort::repository_owner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoOwner {
    pub repo_id: u64,
    pub owner_id: u64,
}

/// A forge account as the forge names it now: its immutable id and its
/// current login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeAccount {
    pub id: u64,
    pub login: String,
}

/// Outbound port to a code forge, expressed as **forge-agnostic capabilities**
/// (ADR-0046): resolve a ref to a commit, read a file/dir at a ref, post a
/// status, ingest a normalized event, register a webhook, mint a scoped
/// checkout credential. No vendor vocabulary (App/installation/JWT) appears
/// here — each adapter satisfies the capabilities however its vendor allows,
/// and the shared [`contract`] suite keeps every adapter honest.
/// `async-trait` keeps it `dyn`-safe.
#[async_trait]
pub trait ForgePort: Send + Sync {
    async fn latest_commit(&self, repo: &RepoRef, r#ref: &str) -> Result<Commit, ForgeError>;

    /// The repo's default branch name (`main`, not `refs/heads/main`), as the
    /// forge reports it now. A cron fire asks this every time rather than
    /// keeping it, so a renamed or switched default branch is followed
    /// without a webhook (git-bug 5d5fc8a). Defaults to
    /// [`Unsupported`](ForgeError::Unsupported).
    async fn default_branch(&self, _repo: &RepoRef) -> Result<String, ForgeError> {
        Err(ForgeError::Unsupported("reading the default branch".into()))
    }

    /// The forge's own id of the repository `repo` names now (flow audit
    /// B11), read with the connection's credential. A repository deleted and
    /// created again under the name has another id; one renamed keeps it.
    /// An answer for another name (a forge that follows a renamed
    /// repository to its new name) is an error, not that repository's id.
    /// Defaults to [`Unsupported`](ForgeError::Unsupported).
    async fn repository_id(&self, _repo: &RepoRef) -> Result<u64, ForgeError> {
        Err(ForgeError::Unsupported("reading a repository's id".into()))
    }

    /// What the forge says of the repository `repo` names now: its id, its
    /// owner and when it was created ([`RepoIdentityRead`]), read with the
    /// connection's credential and checked as
    /// [`repository_id`](Self::repository_id) is. A name no repository has
    /// for this credential is [`NotFound`](ForgeError::NotFound) where the
    /// adapter tells it apart. The default reads
    /// [`repository_id`](Self::repository_id) and reports nothing else.
    async fn repository_identity(&self, repo: &RepoRef) -> Result<RepoIdentityRead, ForgeError> {
        Ok(RepoIdentityRead {
            id: self.repository_id(repo).await?,
            owner_id: None,
            owner_login: None,
            created_at: None,
        })
    }

    /// The `owner/name` the repository with forge id `id` has now, asked
    /// through the connection that reaches `via` (`GET /repositories/{id}`):
    /// what tells a repository renamed away from a name from one deleted.
    /// [`NotFound`](ForgeError::NotFound) when no repository has the id for
    /// this credential. Defaults to [`Unsupported`](ForgeError::Unsupported).
    async fn repository_named_by_id(
        &self,
        _via: &RepoRef,
        _id: u64,
    ) -> Result<RepoRef, ForgeError> {
        Err(ForgeError::Unsupported(
            "reading a repository by its id".into(),
        ))
    }

    /// The forge's id of the repository `repo` names now and of the account
    /// that owns it, from one read with the connection's credential, checked
    /// as [`repository_id`](Self::repository_id) is. It ties a Forgejo
    /// connection's account to a repository whose id was recorded when it
    /// was enabled. Defaults to [`Unsupported`](ForgeError::Unsupported).
    async fn repository_owner(&self, _repo: &RepoRef) -> Result<RepoOwner, ForgeError> {
        Err(ForgeError::Unsupported(
            "reading a repository's owner".into(),
        ))
    }

    async fn read_file_at_ref(
        &self,
        repo: &RepoRef,
        r#ref: &str,
        path: &str,
    ) -> Result<Vec<u8>, ForgeError>;

    /// List the paths of entries directly under `dir` at `ref` (e.g. every file
    /// in `.scarab/`). Used to discover the multiple pipelines a repo may commit.
    /// Returns full repo-relative paths; an absent directory yields an empty list.
    async fn list_dir_at_ref(
        &self,
        repo: &RepoRef,
        r#ref: &str,
        dir: &str,
    ) -> Result<Vec<String>, ForgeError>;

    /// List the repo's branches and tags, each with the commit it points at
    /// (ADR-0046) — the source for a searchable ref picker. `query`, when set,
    /// is a case-insensitive substring the ref name must contain; adapters
    /// whose forge API has no server-side name search filter after fetching.
    /// Ordering is unspecified — the caller sorts and labels.
    async fn list_refs(
        &self,
        repo: &RepoRef,
        query: Option<&str>,
    ) -> Result<Vec<ForgeRef>, ForgeError>;

    /// The commit the branch or tag (`kind`) called exactly `name` points at,
    /// or `None` when the repository has no such ref; an annotated tag gives
    /// the commit it points at. One ref, for fork detection at dispatch
    /// (ADR-0086 §9), where listing every branch and tag per dispatch costs
    /// a page walk. The default reads [`list_refs`](Self::list_refs) and keeps
    /// the exact name; the GitHub and Forgejo adapters ask for the one ref.
    async fn ref_commit(
        &self,
        repo: &RepoRef,
        kind: RefKind,
        name: &str,
    ) -> Result<Option<String>, ForgeError> {
        Ok(self
            .list_refs(repo, Some(name))
            .await?
            .into_iter()
            .find(|r| r.kind == kind && r.name == name)
            .map(|r| r.sha))
    }

    /// Whether commit `sha` is in the history of branch `branch`: the branch
    /// points at it or at a descendant of it. For fork detection at dispatch
    /// (ADR-0086 §9, GH 316): a commit merged into the default branch is the
    /// repository's code, whether or not a branch or tag still points at it.
    /// `false` when the forge has no such branch or commit. The default
    /// answers `false`, so a forge that cannot tell keeps such a commit fork
    /// code.
    async fn commit_in_branch(
        &self,
        _repo: &RepoRef,
        _branch: &str,
        _sha: &str,
    ) -> Result<bool, ForgeError> {
        Ok(false)
    }

    /// The callback URLs of `repo`'s webhooks, as the forge lists them: what
    /// the server's start checks before it registers a hook again
    /// (pre-release review 0.14.0 C-6). Defaults to
    /// [`Unsupported`](ForgeError::Unsupported) (a GitHub App's hooks are not
    /// per repository).
    async fn webhook_urls(&self, _repo: &RepoRef) -> Result<Vec<String>, ForgeError> {
        Err(ForgeError::Unsupported(
            "listing a repository's webhooks".into(),
        ))
    }

    /// Put `hook` on `repo`: create it, then remove the repo's hooks that
    /// post to one it [`replaces`](HookRegistration::replaces) and every
    /// hook at its callback URL but one, so two registrations at once leave
    /// one hook. Created first, so a failure leaves a hook that delivers. A
    /// forge whose hooks Scarab does not manage (a GitHub App's) accepts it
    /// and does nothing.
    async fn register_webhook(
        &self,
        repo: &RepoRef,
        hook: &HookRegistration,
    ) -> Result<(), ForgeError>;

    /// Remove `repo`'s hooks that post to one of `urls`, leaving every
    /// other hook. A hook already gone is what was wanted. What a move of a
    /// Project to another connection does to the hook of the connection it
    /// left, once the new one's hook is on the repository (git-bug ea2fa30).
    /// Defaults to [`Unsupported`](ForgeError::Unsupported) (a GitHub App's
    /// hooks are not per repository).
    async fn remove_webhooks(&self, _repo: &RepoRef, _urls: &[String]) -> Result<(), ForgeError> {
        Err(ForgeError::Unsupported(
            "removing a repository's webhooks".into(),
        ))
    }

    /// Prove that this connection reaches the repository with forge id
    /// `forge_repo_id` the way the server uses it (git-bug ea2fa30): reading
    /// a repository is not enough, since any credential reads a public one.
    /// `Ok(true)` when the forge granted it, `Ok(false)` when the forge
    /// refused (the repository is outside what the credential covers, or a
    /// permission the server needs is missing), an error when it did not
    /// answer. `repo` names the repository for adapters that need a name to
    /// route. A GitHub App connection mints a token on its installation
    /// limited to that repository id. Defaults to
    /// [`Unsupported`](ForgeError::Unsupported): a Forgejo connection proves
    /// reach by putting its webhook on the repository.
    async fn prove_reach(&self, _repo: &RepoRef, _forge_repo_id: u64) -> Result<bool, ForgeError> {
        Err(ForgeError::Unsupported(
            "proving a connection reaches a repository".into(),
        ))
    }

    /// Every repo this connection's credential can reach, as the forge reports
    /// it *now* (ADR-0060).
    ///
    /// The forge, not Scarab, is the authority on what a connection covers —
    /// which makes this the healing path for a registry that drifted: a repo
    /// added while a webhook delivery was missed shows up here. It is also how a
    /// forge without installation-style auto-registration offers a pick-list
    /// instead of asking an admin to type `owner/name`.
    ///
    /// Defaults to [`Unsupported`](ForgeError::Unsupported) rather than an empty
    /// list: "this adapter cannot enumerate" and "this credential reaches
    /// nothing" are different answers, and silently conflating them would make a
    /// re-sync look like it succeeded at unbinding everything.
    async fn list_accessible_repos(&self) -> Result<Vec<RepoRef>, ForgeError> {
        Err(ForgeError::Unsupported("listing accessible repos".into()))
    }

    /// **Every** account with access to `repo` and its effective permission
    /// (ADR-0069 §5) — the source of a forge-permission import and re-sync.
    ///
    /// All or nothing: a failed or truncated page must be an `Err`, never a
    /// shorter list, because a re-sync deletes the roles of everyone absent
    /// from it. Defaults to [`Unsupported`](ForgeError::Unsupported) for the
    /// same reason `list_accessible_repos` does.
    async fn list_collaborators(&self, _repo: &RepoRef) -> Result<Vec<Collaborator>, ForgeError> {
        Err(ForgeError::Unsupported("listing repo collaborators".into()))
    }

    /// The account (an org, or a user) the forge names `login` now, asked
    /// with this connection's own credential: what a connection records as
    /// the account it serves, so a rename does not change which account that
    /// is. A forge that sends a renamed account's old name on to the new one
    /// answers with the new login. An `Err` means the forge did not say.
    async fn account(&self, _login: &str) -> Result<ForgeAccount, ForgeError> {
        Err(ForgeError::Unsupported("reading an account".into()))
    }

    /// The login now of the person with the forge account id `account_id`, which
    /// stays theirs when they rename the account. `None`: the forge has no such
    /// account, or does not show it.
    async fn login_of(&self, _account_id: &str) -> Result<Option<String>, ForgeError> {
        Err(ForgeError::Unsupported("reading a person's account".into()))
    }

    /// Whether the forge account `user` (a login) is a member of the org
    /// account `org`, asked with this connection's own credential (git-bug
    /// 205c39b). `account_id` is the forge's immutable id of the org the
    /// connection serves, when known: `Ok(false)` only for that org, under
    /// its name now, so a renamed org is not taken for one its member left.
    /// `Ok(true)` is a member, `Ok(false)` is not. An `Err` means the forge
    /// did not say (the credential may not read the org's members, the org
    /// does not answer under that name, or the call failed), and a caller
    /// keeps what it knew before.
    async fn is_org_member(
        &self,
        _org: &str,
        _user: &str,
        _account_id: Option<u64>,
    ) -> Result<bool, ForgeError> {
        Err(ForgeError::Unsupported("checking org membership".into()))
    }

    /// The forge account ids of **every** member of the org account `org`,
    /// asked with this connection's own credential (git-bug 14e1dd0): what a
    /// background listing replaces an org's recorded memberships from.
    /// `account_id` is the forge's immutable id of the account the
    /// connection serves, when known: the adapter refuses to list unless
    /// the account its credential belongs to is that one (or, unknown, is
    /// named `org`), so a renamed org's old name, taken by someone else, is
    /// never listed in its place.
    ///
    /// All or nothing, as [`list_collaborators`](Self::list_collaborators):
    /// a failed page, or a credential that may see only the public members,
    /// is an `Err`, never a shorter list, because the caller drops everyone
    /// absent from it. Defaults to [`Unsupported`](ForgeError::Unsupported).
    async fn list_org_members(
        &self,
        _org: &str,
        _account_id: Option<u64>,
    ) -> Result<Vec<String>, ForgeError> {
        Err(ForgeError::Unsupported("listing org members".into()))
    }

    /// Whether this adapter can ever answer
    /// [`list_org_members`](Self::list_org_members), decided without a
    /// call: `false` means the call is always
    /// [`Unsupported`](ForgeError::Unsupported), so a sign-in must check
    /// such an org's members itself.
    fn lists_org_members(&self) -> bool {
        false
    }

    /// Every team of the org account `org`, asked with this connection's own
    /// credential. `account_id` is the forge's immutable id of the account
    /// the connection serves: the adapter lists only when the account it asks
    /// about has that id, so each team it answers is that account's, under
    /// whatever name the account has now. A team the credential cannot see is
    /// not in the list.
    ///
    /// Defaults to [`Unsupported`](ForgeError::Unsupported), as an account
    /// with no teams (a user's) is.
    async fn list_teams(&self, _org: &str, _account_id: u64) -> Result<Vec<ForgeTeam>, ForgeError> {
        Err(ForgeError::Unsupported("listing teams".into()))
    }

    /// Who is in team `team_id` of the org account `account_id`, asked with
    /// this connection's own credential. On GitHub that includes the members
    /// of its child teams.
    ///
    /// A failed page is an `Err`, never a shorter list: an approval is judged
    /// on the answer. The adapter reads no further once it has more than
    /// `most` people, so a list longer than `most` is not whole and the caller
    /// refuses it. [`NotFound`](ForgeError::NotFound): the forge knows no such
    /// team, or hides it from this credential.
    /// [`Forbidden`](ForgeError::Forbidden): the credential may not read it.
    /// The call is made once: a rate limit is
    /// [`RateLimited`](ForgeError::RateLimited) at once, with no back-off
    /// here, because someone is waiting for the answer.
    async fn team_members(
        &self,
        _account_id: u64,
        _team_id: u64,
        _most: usize,
    ) -> Result<Vec<TeamMember>, ForgeError> {
        Err(ForgeError::Unsupported("reading a team's members".into()))
    }

    /// What this connection's credential is **actually** granted and subscribed
    /// to, as the forge reports it now — the *actual* half of the connection
    /// preflight ([`preflight`]).
    ///
    /// Only the forge knows; Scarab's side of the diff is the static
    /// [`preflight::required`] table, so this port stays a pure observation and
    /// carries no opinion about what is enough.
    ///
    /// Never returns credential material: the answer is a description of an
    /// authorization, not the thing that authorizes.
    ///
    /// Defaults to [`Unsupported`](ForgeError::Unsupported) — a forge whose
    /// grants are not introspectable must read as *unknown*, never as an empty
    /// grant set, which the diff would report as "everything is missing".
    async fn describe_capabilities(&self) -> Result<preflight::ForgeCapabilities, ForgeError> {
        Err(ForgeError::Unsupported(
            "introspecting granted permissions and subscribed events".into(),
        ))
    }

    async fn normalize_event(&self, raw: WebhookDelivery) -> Result<Event, ForgeError>;

    /// The paths a push from `before` to `after` changed, from the forge's
    /// compare API, for `event.changed_paths` (ADR-0081). A known list comes
    /// only from an answer that is complete by its own fields; anything else
    /// is unknown with its reason, never a partial list. The adapter checks
    /// the ids first ([`push_ids_answer`]) and makes no request for ids that
    /// are not full commit ids. The server asks only when a Pipeline's
    /// `when:` reads the field, at most once per delivery, and bounds the call
    /// by [`CHANGED_FILES_TIMEOUT_SECS`].
    ///
    /// Defaults to [`ForgeError`](PathsUnknown::ForgeError): a forge that
    /// cannot compare gives unknown paths, so a path filter counts as true.
    async fn push_changed_paths(
        &self,
        _repo: &RepoRef,
        _before: &str,
        _after: &str,
    ) -> ChangedPaths {
        ChangedPaths::Unknown(PathsUnknown::ForgeError)
    }

    /// The paths pull request `number` changes, as the forge's PR files API
    /// lists them (a renamed file gives both its old and new path), for
    /// `event.changed_paths` (git-bug 418f55e). `Ok(None)` when it changes
    /// [`CHANGED_PATHS_MAX`] files or more: the walk stops there. The server
    /// asks only when a Pipeline's `when:` reads the field, and reads an error
    /// as "unknown", never as a refused trigger.
    async fn pull_request_files(
        &self,
        _repo: &RepoRef,
        _number: u64,
    ) -> Result<Option<Vec<String>>, ForgeError> {
        Err(ForgeError::Unsupported("listing pull request files".into()))
    }

    /// The head commit of pull request `number` (`GET pulls/{number}`,
    /// `head.sha`): the commit a comment on it is pinned to for the head
    /// rule (ADR-0083 §5).
    async fn pull_request_head(&self, _repo: &RepoRef, _number: u64) -> Result<String, ForgeError> {
        Err(ForgeError::Unsupported("reading a pull request".into()))
    }

    /// Where pull request `number`'s head lives ([`PullRequestOrigin`]), for
    /// fork detection at dispatch (ADR-0086 §9). Defaults to
    /// [`Unsupported`](ForgeError::Unsupported): a dispatch at a pull request
    /// ref on such a forge is refused, never trusted.
    async fn pull_request_origin(
        &self,
        _repo: &RepoRef,
        _number: u64,
    ) -> Result<PullRequestOrigin, ForgeError> {
        Err(ForgeError::Unsupported("reading a pull request".into()))
    }

    async fn set_status(
        &self,
        repo: &RepoRef,
        commit: &Commit,
        status: Status,
    ) -> Result<(), ForgeError>;

    /// The id of the connection calls about `repo` go through, without asking
    /// the forge. `None` (the default) when it is not known.
    async fn connection_of(&self, _repo: &RepoRef) -> Option<String> {
        None
    }

    async fn create_deployment(&self, repo: &RepoRef, environment: &str) -> Result<(), ForgeError>;

    async fn post_comment(&self, repo: &RepoRef, issue: u64, body: &str) -> Result<(), ForgeError>;

    async fn get_permissions(&self, repo: &RepoRef, user: &str) -> Result<Permissions, ForgeError>;

    /// Mint a short-TTL, repo-scoped [`CheckoutCredential`] for cloning `repo`
    /// (ADR-0045 S4, ADR-0046). `read_only: true` is mandatory for fork-PR
    /// checkouts; an adapter must never widen it.
    async fn mint_checkout_credential(
        &self,
        repo: &RepoRef,
        read_only: bool,
    ) -> Result<CheckoutCredential, ForgeError>;

    /// Whether this forge mints a short-lived token scoped to `repo` for each
    /// request (GitHub App mode), rather than handing out one long-lived
    /// token (a Forgejo or GitHub PAT connection). Run creation reads it to
    /// decide which Steps may receive a forge credential (ADR-0076 §9).
    /// Defaults to `false`: a forge that cannot say is treated as long-lived.
    async fn mints_repo_tokens(&self, _repo: &RepoRef) -> Result<bool, ForgeError> {
        Ok(false)
    }

    /// Mint a short-lived token that can push to `repo` (`contents: write`,
    /// ADR-0076 §9). Only a forge that [mints](Self::mints_repo_tokens) can;
    /// the default refuses.
    async fn mint_write_credential(
        &self,
        _repo: &RepoRef,
    ) -> Result<CheckoutCredential, ForgeError> {
        Err(ForgeError::Unsupported(
            "this forge connection hands out one long-lived token and cannot mint a write \
             token"
                .into(),
        ))
    }

    /// Revoke a credential this forge minted for `repo`, when the Attempt
    /// that held it ends (ADR-0076 §9). A forge that hands out a long-lived
    /// token minted nothing, and must not revoke it: the default does
    /// nothing.
    async fn revoke_credential(&self, _repo: &RepoRef, _token: &str) -> Result<(), ForgeError> {
        Ok(())
    }

    /// Derive a credential for pushing to the forge's **own** registry
    /// (ADR-0018 amendment) — the zero-config case. `Ok(None)` when the
    /// forge has no registry or the adapter cannot derive one; a scoped
    /// `REGISTRY_AUTH` secret always takes precedence.
    async fn registry_credential(
        &self,
        _repo: &RepoRef,
    ) -> Result<Option<RegistryCredential>, ForgeError> {
        Ok(None)
    }
}
