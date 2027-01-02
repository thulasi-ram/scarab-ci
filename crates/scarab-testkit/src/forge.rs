//! FakeForge: an in-memory ForgePort for trigger and checks tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_forge::{
    filter_refs, CheckoutCredential, Commit, Event, ForgeError, ForgePort, ForgeRef, Permissions,
    RefKind, RepoRef, Status, WebhookDelivery,
};

/// A hook [`FakeForge`] was asked to register.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredHook {
    pub repo: RepoRef,
    pub callback_url: String,
    pub secret: Option<String>,
    pub replaces: Vec<String>,
}

/// The forge's end of a [`HeldStatus`].
struct HeldPost {
    arrived: tokio::sync::oneshot::Sender<()>,
    answer: tokio::sync::oneshot::Receiver<bool>,
}

/// One status post on its way to the forge
/// ([`FakeForge::hold_next_status`]).
pub struct HeldStatus {
    sent: tokio::sync::oneshot::Receiver<()>,
    land: tokio::sync::oneshot::Sender<bool>,
}

impl HeldStatus {
    /// Wait until the post is on its way; panics when none is within 10 s.
    pub async fn sent(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), &mut self.sent)
            .await
            .expect("no status was posted under the held context")
            .expect("the forge is gone");
    }

    /// Land the post on the commit. With `answered` false the answer is
    /// lost: `set_status` fails, though the forge has the status.
    pub fn land(self, answered: bool) {
        self.land.send(answered).expect("nobody waits for the post");
    }
}

/// The paths a pull request changes (`None` past what the forge lists), or
/// the error it answers.
type PrFiles = Result<Option<Vec<String>>, String>;

/// An in-memory [`ForgePort`]: serves seeded in-repo files (by path, e.g.
/// `.scarab/ci.yaml`) and records the statuses/comments pushed back, so trigger
/// and check-posting tests need no network (ADR-0017).
#[derive(Default)]
pub struct FakeForge {
    files: Mutex<HashMap<String, Vec<u8>>>,
    /// Trees served at one ref instead of `files` ([`put_tree_at`](Self::put_tree_at)).
    trees_at: Mutex<HashMap<String, HashMap<String, Vec<u8>>>>,
    /// Pull request heads [`pull_request_head`](ForgePort::pull_request_head)
    /// answers ([`set_pr_head`](Self::set_pr_head)).
    pr_heads: Mutex<HashMap<u64, String>>,
    /// Pull request origins [`pull_request_origin`](ForgePort::pull_request_origin)
    /// answers ([`set_pr_origin`](Self::set_pr_origin)).
    pr_origins: Mutex<HashMap<u64, scarab_forge::PullRequestOrigin>>,
    /// When set, [`pull_request_head`](ForgePort::pull_request_head) fails.
    pr_head_fails: Mutex<bool>,
    /// Commits in a branch's history besides its head
    /// ([`with_branch_history`](Self::with_branch_history)).
    branch_history: Mutex<HashMap<String, std::collections::HashSet<String>>>,
    /// Refs whose [`latest_commit`](ForgePort::latest_commit) fails.
    latest_commit_fails: Mutex<std::collections::HashSet<String>>,
    /// When set, [`list_refs`](ForgePort::list_refs), and with it the
    /// default [`ref_commit`](ForgePort::ref_commit), fails.
    list_refs_fails: Mutex<bool>,
    /// Each posted status and the commit sha it was posted on.
    statuses: Mutex<Vec<(String, Status)>>,
    comments: Mutex<Vec<(u64, String)>>,
    /// Seeded `ref → resolved sha` mappings for [`latest_commit`](ForgePort::latest_commit).
    /// A ref with no mapping resolves through [`fake_commit_sha`]: itself when
    /// it is already hex, else a stable SHA derived from it, which keeps
    /// ref-agnostic tests simple.
    commits: Mutex<HashMap<String, String>>,
    /// A seeded derived registry credential (ADR-0018); `None` (default)
    /// mirrors a forge with no derivable registry.
    registry_credential: Mutex<Option<scarab_forge::RegistryCredential>>,
    /// When set, [`set_status`](ForgePort::set_status) fails — models a forge
    /// rejecting the post (e.g. an App missing `statuses:write` → HTTP 403).
    fail_status: Mutex<bool>,
    /// What [`connection_of`](ForgePort::connection_of) answers, by
    /// `owner/name` ([`with_connection`](Self::with_connection)).
    connections: Mutex<HashMap<String, String>>,
    /// A post through this connection gets no answer, ever
    /// ([`set_unanswered`](Self::set_unanswered)).
    unanswered: Mutex<Option<String>>,
    /// The next status posted under each of these contexts is held
    /// ([`hold_next_status`](FakeForge::hold_next_status)).
    held_statuses: Mutex<HashMap<String, HeldPost>>,
    /// Seeded branches/tags for [`list_refs`](ForgePort::list_refs) — the ref
    /// picker's source. Empty (default) models a repo with nothing to list.
    refs: Mutex<Vec<ForgeRef>>,
    /// What the forge reports this credential reaches (ADR-0060 re-sync).
    /// `None` (default) models an adapter that **cannot enumerate** — the port's
    /// `Unsupported` answer, deliberately distinct from `Some(vec![])`
    /// ("enumerable, reaches nothing").
    accessible: Mutex<Option<Vec<RepoRef>>>,
    /// Repository ids [`repository_id`](ForgePort::repository_id) answers,
    /// by `owner/name` ([`set_repo_id`](Self::set_repo_id)); a repository
    /// with none is `Unsupported`, as for an adapter that cannot read it.
    repo_ids: Mutex<HashMap<String, u64>>,
    /// What [`repository_identity`](ForgePort::repository_identity) reports
    /// of a repository besides its id, by `owner/name`
    /// ([`set_repo_details`](Self::set_repo_details)): owner id, owner login
    /// and creation time.
    repo_details: Mutex<HashMap<String, (u64, String, String)>>,
    /// Names no repository has any more: the id read answers
    /// [`NotFound`](ForgeError::NotFound) ([`set_repo_gone`](Self::set_repo_gone)).
    repos_gone: Mutex<std::collections::HashSet<String>>,
    /// When set, every repository id read fails with this
    /// [`Api`](ForgeError::Api) error while other reads work
    /// ([`fail_repo_id_reads`](Self::fail_repo_id_reads)).
    repo_id_error: Mutex<Option<String>>,
    /// Webhooks registered through [`register_webhook`](ForgePort::register_webhook)
    /// as `(repo, callback_url)` — the record onboarding tests assert against
    /// (ADR-0060): a bound repo with no hook is a Project that never builds.
    webhooks: Mutex<Vec<RegisteredHook>>,
    /// When set, `register_webhook` fails with this message — models a token
    /// without hook-administration scope, the one onboarding step that depends on
    /// the forge being reachable and sufficiently privileged right now.
    fail_webhook: Mutex<Option<String>>,
    /// What the forge says this app is granted and subscribed to (ADR-0060
    /// preflight). `None` (default) models an adapter that **cannot introspect**
    /// — the port's `Unsupported` answer, deliberately distinct from
    /// `Some(default)` ("looked, and it is granted nothing"), which is the whole
    /// misconfiguration this surface reports.
    capabilities: Mutex<Option<scarab_forge::preflight::ForgeCapabilities>>,
    /// Who the forge says can reach a repo (ADR-0069 import). `None` (default)
    /// = an adapter that cannot enumerate (`Unsupported`); `Err` = a listing
    /// that failed part-way, which an import must not prune on.
    collaborators: Mutex<Option<Result<Vec<scarab_forge::Collaborator>, String>>>,
    /// How many times a credential was asked for: each
    /// [`mint_checkout_credential`](ForgePort::mint_checkout_credential) and
    /// [`registry_credential`](ForgePort::registry_credential) call. A test
    /// asserts a refused launch reached neither.
    credential_calls: Mutex<usize>,
    /// Whether this forge mints a short-lived token per request, like GitHub
    /// App mode (ADR-0076 §9). `false` (default) models a Forgejo or PAT
    /// connection: one long-lived token, no write mint, nothing to revoke.
    mints: Mutex<bool>,
    /// The tokens [`revoke_credential`](ForgePort::revoke_credential) ended.
    revoked: Mutex<Vec<String>>,
    /// When set, every revocation fails (and is still recorded as tried).
    revoke_fails: Mutex<bool>,
    /// Every revocation tried, failed or not.
    revoke_tries: Mutex<Vec<String>>,
    /// Tokens whose revocation fails (and is still recorded as tried).
    revoke_fail_tokens: Mutex<std::collections::HashSet<String>>,
    /// When set, a revocation never returns: a forge that does not answer.
    revoke_hangs: Mutex<bool>,
    /// How many checkout credentials [`mint_checkout_credential`](ForgePort::mint_checkout_credential)
    /// has handed out — lets a test assert a refused launch minted nothing.
    checkout_mints: Mutex<u32>,
    /// When set, [`mint_checkout_credential`](ForgePort::mint_checkout_credential)
    /// fails: a connection with no credential material.
    checkout_mint_fails: Mutex<bool>,
    /// What [`default_branch`](ForgePort::default_branch) answers; empty
    /// (default) answers `main`.
    default_branch: Mutex<String>,
    /// When set, every read (`default_branch`, `latest_commit`,
    /// `list_dir_at_ref`, `read_file_at_ref`) fails with
    /// [`RateLimited`](ForgeError::RateLimited).
    rate_limited: Mutex<bool>,
    /// How many `list_dir_at_ref` and `read_file_at_ref` calls were made: a
    /// cron test asserts an unmoved head reads no file.
    file_reads: Mutex<usize>,
    /// How many [`ref_commit`](ForgePort::ref_commit) calls asked for a tag.
    tag_lookups: Mutex<usize>,
    /// How many more tag lookups answer "no such tag" before the tag's
    /// commit (a forge that has not caught up with a push).
    tag_misses: Mutex<usize>,
    /// When set, `read_file_at_ref` fails with this [`Api`](ForgeError::Api)
    /// error (a timeout or a `5xx`, not "no such file").
    read_error: Mutex<Option<String>>,
    /// Per path: `read_file_at_ref` of that path fails with this
    /// [`Api`](ForgeError::Api) error ([`FakeForge::set_read_error_for`]).
    read_errors_for: Mutex<HashMap<String, String>>,
    /// How many of the next `read_file_at_ref` calls fail with an
    /// [`Api`](ForgeError::Api) error before reads work again
    /// ([`FakeForge::fail_next_reads`]).
    failing_reads: Mutex<usize>,
    /// What [`pull_request_files`](ForgePort::pull_request_files) answers,
    /// per pull request number. A number with no entry answers
    /// `Unsupported`; `Err` answers that [`Api`](ForgeError::Api) error.
    pr_files: Mutex<HashMap<u64, PrFiles>>,
    /// How many `pull_request_files` calls were made: a Pipeline that does not
    /// read `event.changed_paths` must cost none.
    pr_files_calls: Mutex<usize>,
    /// How long `pull_request_files` takes to answer: a slow forge.
    pr_files_delay: Mutex<Option<std::time::Duration>>,
    /// What [`push_changed_paths`](ForgePort::push_changed_paths) answers,
    /// per `(before, after)` pair (ADR-0081). A pair with no entry answers
    /// [`ForgeError`](scarab_forge::PathsUnknown::ForgeError), so a Run that
    /// started on a scripted answer proves the right two ids reached the
    /// port.
    push_paths: Mutex<HashMap<(String, String), scarab_forge::ChangedPaths>>,
    /// How many `push_changed_paths` calls were made.
    push_paths_calls: Mutex<usize>,
    /// How long `push_changed_paths` takes to answer: a slow forge.
    push_paths_delay: Mutex<Option<std::time::Duration>>,
    /// When set, `push_changed_paths` signals `entered` and waits for
    /// `release` before it answers ([`FakeForge::hold_push_paths`]).
    push_paths_gate: Mutex<Option<Arc<ForgeGate>>>,
    /// When set, the next `list_dir_at_ref` takes it, signals `entered` and
    /// waits for `release` before it answers
    /// ([`FakeForge::hold_next_dir_listing`]).
    dir_listing_gate: Mutex<Option<Arc<ForgeGate>>>,
    /// The teams, and how a request about one is answered
    /// ([`set_team`](FakeForge::set_team)).
    teams: Mutex<FakeTeams>,
}

struct FakeTeam {
    /// The id of the org account it belongs to.
    account: u64,
    path: String,
    /// `(account id, login)` each.
    members: Vec<(String, String)>,
}

/// The teams a [`FakeForge`] has, for [`list_teams`](ForgePort::list_teams)
/// and [`team_members`](ForgePort::team_members).
#[derive(Default)]
struct FakeTeams {
    by_id: std::collections::BTreeMap<u64, FakeTeam>,
    answer: TeamAnswer,
    /// How many times `team_members` was asked.
    reads: usize,
}

/// How a [`FakeForge`] answers a request about a team
/// ([`FakeForge::set_team_answer`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TeamAnswer {
    /// Who is in it; an unknown team is [`NotFound`](ForgeError::NotFound).
    #[default]
    Members,
    /// An [`Api`](ForgeError::Api) error, as for a `5xx`.
    Unreachable,
    /// [`Forbidden`](ForgeError::Forbidden).
    Forbidden,
    /// [`RateLimited`](ForgeError::RateLimited), with this wait.
    RateLimited(Option<u64>),
    /// No answer, ever.
    Never,
}

impl FakeTeams {
    fn refusal(answer: TeamAnswer) -> Option<ForgeError> {
        match answer {
            TeamAnswer::Members | TeamAnswer::Never => None,
            TeamAnswer::Unreachable => Some(ForgeError::Api("503: injected".into())),
            TeamAnswer::Forbidden => Some(ForgeError::Forbidden(
                "the token needs the scope read:organization".into(),
            )),
            TeamAnswer::RateLimited(retry_after_secs) => Some(ForgeError::RateLimited {
                retry_after_secs,
                detail: "429: injected".into(),
            }),
        }
    }
}

/// A point a [`FakeForge`] call stops at until the test lets it go: the call
/// signals [`entered`](ForgeGate::entered) and waits for
/// [`release`](ForgeGate::release). Both are `Notify` permits, so neither
/// side can miss the other whatever order they run in.
#[derive(Default)]
pub struct ForgeGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl ForgeGate {
    /// Wait until the call reached the gate.
    pub async fn entered(&self) {
        self.entered.notified().await;
    }

    /// Let the call that reached the gate answer.
    pub fn release(&self) {
        self.release.notify_one();
    }
}

impl FakeForge {
    /// Seed the paths pull request `number` changes.
    pub fn set_pr_files(&self, number: u64, paths: &[&str]) {
        self.pr_files.lock().unwrap().insert(
            number,
            Ok(Some(paths.iter().map(|p| p.to_string()).collect())),
        );
    }

    /// Make pull request `number`'s files answer as the forge does past
    /// [`CHANGED_PATHS_MAX`](scarab_forge::CHANGED_PATHS_MAX) (`Ok(None)`), or
    /// fail with `error`.
    pub fn set_pr_files_unknown(&self, number: u64, error: Option<&str>) {
        self.pr_files
            .lock()
            .unwrap()
            .insert(number, error.map_or(Ok(None), |e| Err(e.to_string())));
    }

    /// Make `pull_request_files` take `delay` before it answers.
    pub fn set_pr_files_delay(&self, delay: std::time::Duration) {
        *self.pr_files_delay.lock().unwrap() = Some(delay);
    }

    /// How many `pull_request_files` calls were made.
    pub fn pr_files_calls(&self) -> usize {
        *self.pr_files_calls.lock().unwrap()
    }

    /// Script what the compare of a push from `before` to `after` answers.
    pub fn set_push_paths(&self, before: &str, after: &str, answer: scarab_forge::ChangedPaths) {
        self.push_paths
            .lock()
            .unwrap()
            .insert((before.to_string(), after.to_string()), answer);
    }

    /// Make `push_changed_paths` take `delay` before it answers.
    pub fn set_push_paths_delay(&self, delay: std::time::Duration) {
        *self.push_paths_delay.lock().unwrap() = Some(delay);
    }

    /// Make the next `push_changed_paths` calls stop at a gate the test
    /// opens: the returned [`ForgeGate`].
    pub fn hold_push_paths(&self) -> Arc<ForgeGate> {
        let gate = Arc::new(ForgeGate::default());
        *self.push_paths_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// Make the next `list_dir_at_ref` call stop at a gate the test opens:
    /// the returned [`ForgeGate`]. The calls after it answer at once.
    pub fn hold_next_dir_listing(&self) -> Arc<ForgeGate> {
        let gate = Arc::new(ForgeGate::default());
        *self.dir_listing_gate.lock().unwrap() = Some(gate.clone());
        gate
    }

    /// How many `push_changed_paths` calls were made.
    pub fn push_paths_calls(&self) -> usize {
        *self.push_paths_calls.lock().unwrap()
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace a file after construction (the forge's content moved).
    pub fn put_file(&self, path: impl Into<String>, content: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), content.into());
    }

    /// Delete a file after construction.
    pub fn remove_file(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }

    /// Point `git_ref` at `sha` after construction (a push moved it).
    /// Serve `files` as the whole tree at `git_ref` (a commit sha):
    /// `list_dir_at_ref` and `read_file_at_ref` at that ref read it instead of
    /// the files every other ref reads.
    pub fn put_tree_at(&self, git_ref: impl Into<String>, files: &[(&str, &str)]) {
        self.trees_at.lock().unwrap().insert(
            git_ref.into(),
            files
                .iter()
                .map(|(p, c)| (p.to_string(), c.as_bytes().to_vec()))
                .collect(),
        );
    }

    /// Where pull request `number`'s head lives, for fork detection at
    /// dispatch (ADR-0086 §9).
    pub fn set_pr_origin(&self, number: u64, origin: scarab_forge::PullRequestOrigin) {
        self.pr_origins.lock().unwrap().insert(number, origin);
    }

    /// The head commit pull request `number` is at.
    pub fn set_pr_head(&self, number: u64, sha: impl Into<String>) {
        self.pr_heads.lock().unwrap().insert(number, sha.into());
    }

    /// Make [`pull_request_head`](ForgePort::pull_request_head) fail
    /// (`true`, an API error) or work again.
    pub fn fail_pull_request_head(&self, fail: bool) {
        *self.pr_head_fails.lock().unwrap() = fail;
    }

    /// Make [`list_refs`](ForgePort::list_refs) (and so
    /// [`ref_commit`](ForgePort::ref_commit)) fail (`true`) or work again.
    pub fn fail_list_refs(&self, fail: bool) {
        *self.list_refs_fails.lock().unwrap() = fail;
    }

    /// Make [`latest_commit`](ForgePort::latest_commit) of `git_ref` fail
    /// with an API error (`true`) or work again. For `refs/tags/<name>`,
    /// [`ref_commit`](ForgePort::ref_commit) of that tag fails too.
    pub fn fail_latest_commit_for(&self, git_ref: &str, fail: bool) {
        let mut fails = self.latest_commit_fails.lock().unwrap();
        if fail {
            fails.insert(git_ref.to_string());
        } else {
            fails.remove(git_ref);
        }
    }

    /// Make [`set_status`](ForgePort::set_status) fail (`true`) or work again.
    pub fn set_failing_status(&self, failing: bool) {
        *self.fail_status.lock().unwrap() = failing;
    }

    /// Reach the repository `slug` (`owner/name`) through `connection`.
    pub fn with_connection(self, slug: &str, connection: &str) -> Self {
        self.connections
            .lock()
            .unwrap()
            .insert(slug.into(), connection.into());
        self
    }

    /// Leave each [`set_status`](ForgePort::set_status) through `connection`
    /// without an answer, or answer all of them again: one of several forges
    /// whose packets are dropped.
    pub fn set_unanswered(&self, connection: Option<&str>) {
        *self.unanswered.lock().unwrap() = connection.map(str::to_string);
    }

    /// Hold the next status posted under `context` until the test lands it:
    /// a slow forge, with whatever the test does in between.
    pub fn hold_next_status(&self, context: &str) -> HeldStatus {
        let (arrived, sent) = tokio::sync::oneshot::channel();
        let (land, answer) = tokio::sync::oneshot::channel();
        self.held_statuses
            .lock()
            .unwrap()
            .insert(context.to_string(), HeldPost { arrived, answer });
        HeldStatus { sent, land }
    }

    /// The commit `git_ref` resolves to: a seeded mapping for that spelling,
    /// else for the same name with or without `refs/heads/` or `refs/tags/`,
    /// else [`fake_commit_sha`] of the bare name. Every spelling of one branch
    /// resolves to one commit, as on a real forge.
    fn resolve(&self, git_ref: &str) -> String {
        let commits = self.commits.lock().unwrap();
        let bare = git_ref
            .strip_prefix("refs/heads/")
            .or_else(|| git_ref.strip_prefix("refs/tags/"))
            .unwrap_or(git_ref);
        [
            git_ref.to_string(),
            bare.to_string(),
            format!("refs/heads/{bare}"),
            format!("refs/tags/{bare}"),
        ]
        .iter()
        .find_map(|k| commits.get(k).cloned())
        .unwrap_or_else(|| fake_commit_sha(bare))
    }

    pub fn set_commit(&self, git_ref: impl Into<String>, sha: impl Into<String>) {
        self.commits
            .lock()
            .unwrap()
            .insert(git_ref.into(), sha.into());
    }

    /// Rename or switch the default branch.
    pub fn set_default_branch(&self, name: impl Into<String>) {
        *self.default_branch.lock().unwrap() = name.into();
    }

    /// Make every read fail as rate-limited, or stop doing so.
    pub fn set_rate_limited(&self, on: bool) {
        *self.rate_limited.lock().unwrap() = on;
    }

    /// Make `read_file_at_ref` fail as a forge outage would, or stop.
    pub fn set_read_error(&self, error: Option<&str>) {
        *self.read_error.lock().unwrap() = error.map(str::to_string);
    }

    /// Make `read_file_at_ref` of `path` alone fail as a forge outage
    /// would, or stop.
    pub fn set_read_error_for(&self, path: &str, error: Option<&str>) {
        let mut errors = self.read_errors_for.lock().unwrap();
        match error {
            Some(e) => errors.insert(path.to_string(), e.to_string()),
            None => errors.remove(path),
        };
    }

    /// Make the next `count` `read_file_at_ref` calls fail as a forge outage
    /// would; the reads after them work.
    pub fn fail_next_reads(&self, count: usize) {
        *self.failing_reads.lock().unwrap() = count;
    }

    /// How many `list_dir_at_ref` and `read_file_at_ref` calls were made.
    pub fn file_reads(&self) -> usize {
        *self.file_reads.lock().unwrap()
    }

    /// Make the next `n` tag lookups answer "no such tag", though the tag
    /// has a commit.
    pub fn miss_next_tag_lookups(&self, n: usize) {
        *self.tag_misses.lock().unwrap() = n;
    }

    /// How many times a tag's commit was asked for
    /// ([`ref_commit`](ForgePort::ref_commit) of a tag).
    pub fn tag_lookups(&self) -> usize {
        *self.tag_lookups.lock().unwrap()
    }

    fn check_rate_limit(&self) -> Result<(), ForgeError> {
        if *self.rate_limited.lock().unwrap() {
            return Err(ForgeError::RateLimited {
                retry_after_secs: Some(60),
                detail: "fake forge is rate-limited".into(),
            });
        }
        Ok(())
    }

    /// A forge that mints short-lived repository tokens (GitHub App mode):
    /// each mint returns a new token, a write mint is possible, and tokens
    /// are revoked.
    pub fn with_minted_tokens(self) -> Self {
        *self.mints.lock().unwrap() = true;
        self
    }

    /// Make every checkout credential mint fail (`fail`), as a connection
    /// with no credential material does, or succeed again.
    pub fn fail_checkout_credentials(&self, fail: bool) {
        *self.checkout_mint_fails.lock().unwrap() = fail;
    }

    /// The tokens revoked so far, in order.
    pub fn revoked(&self) -> Vec<String> {
        self.revoked.lock().unwrap().clone()
    }

    /// Make every later revocation fail (`true`) or succeed again.
    pub fn fail_revocations(&self, fail: bool) {
        *self.revoke_fails.lock().unwrap() = fail;
    }

    /// Every revocation tried so far, failed or not, in order.
    pub fn revoke_tries(&self) -> Vec<String> {
        self.revoke_tries.lock().unwrap().clone()
    }

    /// Make every later revocation of `token` fail.
    pub fn fail_revocation_of(&self, token: impl Into<String>) {
        self.revoke_fail_tokens.lock().unwrap().insert(token.into());
    }

    /// Make every later revocation never return (`true`), or answer again.
    pub fn hang_revocations(&self, hang: bool) {
        *self.revoke_hangs.lock().unwrap() = hang;
    }

    /// How many checkout or registry credentials were asked for.
    pub fn credential_calls(&self) -> usize {
        *self.credential_calls.lock().unwrap()
    }

    /// How many checkout credentials this forge has minted.
    pub fn checkout_credentials_minted(&self) -> u32 {
        *self.checkout_mints.lock().unwrap()
    }

    /// Seed the repo's collaborators as `(numeric id, login, level)` with
    /// level `admin` | `write` | `read` | `none` (ADR-0069).
    pub fn with_collaborators(self, people: &[(&str, &str, &str)]) -> Self {
        self.set_collaborators(people);
        self
    }

    /// Replace the collaborators mid-test — someone left the forge.
    pub fn set_collaborators(&self, people: &[(&str, &str, &str)]) {
        let level = |l: &str| Permissions {
            read: l != "none",
            write: matches!(l, "admin" | "write"),
            admin: l == "admin",
        };
        *self.collaborators.lock().unwrap() = Some(Ok(people
            .iter()
            .map(|(id, login, l)| scarab_forge::Collaborator {
                external_id: (*id).into(),
                login: (*login).into(),
                permissions: level(l),
            })
            .collect()));
    }

    /// Make the next listings fail part-way, as a rate-limited page would.
    pub fn fail_collaborators(&self, why: &str) {
        *self.collaborators.lock().unwrap() = Some(Err(why.into()));
    }

    /// Team `id` of the org account `account_id`, called `path`, with
    /// `members` as `(account id, login)`: new, or as it is from now on.
    pub fn set_team(&self, account_id: u64, id: u64, path: &str, members: &[(&str, &str)]) {
        let members = members
            .iter()
            .map(|(id, login)| (id.to_string(), login.to_string()))
            .collect();
        self.teams.lock().unwrap().by_id.insert(
            id,
            FakeTeam {
                account: account_id,
                path: path.into(),
                members,
            },
        );
    }

    /// Delete team `id`.
    pub fn delete_team(&self, id: u64) {
        self.teams.lock().unwrap().by_id.remove(&id);
    }

    /// How requests about teams are answered from now on.
    pub fn set_team_answer(&self, answer: TeamAnswer) {
        self.teams.lock().unwrap().answer = answer;
    }

    /// How many times [`team_members`](ForgePort::team_members) was asked.
    pub fn team_reads(&self) -> usize {
        self.teams.lock().unwrap().reads
    }

    /// Seed the content the forge returns for `path` at any ref.
    pub fn with_file(self, path: impl Into<String>, content: impl Into<Vec<u8>>) -> Self {
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), content.into());
        self
    }

    /// Seed the derived registry credential (ADR-0018 zero-config push).
    pub fn with_registry_credential(self, cred: scarab_forge::RegistryCredential) -> Self {
        *self.registry_credential.lock().unwrap() = Some(cred);
        self
    }

    /// Seed the resolved commit sha [`latest_commit`](ForgePort::latest_commit)
    /// returns for `git_ref` — lets a test assert a run pins to a resolved sha
    /// distinct from the branch ref it dispatched (ADR-0043).
    pub fn with_commit(self, git_ref: impl Into<String>, sha: impl Into<String>) -> Self {
        self.commits
            .lock()
            .unwrap()
            .insert(git_ref.into(), sha.into());
        self
    }

    /// Make [`set_status`](ForgePort::set_status) fail — models a forge that
    /// rejects the post (e.g. an App lacking `statuses:write`).
    pub fn failing_status(self) -> Self {
        *self.fail_status.lock().unwrap() = true;
        self
    }

    /// Seed a branch [`list_refs`](ForgePort::list_refs) will return.
    pub fn with_branch(self, name: impl Into<String>, sha: impl Into<String>) -> Self {
        self.refs.lock().unwrap().push(ForgeRef {
            kind: RefKind::Branch,
            name: name.into(),
            sha: sha.into(),
        });
        self
    }

    /// Seed commits in the history of branch `name`, besides the commit it
    /// points at, for [`commit_in_branch`](ForgePort::commit_in_branch).
    pub fn with_branch_history(self, name: impl Into<String>, shas: &[&str]) -> Self {
        self.branch_history
            .lock()
            .unwrap()
            .entry(name.into())
            .or_default()
            .extend(shas.iter().map(|s| s.to_string()));
        self
    }

    /// Seed a tag [`list_refs`](ForgePort::list_refs) will return.
    pub fn with_tag(self, name: impl Into<String>, sha: impl Into<String>) -> Self {
        self.refs.lock().unwrap().push(ForgeRef {
            kind: RefKind::Tag,
            name: name.into(),
            sha: sha.into(),
        });
        self
    }

    /// Make this forge **enumerable** (ADR-0060): `list_accessible_repos` reports
    /// exactly `repos` instead of answering `Unsupported`. Pass an empty slice to
    /// model a credential that reaches nothing — which is not the same as an
    /// adapter that cannot look.
    /// Answer `id` for `owner/name` from now on: a repository deleted and
    /// created again under the name is a new id.
    pub fn set_repo_id(&self, owner: &str, name: &str, id: u64) {
        self.repo_ids
            .lock()
            .unwrap()
            .insert(format!("{owner}/{name}"), id);
    }

    /// Report `owner_id`, `owner_login` and `created_at` for `owner/name`
    /// with its id.
    pub fn set_repo_details(
        &self,
        owner: &str,
        name: &str,
        owner_id: u64,
        owner_login: &str,
        created_at: &str,
    ) {
        self.repo_details.lock().unwrap().insert(
            format!("{owner}/{name}"),
            (owner_id, owner_login.into(), created_at.into()),
        );
    }

    /// Answer "no such repository" for `owner/name` from now on.
    pub fn set_repo_gone(&self, owner: &str, name: &str) {
        self.repos_gone
            .lock()
            .unwrap()
            .insert(format!("{owner}/{name}"));
    }

    /// Make every repository id read fail with `error` (a timeout, a `5xx`)
    /// while the other reads work; `None` makes them work again.
    pub fn fail_repo_id_reads(&self, error: Option<&str>) {
        *self.repo_id_error.lock().unwrap() = error.map(str::to_string);
    }

    pub fn with_accessible_repos(self, repos: &[(&str, &str)]) -> Self {
        *self.accessible.lock().unwrap() = Some(
            repos
                .iter()
                .map(|(owner, name)| RepoRef {
                    owner: (*owner).into(),
                    name: (*name).into(),
                })
                .collect(),
        );
        self
    }

    /// Make this forge **introspectable** (ADR-0060 preflight):
    /// `describe_capabilities` reports exactly these granted permissions
    /// (`name → level`) and subscribed events instead of answering
    /// `Unsupported`.
    ///
    /// Pass empty slices to model the two silent misconfigurations this exists
    /// for — an app subscribed to no events, or one with no `statuses` grant.
    /// That is not the same as *not calling this at all*, which models a forge
    /// that cannot be asked.
    pub fn with_capabilities(self, permissions: &[(&str, &str)], events: &[&str]) -> Self {
        *self.capabilities.lock().unwrap() = Some(scarab_forge::preflight::ForgeCapabilities::new(
            permissions.iter().map(|(k, v)| (*k, *v)),
            events.iter().copied(),
        ));
        self
    }

    /// Make `describe_capabilities` report this app page (GitHub's App
    /// `html_url`) alongside whatever [`with_capabilities`](Self::with_capabilities)
    /// set; the forge becomes introspectable if it was not.
    pub fn with_app_page(self, page: &str) -> Self {
        let mut caps = self.capabilities.lock().unwrap();
        caps.get_or_insert_with(Default::default).app_page = Some(page.to_string());
        drop(caps);
        self
    }

    /// Make [`register_webhook`](ForgePort::register_webhook) fail — models a
    /// credential the forge will not let administer hooks.
    pub fn failing_webhook(self, message: impl Into<String>) -> Self {
        *self.fail_webhook.lock().unwrap() = Some(message.into());
        self
    }

    /// The webhooks registered so far, as `(repo, callback_url)`.
    pub fn webhooks(&self) -> Vec<(RepoRef, String)> {
        self.webhooks
            .lock()
            .unwrap()
            .iter()
            .map(|h| (h.repo.clone(), h.callback_url.clone()))
            .collect()
    }

    /// The webhooks registered so far, with the secret and the URLs each
    /// replaced.
    pub fn registered_hooks(&self) -> Vec<RegisteredHook> {
        self.webhooks.lock().unwrap().clone()
    }

    /// Statuses pushed back via [`set_status`](ForgePort::set_status).
    pub fn statuses(&self) -> Vec<Status> {
        self.statuses
            .lock()
            .unwrap()
            .iter()
            .map(|(_, s)| s.clone())
            .collect()
    }

    /// Statuses pushed back on the commit `sha`.
    pub fn statuses_on(&self, sha: &str) -> Vec<Status> {
        self.statuses
            .lock()
            .unwrap()
            .iter()
            .filter(|(on, _)| on == sha)
            .map(|(_, s)| s.clone())
            .collect()
    }

    /// Comments posted via [`post_comment`](ForgePort::post_comment).
    pub fn comments(&self) -> Vec<(u64, String)> {
        self.comments.lock().unwrap().clone()
    }
}

/// What [`FakeForge::latest_commit`] resolves an unseeded ref to: the ref
/// itself when it is already a commit SHA, else a stable 40-hex SHA derived
/// from it. A real forge never answers with a branch name, and the dispatch
/// path refuses a resolved commit that is not hex.
pub fn fake_commit_sha(r#ref: &str) -> String {
    if scarab_forge::is_commit_sha(r#ref) {
        return r#ref.to_string();
    }
    // FNV-1a, twice with different offsets, padded to 40 hex digits.
    let fnv = |seed: u64| {
        r#ref.bytes().fold(seed, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    format!(
        "{:016x}{:016x}{:08x}",
        fnv(0xcbf2_9ce4_8422_2325),
        fnv(0x8422_2325_cbf2_9ce4),
        fnv(0x1234_5678_9abc_def0) as u32
    )
}

#[async_trait]
impl ForgePort for FakeForge {
    async fn push_changed_paths(
        &self,
        _repo: &RepoRef,
        before: &str,
        after: &str,
    ) -> scarab_forge::ChangedPaths {
        *self.push_paths_calls.lock().unwrap() += 1;
        let gate = self.push_paths_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let delay = *self.push_paths_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        self.push_paths
            .lock()
            .unwrap()
            .get(&(before.to_string(), after.to_string()))
            .cloned()
            .unwrap_or(scarab_forge::ChangedPaths::Unknown(
                scarab_forge::PathsUnknown::ForgeError,
            ))
    }

    async fn pull_request_head(&self, _repo: &RepoRef, number: u64) -> Result<String, ForgeError> {
        self.check_rate_limit()?;
        if *self.pr_head_fails.lock().unwrap() {
            return Err(ForgeError::Api(
                "fake forge: pull request read failed".into(),
            ));
        }
        self.pr_heads
            .lock()
            .unwrap()
            .get(&number)
            .cloned()
            .ok_or_else(|| ForgeError::NotFound(format!("pull request #{number}")))
    }

    async fn pull_request_files(
        &self,
        _repo: &RepoRef,
        number: u64,
    ) -> Result<Option<Vec<String>>, ForgeError> {
        self.check_rate_limit()?;
        *self.pr_files_calls.lock().unwrap() += 1;
        let delay = *self.pr_files_delay.lock().unwrap();
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        match self.pr_files.lock().unwrap().get(&number) {
            Some(Ok(paths)) => Ok(paths.clone()),
            Some(Err(e)) => Err(ForgeError::Api(e.clone())),
            None => Err(ForgeError::Unsupported("listing pull request files".into())),
        }
    }

    async fn repository_id(&self, repo: &RepoRef) -> Result<u64, ForgeError> {
        Ok(self.repository_identity(repo).await?.id)
    }

    async fn repository_identity(
        &self,
        repo: &RepoRef,
    ) -> Result<scarab_forge::RepoIdentityRead, ForgeError> {
        self.check_rate_limit()?;
        if let Some(e) = self.repo_id_error.lock().unwrap().clone() {
            return Err(ForgeError::Api(e));
        }
        let key = format!("{}/{}", repo.owner, repo.name);
        if self.repos_gone.lock().unwrap().contains(&key) {
            return Err(ForgeError::NotFound(format!("repository {key}")));
        }
        let id = self
            .repo_ids
            .lock()
            .unwrap()
            .get(&key)
            .copied()
            .ok_or_else(|| ForgeError::Unsupported("reading a repository's id".into()))?;
        let details = self.repo_details.lock().unwrap().get(&key).cloned();
        Ok(scarab_forge::RepoIdentityRead {
            id,
            owner_id: details.as_ref().map(|d| d.0),
            owner_login: details.as_ref().map(|d| d.1.clone()),
            created_at: details.map(|d| d.2),
        })
    }

    async fn repository_named_by_id(&self, _via: &RepoRef, id: u64) -> Result<RepoRef, ForgeError> {
        self.check_rate_limit()?;
        let gone = self.repos_gone.lock().unwrap().clone();
        self.repo_ids
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, v)| **v == id && !gone.contains(*key))
            .find_map(|(key, _)| key.split_once('/'))
            .map(|(owner, name)| RepoRef {
                owner: owner.into(),
                name: name.into(),
            })
            .ok_or_else(|| ForgeError::NotFound(format!("repository id {id}")))
    }

    async fn default_branch(&self, _repo: &RepoRef) -> Result<String, ForgeError> {
        self.check_rate_limit()?;
        let name = self.default_branch.lock().unwrap().clone();
        Ok(if name.is_empty() { "main".into() } else { name })
    }

    async fn latest_commit(&self, _repo: &RepoRef, r#ref: &str) -> Result<Commit, ForgeError> {
        self.check_rate_limit()?;
        if self.latest_commit_fails.lock().unwrap().contains(r#ref) {
            return Err(ForgeError::Api(format!(
                "fake forge: no commit for {}",
                r#ref
            )));
        }
        let sha = self.resolve(r#ref);
        Ok(Commit {
            sha,
            message: String::new(),
        })
    }

    async fn read_file_at_ref(
        &self,
        _repo: &RepoRef,
        git_ref: &str,
        path: &str,
    ) -> Result<Vec<u8>, ForgeError> {
        self.check_rate_limit()?;
        *self.file_reads.lock().unwrap() += 1;
        if let Some(e) = self.read_error.lock().unwrap().clone() {
            return Err(ForgeError::Api(e));
        }
        if let Some(e) = self.read_errors_for.lock().unwrap().get(path).cloned() {
            return Err(ForgeError::Api(e));
        }
        {
            let mut failing = self.failing_reads.lock().unwrap();
            if *failing > 0 {
                *failing -= 1;
                return Err(ForgeError::Api("fake forge: read failed".into()));
            }
        }
        if let Some(tree) = self.trees_at.lock().unwrap().get(git_ref) {
            return tree
                .get(path)
                .cloned()
                .ok_or_else(|| ForgeError::NotFound(path.to_string()));
        }
        self.files
            .lock()
            .unwrap()
            .get(path)
            .cloned()
            .ok_or_else(|| ForgeError::NotFound(path.to_string()))
    }

    async fn list_dir_at_ref(
        &self,
        _repo: &RepoRef,
        git_ref: &str,
        dir: &str,
    ) -> Result<Vec<String>, ForgeError> {
        self.check_rate_limit()?;
        *self.file_reads.lock().unwrap() += 1;
        let gate = self.dir_listing_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        let trees = self.trees_at.lock().unwrap();
        let files = self.files.lock().unwrap();
        let tree = trees.get(git_ref).unwrap_or(&files);
        let mut out: Vec<String> = tree
            .keys()
            // Direct children of `dir` only (no deeper nesting).
            .filter(|k| {
                k.strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.is_empty() && !rest.contains('/'))
            })
            .cloned()
            .collect();
        out.sort();
        Ok(out)
    }

    async fn register_webhook(
        &self,
        repo: &RepoRef,
        hook: &scarab_forge::HookRegistration,
    ) -> Result<(), ForgeError> {
        if let Some(msg) = self.fail_webhook.lock().unwrap().clone() {
            return Err(ForgeError::Api(msg));
        }
        self.webhooks.lock().unwrap().push(RegisteredHook {
            repo: repo.clone(),
            callback_url: hook.callback_url.clone(),
            secret: hook.secret.clone(),
            replaces: hook.replaces.clone(),
        });
        Ok(())
    }

    /// In the branch's history: seeded by
    /// [`with_branch_history`](FakeForge::with_branch_history), or the commit
    /// the branch points at.
    async fn commit_in_branch(
        &self,
        repo: &RepoRef,
        branch: &str,
        sha: &str,
    ) -> Result<bool, ForgeError> {
        if self
            .branch_history
            .lock()
            .unwrap()
            .get(branch)
            .is_some_and(|shas| shas.contains(sha))
        {
            return Ok(true);
        }
        Ok(self
            .ref_commit(repo, RefKind::Branch, branch)
            .await?
            .as_deref()
            == Some(sha))
    }

    /// A tag exists when it is seeded: by [`with_tag`](FakeForge::with_tag)
    /// or by a commit set for exactly `refs/tags/<name>`
    /// ([`set_commit`](FakeForge::set_commit)). Any other tag is not there
    /// (`Ok(None)`), as a forge answers for a deleted tag. A branch is
    /// looked up as the default does, through [`list_refs`](ForgePort::list_refs).
    async fn ref_commit(
        &self,
        repo: &RepoRef,
        kind: RefKind,
        name: &str,
    ) -> Result<Option<String>, ForgeError> {
        if kind == RefKind::Tag {
            *self.tag_lookups.lock().unwrap() += 1;
            {
                let mut misses = self.tag_misses.lock().unwrap();
                if *misses > 0 {
                    *misses -= 1;
                    return Ok(None);
                }
            }
            let full = format!("refs/tags/{name}");
            if self.latest_commit_fails.lock().unwrap().contains(&full) {
                return Err(ForgeError::Api(format!("fake forge: no answer for {full}")));
            }
            if let Some(sha) = self.commits.lock().unwrap().get(&full).cloned() {
                return Ok(Some(sha));
            }
        }
        Ok(self
            .list_refs(repo, Some(name))
            .await?
            .into_iter()
            .find(|r| r.kind == kind && r.name == name)
            .map(|r| r.sha))
    }

    async fn list_refs(
        &self,
        _repo: &RepoRef,
        query: Option<&str>,
    ) -> Result<Vec<ForgeRef>, ForgeError> {
        if *self.list_refs_fails.lock().unwrap() {
            return Err(ForgeError::Api("fake forge: listing refs failed".into()));
        }
        let seeded = self.refs.lock().unwrap().clone();
        // With nothing seeded, the fake behaves as `latest_commit` does: any
        // name it is asked about is a branch at the commit that name resolves
        // to. A test that needs a ref to be absent seeds the list.
        if seeded.is_empty() {
            if let Some(name) = query.map(str::trim).filter(|q| !q.is_empty()) {
                return Ok(vec![ForgeRef {
                    kind: scarab_forge::RefKind::Branch,
                    name: name.to_string(),
                    sha: self.resolve(name),
                }]);
            }
        }
        Ok(filter_refs(seeded, query))
    }

    async fn pull_request_origin(
        &self,
        _repo: &RepoRef,
        number: u64,
    ) -> Result<scarab_forge::PullRequestOrigin, ForgeError> {
        self.check_rate_limit()?;
        if *self.pr_head_fails.lock().unwrap() {
            return Err(ForgeError::Api(
                "fake forge: pull request read failed".into(),
            ));
        }
        self.pr_origins
            .lock()
            .unwrap()
            .get(&number)
            .cloned()
            .ok_or_else(|| ForgeError::NotFound(format!("pull request #{number}")))
    }

    async fn list_accessible_repos(&self) -> Result<Vec<RepoRef>, ForgeError> {
        match self.accessible.lock().unwrap().clone() {
            Some(repos) => Ok(repos),
            None => Err(ForgeError::Unsupported("listing accessible repos".into())),
        }
    }

    async fn describe_capabilities(
        &self,
    ) -> Result<scarab_forge::preflight::ForgeCapabilities, ForgeError> {
        match self.capabilities.lock().unwrap().clone() {
            Some(caps) => Ok(caps),
            None => Err(ForgeError::Unsupported(
                "introspecting granted permissions and subscribed events".into(),
            )),
        }
    }

    async fn normalize_event(&self, raw: WebhookDelivery) -> Result<Event, ForgeError> {
        // The fake's wire format IS the canonical vocabulary: the payload is a
        // serialized `Event`. Keeps the fake contract-capable (ADR-0046)
        // without inventing a vendor format.
        serde_json::from_value(raw.payload)
            .map_err(|e| ForgeError::Malformed(format!("fake payload is not an Event: {e}")))
    }

    async fn set_status(
        &self,
        repo: &RepoRef,
        commit: &Commit,
        status: Status,
    ) -> Result<(), ForgeError> {
        let unanswered = self.unanswered.lock().unwrap().clone();
        if unanswered.is_some() && self.connection_of(repo).await == unanswered {
            std::future::pending::<()>().await;
        }
        if *self.fail_status.lock().unwrap() {
            return Err(ForgeError::Api(
                "resource not accessible by integration".into(),
            ));
        }
        let held = self.held_statuses.lock().unwrap().remove(&status.context);
        let mut answered = true;
        if let Some(held) = held {
            let _ = held.arrived.send(());
            answered = held.answer.await.unwrap_or(true);
        }
        self.statuses
            .lock()
            .unwrap()
            .push((commit.sha.clone(), status));
        if !answered {
            return Err(ForgeError::Api("the answer was lost".into()));
        }
        Ok(())
    }

    async fn connection_of(&self, repo: &RepoRef) -> Option<String> {
        let slug = format!("{}/{}", repo.owner, repo.name);
        self.connections.lock().unwrap().get(&slug).cloned()
    }

    async fn create_deployment(
        &self,
        _repo: &RepoRef,
        _environment: &str,
    ) -> Result<(), ForgeError> {
        Ok(())
    }

    async fn post_comment(
        &self,
        _repo: &RepoRef,
        issue: u64,
        body: &str,
    ) -> Result<(), ForgeError> {
        self.comments
            .lock()
            .unwrap()
            .push((issue, body.to_string()));
        Ok(())
    }

    async fn registry_credential(
        &self,
        _repo: &RepoRef,
    ) -> Result<Option<scarab_forge::RegistryCredential>, ForgeError> {
        *self.credential_calls.lock().unwrap() += 1;
        Ok(self.registry_credential.lock().unwrap().clone())
    }

    async fn mint_checkout_credential(
        &self,
        repo: &RepoRef,
        read_only: bool,
    ) -> Result<CheckoutCredential, ForgeError> {
        if *self.checkout_mint_fails.lock().unwrap() {
            return Err(ForgeError::Unsupported(
                "this connection has no credential material".into(),
            ));
        }
        let n = {
            let mut calls = self.credential_calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        // Deterministic fake credential: scoped to the repo, short TTL,
        // read-only honored verbatim (the contract forbids widening it). A
        // minting forge returns a new token each time; a long-lived one the
        // same token.
        let minted = *self.mints.lock().unwrap();
        let token = if minted {
            format!("fake-token-{}-{}-{n}", repo.owner, repo.name)
        } else {
            format!("fake-token-{}-{}", repo.owner, repo.name)
        };
        *self.checkout_mints.lock().unwrap() += 1;
        Ok(CheckoutCredential {
            username: "x-access-token".into(),
            token,
            expires_at: 9_999_999_999_999,
            read_only,
            minted,
        })
    }

    async fn mints_repo_tokens(&self, _repo: &RepoRef) -> Result<bool, ForgeError> {
        Ok(*self.mints.lock().unwrap())
    }

    async fn mint_write_credential(
        &self,
        repo: &RepoRef,
    ) -> Result<CheckoutCredential, ForgeError> {
        if !*self.mints.lock().unwrap() {
            return Err(ForgeError::Unsupported(
                "this forge hands out one long-lived token".into(),
            ));
        }
        let n = {
            let mut calls = self.credential_calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        Ok(CheckoutCredential {
            username: "x-access-token".into(),
            token: format!("fake-write-token-{}-{}-{n}", repo.owner, repo.name),
            expires_at: 9_999_999_999_999,
            read_only: false,
            minted: true,
        })
    }

    async fn revoke_credential(&self, _repo: &RepoRef, token: &str) -> Result<(), ForgeError> {
        self.revoke_tries.lock().unwrap().push(token.to_string());
        let hangs = *self.revoke_hangs.lock().unwrap();
        if hangs {
            std::future::pending::<()>().await;
        }
        if *self.revoke_fails.lock().unwrap()
            || self.revoke_fail_tokens.lock().unwrap().contains(token)
        {
            return Err(ForgeError::Api("revocation refused (test)".into()));
        }
        if *self.mints.lock().unwrap() {
            self.revoked.lock().unwrap().push(token.to_string());
        }
        Ok(())
    }

    async fn list_teams(
        &self,
        _org: &str,
        account_id: u64,
    ) -> Result<Vec<scarab_forge::ForgeTeam>, ForgeError> {
        let teams = self.teams.lock().unwrap();
        if let Some(e) = FakeTeams::refusal(teams.answer) {
            return Err(e);
        }
        Ok(teams
            .by_id
            .iter()
            .filter(|(_, team)| team.account == account_id)
            .map(|(id, team)| scarab_forge::ForgeTeam {
                id: *id,
                path: team.path.clone(),
            })
            .collect())
    }

    async fn team_members(
        &self,
        _account_id: u64,
        team_id: u64,
        _most: usize,
    ) -> Result<Vec<scarab_forge::TeamMember>, ForgeError> {
        let answer = {
            let mut teams = self.teams.lock().unwrap();
            teams.reads += 1;
            teams.answer
        };
        if answer == TeamAnswer::Never {
            std::future::pending::<()>().await;
        }
        if let Some(e) = FakeTeams::refusal(answer) {
            return Err(e);
        }
        let teams = self.teams.lock().unwrap();
        let team = teams
            .by_id
            .get(&team_id)
            .ok_or_else(|| ForgeError::NotFound("no such team".into()))?;
        Ok(team
            .members
            .iter()
            .map(|(id, login)| scarab_forge::TeamMember {
                external_id: id.clone(),
                login: login.clone(),
            })
            .collect())
    }

    async fn list_collaborators(
        &self,
        _repo: &RepoRef,
    ) -> Result<Vec<scarab_forge::Collaborator>, ForgeError> {
        match self.collaborators.lock().unwrap().clone() {
            None => Err(ForgeError::Unsupported("listing repo collaborators".into())),
            Some(Ok(people)) => Ok(people),
            Some(Err(why)) => Err(ForgeError::Api(why)),
        }
    }

    async fn get_permissions(
        &self,
        _repo: &RepoRef,
        _user: &str,
    ) -> Result<Permissions, ForgeError> {
        Ok(Permissions {
            read: true,
            write: true,
            admin: true,
        })
    }
}

/// Store a Forgejo connection that serves `org`, without which a store imports
/// no roles into it.
pub async fn serve_org(store: &dyn scarab_forge::ForgeConnectionStore, org: &str) {
    let connection = scarab_forge::ForgeConnection {
        id: format!("serves-{org}"),
        kind: scarab_forge::ForgeKind::Forgejo,
        base_url: "https://forge.example.com".into(),
        credential_ref: format!("serves-{org}"),
        org: Some(org.into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    store.put_connection(&connection).await.unwrap();
}
