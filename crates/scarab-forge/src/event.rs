//! The raw webhook delivery and the canonical [`Event`] it normalizes to.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::caps::cap_trigger_title;
use crate::changed_paths::{ChangedPaths, PathsUnknown};
use crate::refs::RepoRef;

/// A raw inbound webhook delivery, prior to normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookDelivery {
    pub id: String,
    pub event: String,
    pub signature: Option<String>,
    pub payload: serde_json::Value,
}

/// How a dispatch reached Scarab when a PrincipalToken made it rather than
/// its Principal's own session (ADR-0086 §6): the same record as
/// `scarab_engine::DelegationTrail`, field for field and on the wire. This
/// crate depends on no Scarab crate, so it holds its own copy, and the server
/// converts between the two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationTrail {
    /// The PrincipalToken's row id. Never the secret.
    pub token_id: String,
    /// The PrincipalToken's name when it was used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    /// The PrincipalToken's kind: `issued` or `oauth`.
    pub token_kind: String,
    /// The OAuth client an `oauth` token was granted to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client: Option<String>,
    /// The Plugin installation (its id) the dispatch came through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin_installation: Option<String>,
}

/// A forge event, normalized across providers into Scarab's own vocabulary.
///
/// Adapters parse a vendor payload into exactly one of these (see
/// [`ForgePort::normalize_event`]); everything downstream — trigger matching,
/// admission, UI — speaks only this vocabulary, never a vendor's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Push {
        /// The forge principal who pushed (the webhook `sender`), normalized to a
        /// login. Stamped onto the Run as its [`Actor`](Event::actor) and shown in
        /// the UI. Empty only if the payload carried no sender (malformed).
        actor: String,
        /// The forge's immutable id of that account (the webhook `sender.id`):
        /// the key identity links resolve it by (ADR-0069), since a login can
        /// be renamed and reused. Empty when the payload carried none.
        #[serde(default)]
        actor_id: String,
        repo: RepoRef,
        r#ref: String,
        /// The branch's head before the push (the payload's `before`): the
        /// other end of the compare a push's changed files come from
        /// (ADR-0081). Empty for an event that carried none.
        #[serde(default)]
        before: String,
        after: String,
        /// The head commit's full message (`head_commit.message`). Source of the
        /// run **Headline** (its first line = the commit subject) via
        /// [`Event::trigger_title`] (ADR-0057). Display/audit only —
        /// **deliberately excluded from [`Event::context()`]** (see that method's
        /// security note). Empty when the payload carried no head commit.
        message: String,
        /// What the payload alone says of the paths the push changed
        /// (git-bug 418f55e, ADR-0081): [`NotFetched`](PathsUnknown::NotFetched)
        /// when the forge's compare API must be asked, else why they are
        /// unknown, or a known empty list ([`push_payload_paths`]). A `when:`
        /// reads them as `event.changed_paths` ([`Event::when_context`]); a
        /// template never does, and the Run does not store them.
        #[serde(default)]
        changed_paths: ChangedPaths,
    },
    PullRequest {
        /// The forge principal who triggered the PR event (the webhook `sender`).
        actor: String,
        /// The forge's immutable id of that account (the webhook `sender.id`):
        /// the key identity links resolve it by (ADR-0069), since a login can
        /// be renamed and reused. Empty when the payload carried none.
        #[serde(default)]
        actor_id: String,
        repo: RepoRef,
        number: u64,
        head: String,
        /// The PR **title** (`pull_request.title`). Source of the run **Headline**
        /// for `pull_request` runs via [`Event::trigger_title`] (ADR-0057).
        /// Display/audit only — **deliberately excluded from [`Event::context()`]**
        /// (see that method's security note; a fork PR's title is
        /// attacker-controlled). Empty when the payload carried no title.
        title: String,
        /// The PR **base** branch (`pull_request.base.ref`) — a discrete origin
        /// fact (`origin_pr_base`), NOT folded into `trigger_title`. Fills the
        /// `base ← head` display (ADR-0057 §4). Also excluded from
        /// [`Event::context()`]. Empty when the payload carried no base ref.
        base: String,
        /// The PR **head** branch (`pull_request.head.ref`), the branch the PR
        /// comes from, as the forge sends it (for a fork PR, the fork's branch
        /// name). A discrete origin fact (`origin_pr_head`) for the runs list's
        /// `head → base` display. Display only: excluded from
        /// [`Event::context()`] and [`Event::template_fields`], since a fork's
        /// branch name is chosen by whoever opened the PR. Empty when the
        /// payload carried none.
        #[serde(default)]
        head_branch: String,
        /// True when the PR's head repo differs from its base repo — an
        /// untrusted fork PR (ADR-0015): such runs get no secrets and no
        /// cloud identity credentials.
        fork: bool,
    },
    Tag {
        /// The forge principal who cut the tag (the webhook `sender`).
        actor: String,
        /// The forge's immutable id of that account (the webhook `sender.id`):
        /// the key identity links resolve it by (ADR-0069), since a login can
        /// be renamed and reused. Empty when the payload carried none.
        #[serde(default)]
        actor_id: String,
        repo: RepoRef,
        tag: String,
        /// The commit the tag named when the server resolved it for the
        /// delivery ([`pin_tag_commit`](Event::pin_tag_commit)); an
        /// annotated tag is read through to its commit. Never taken from the
        /// payload: a tag push's `after` is the tag object of an annotated
        /// tag. Empty until the server resolves it.
        #[serde(default)]
        sha: String,
    },
    Release {
        /// The forge principal who published the release (the webhook `sender`).
        actor: String,
        /// The forge's immutable id of that account (the webhook `sender.id`):
        /// the key identity links resolve it by (ADR-0069), since a login can
        /// be renamed and reused. Empty when the payload carried none.
        #[serde(default)]
        actor_id: String,
        repo: RepoRef,
        tag: String,
        /// The commit the tag named when the server resolved it for the
        /// delivery ([`pin_tag_commit`](Event::pin_tag_commit)); an
        /// annotated tag is read through to its commit. Never taken from the
        /// payload: a tag push's `after` is the tag object of an annotated
        /// tag. Empty until the server resolves it.
        #[serde(default)]
        sha: String,
    },
    Comment {
        /// The forge principal who wrote the comment (the webhook `sender`).
        actor: String,
        /// The forge's immutable id of that account (the webhook `sender.id`):
        /// the key identity links resolve it by (ADR-0069), since a login can
        /// be renamed and reused. Empty when the payload carried none.
        #[serde(default)]
        actor_id: String,
        repo: RepoRef,
        issue: u64,
        body: String,
        /// The issue is a pull request (GitHub `issue.pull_request`, Forgejo
        /// `is_pull`): a later try of the delivery applies the head rule
        /// against it (ADR-0083 §5).
        #[serde(default)]
        pull_request: bool,
    },
    /// A scheduled fire of an `on: cron:` Pipeline (git-bug 5d5fc8a). The
    /// server builds it at fire time from what it just read from the forge:
    /// `ref` is the repo's live default branch (`refs/heads/<name>`), `sha`
    /// that branch's head, and the config is read and the Run pinned at
    /// `sha`, as a push reads at `after`. `schedule` is the expression that
    /// fired, as written.
    Cron {
        repo: RepoRef,
        r#ref: String,
        sha: String,
        schedule: String,
    },
    /// A human dispatch of a named pipeline at a repo + ref (ADR-0043 "World B").
    /// Unlike a webhook event, the target is chosen by the launcher, so the event
    /// carries the `repo`, the dispatch `ref`, and the resolved commit explicitly —
    /// the read-at-ref / compile / admission machinery then treats it exactly like
    /// any other repo-aware trigger. Mirrors [`Push`](Event::Push): `ref` is the
    /// **symbolic** dispatch ref (e.g. `refs/heads/main`), used for Environment
    /// `allowed_refs` matching (ADR-0037); `sha` is the **resolved commit** the
    /// config is read/pinned at (ADR-0032).
    Manual {
        actor: String,
        repo: RepoRef,
        r#ref: String,
        sha: String,
        /// The resolved commit is **fork code** (ADR-0086 §9): no branch or tag
        /// of this repository names it, nor the head of a pull request from one of
        /// its branches. Such a Run gets the fork pull request limits, whoever
        /// dispatched it. Absent on Runs recorded before the flag existed.
        #[serde(default)]
        fork: bool,
        /// The operator-supplied **reason** for this dispatch (optional). Source of
        /// the run **Headline** for `manual` runs via [`Event::trigger_title`]
        /// (ADR-0057 §3). Display/audit only — **deliberately excluded from
        /// [`Event::context()`]** (see that method's security note). `None` when the
        /// dispatcher gave none; requiredness is an Environment `ProtectionRule`
        /// enforced at admission (thread D), never at the dispatch endpoint.
        reason: Option<String>,
        /// How the dispatch arrived when a token made it (ADR-0086 §6); absent
        /// for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// Started programmatically via the REST API (CLI / third party), as opposed
    /// to a human [`Manual`](Event::Manual) trigger. Repo + ref-aware for the same
    /// reason (ADR-0043); `ref` is symbolic, `sha` is the resolved commit.
    Api {
        actor: String,
        repo: RepoRef,
        r#ref: String,
        sha: String,
        /// The resolved commit is **fork code** (ADR-0086 §9): no branch or tag
        /// of this repository names it, nor the head of a pull request from one of
        /// its branches. Such a Run gets the fork pull request limits, whoever
        /// dispatched it. Absent on Runs recorded before the flag existed.
        #[serde(default)]
        fork: bool,
        /// The caller-supplied **reason** for this dispatch (optional). Source of
        /// the run **Headline** for `api` runs via [`Event::trigger_title`]
        /// (ADR-0057 §3). Display/audit only — **deliberately excluded from
        /// [`Event::context()`]** (see that method's security note). `None` when the
        /// caller gave none; requiredness is an Environment `ProtectionRule` enforced
        /// at admission (thread D), never at the dispatch endpoint.
        reason: Option<String>,
        /// How the dispatch arrived when a token made it (ADR-0086 §6); absent
        /// for a session and on events recorded before it existed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<DelegationTrail>,
    },
    /// Another Pipeline's Run in the same repository finished (`on:
    /// upstream:`). The downstream Run builds the same commit. Built by the
    /// server from the finished Run's record, never from a webhook.
    Upstream {
        repo: RepoRef,
        /// The finished (upstream) Run's id.
        run: String,
        /// The upstream Run's reopen generation when it finished: a Rerun
        /// that finishes again is a new event.
        #[serde(default)]
        generation: u64,
        /// The upstream Run's pipeline name (its `name:`, else its file name).
        #[serde(default)]
        pipeline: String,
        /// How the upstream Run ended: `succeeded` or `failed`.
        #[serde(default)]
        status: String,
        /// The upstream Run's symbolic ref (`refs/heads/main`,
        /// `refs/pull/7/head`, …); empty when it had none.
        #[serde(default)]
        r#ref: String,
        /// The commit the upstream Run built, which the downstream Run builds.
        #[serde(default)]
        sha: String,
        /// The upstream Run's actor, so the chain keeps who started it.
        #[serde(default)]
        actor: String,
        /// The pipeline names of the chain so far, the upstream's own last.
        #[serde(default)]
        chain: Vec<String>,
        /// The ids of the upstream Run's allowed failures: steps that failed
        /// and did not fail the Run (ADR-0088), for their exit code or
        /// because they count toward another Check lane. Empty when
        /// there were none, and on events recorded before it existed. At most
        /// [`ALLOWED_FAILURES_MAX`](crate::ALLOWED_FAILURES_MAX) ids, the
        /// first by step id, so a test for one id past them is false.
        #[serde(default)]
        allowed_failures: Vec<String>,
        /// The ids of the upstream Run's Steps a `skip_when` skipped: those
        /// whose `skip_when` was true when they were reached (ADR-0094 §8),
        /// each sorted by id, then the Steps skipped behind them, sorted by
        /// id, so a follower can tell a skipped deploy from a finished one.
        /// Empty when there were none, and on events recorded before it
        /// existed. At most [`ALLOWED_FAILURES_MAX`](crate::ALLOWED_FAILURES_MAX)
        /// ids, those with the condition first.
        #[serde(default)]
        skipped_by_condition: Vec<String>,
        /// Whether [`skipped_by_condition`](Event::Upstream::skipped_by_condition)
        /// was cut to its cap: more Steps were skipped than it lists.
        /// `false` on events recorded before it existed.
        #[serde(default)]
        skipped_by_condition_truncated: bool,
        /// The verdict of each of the upstream Run's Check lanes, by lane
        /// name: `succeeded`, `failed` or `cancelled`. The default lane's is
        /// [`status`](Event::Upstream::status) and is not listed. Empty when
        /// the Run had none, and on events recorded before it existed.
        #[serde(default)]
        check_lanes: BTreeMap<String, String>,
        /// Who made the upstream Run run again, as ids: who asked for this
        /// event beside its starter. `None` is somebody who was not recorded.
        /// Never in [`Event::context()`].
        #[serde(default)]
        rerun_by: Vec<Option<String>>,
    },
}

/// The canonical trigger vocabulary (`on:` in a pipeline). A pipeline's triggers
/// are matched against an [`Event`]'s kind (ADR-0010); each [`Event`] maps to
/// exactly one kind via [`Event::trigger_kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Push,
    PullRequest,
    Tag,
    Release,
    Comment,
    Cron,
    Manual,
    Api,
    Upstream,
}

impl TriggerKind {
    /// The canonical lowercase token (matches the pipeline IR's `on:` keys and
    /// the serde representation).
    pub fn as_str(&self) -> &'static str {
        match self {
            TriggerKind::Push => "push",
            TriggerKind::PullRequest => "pull_request",
            TriggerKind::Tag => "tag",
            TriggerKind::Release => "release",
            TriggerKind::Comment => "comment",
            TriggerKind::Cron => "cron",
            TriggerKind::Manual => "manual",
            TriggerKind::Api => "api",
            TriggerKind::Upstream => "upstream",
        }
    }
}

impl Event {
    /// The trigger kind this event matches against a pipeline's `on:`.
    pub fn trigger_kind(&self) -> TriggerKind {
        match self {
            Event::Push { .. } => TriggerKind::Push,
            Event::PullRequest { .. } => TriggerKind::PullRequest,
            Event::Tag { .. } => TriggerKind::Tag,
            Event::Release { .. } => TriggerKind::Release,
            Event::Comment { .. } => TriggerKind::Comment,
            Event::Cron { .. } => TriggerKind::Cron,
            Event::Manual { .. } => TriggerKind::Manual,
            Event::Api { .. } => TriggerKind::Api,
            Event::Upstream { .. } => TriggerKind::Upstream,
        }
    }

    /// Record the commit a tag or release names, as the server resolved
    /// it for the delivery (GH 285): the one commit its `.scarab/` is read
    /// at, its `event.sha`, its origin commit and its commit status. Does
    /// nothing to any other event.
    pub fn pin_tag_commit(&mut self, commit: &str) {
        if let Event::Tag { sha, .. } | Event::Release { sha, .. } = self {
            *sha = commit.to_string();
        }
    }

    /// How a manual or API dispatch arrived when a token made it (ADR-0086
    /// §6); `None` for every other event.
    pub fn delegation_trail(&self) -> Option<&DelegationTrail> {
        match self {
            Event::Manual { via, .. } | Event::Api { via, .. } => via.as_ref(),
            _ => None,
        }
    }

    /// Does this Run build **fork code** (ADR-0086 §9)? A fork pull request
    /// (head repo ≠ base repo), or a dispatch whose resolved commit no branch or
    /// tag of the repository names. Fork code is locked out of secrets and
    /// cloud identities (ADR-0090), whatever started the Run.
    pub fn is_fork_code(&self) -> bool {
        matches!(
            self,
            Event::PullRequest { fork: true, .. }
                | Event::Manual { fork: true, .. }
                | Event::Api { fork: true, .. }
        )
    }

    /// The symbolic branch/tag ref this event runs on, for Environment
    /// `allowed_refs` matching (ADR-0037). Distinct from the immutable commit the
    /// config is read/pinned at (see the server's `config_ref`). `None` when the
    /// event has no meaningful branch/tag ref (fail-closed at admission: only an
    /// *empty* `allowed_refs` admits it).
    pub fn protection_ref(&self) -> Option<String> {
        match self {
            Event::Push { r#ref, .. } => Some(r#ref.clone()),
            Event::Tag { tag, .. } | Event::Release { tag, .. } => Some(format!("refs/tags/{tag}")),
            // A PR's protection ref is its head ref — deliberately NOT a branch
            // ref, so a PR is denied a branch-scoped Environment unless the env
            // explicitly opts PRs in via `refs/pull/*` (the intended fail-safe).
            Event::PullRequest { number, .. } => Some(format!("refs/pull/{number}/head")),
            // A dispatch carries its symbolic ref explicitly (ADR-0043).
            Event::Manual { r#ref, .. } | Event::Api { r#ref, .. } => Some(r#ref.clone()),
            // A cron fire runs on the default branch, read live at fire time,
            // so a branch-scoped Environment admits it as it admits a push
            // to that branch.
            Event::Cron { r#ref, .. } => Some(r#ref.clone()),
            // A follow-up runs on its upstream's ref, so an Environment's
            // allowed refs apply to it as they applied to the upstream.
            Event::Upstream { r#ref, .. } => (!r#ref.is_empty()).then(|| r#ref.clone()),
            Event::Comment { .. } => None,
        }
    }

    /// The **Actor** (CONTEXT.md §4.5) — the forge principal who caused this
    /// event (pusher, PR opener, tagger, releaser, commenter, or `manual`/`api`
    /// dispatcher), normalized to a login. `None` for `cron`, which has no forge
    /// principal; an `upstream` event carries its upstream Run's actor. An empty
    /// stored login (a payload with no `sender`) also reads as `None`, so callers
    /// get either a real login or nothing.
    pub fn actor(&self) -> Option<&str> {
        let a = match self {
            Event::Push { actor, .. }
            | Event::PullRequest { actor, .. }
            | Event::Tag { actor, .. }
            | Event::Release { actor, .. }
            | Event::Comment { actor, .. }
            | Event::Manual { actor, .. }
            | Event::Api { actor, .. }
            | Event::Upstream { actor, .. } => actor.as_str(),
            Event::Cron { .. } => "",
        };
        (!a.is_empty()).then_some(a)
    }

    /// The forge's immutable id of the [`actor`](Event::actor) of a webhook
    /// event, when the payload carried one. `None` for a dispatch, whose actor
    /// is already a Principal, and for `cron` and `upstream`.
    pub fn actor_id(&self) -> Option<&str> {
        let a = match self {
            Event::Push { actor_id, .. }
            | Event::PullRequest { actor_id, .. }
            | Event::Tag { actor_id, .. }
            | Event::Release { actor_id, .. }
            | Event::Comment { actor_id, .. } => actor_id.as_str(),
            _ => "",
        };
        (!a.is_empty()).then_some(a)
    }

    /// The run **Headline** (CONTEXT §4.5, ADR-0057) — the one normalized human
    /// line that says *what a run is about*, its meaning fixed by the trigger
    /// kind. For `push` it is the head commit **subject** (the first line of
    /// `message`); for `pull_request` it is the PR **title**; for `manual` / `api`
    /// it is the operator-supplied dispatch **reason** (optional). Truncated to
    /// [`TRIGGER_TITLE_MAX`] chars on a **char boundary** (never
    /// mid-UTF-8-sequence) and returned **clean** — no ellipsis; the UI owns the
    /// overflow signal. `None` when there is no headline (an empty commit
    /// message / PR title / reason, or a kind that carries none —
    /// `tag`/`release`/`comment`). A `cron` Run's headline is its schedule, an
    /// `upstream` Run's is `<pipeline> <status>`. Display/audit only; this
    /// value never enters [`Event::context()`].
    pub fn trigger_title(&self) -> Option<String> {
        // An upstream Run's headline names what it follows: `ci succeeded`.
        if let Event::Upstream {
            pipeline, status, ..
        } = self
        {
            if pipeline.is_empty() {
                return None;
            }
            return cap_trigger_title(&format!("{pipeline} {status}"));
        }
        let raw = match self {
            // The commit subject = the first line of the message; the body is
            // dropped (ADR-0057 §1).
            Event::Push { message, .. } => message.lines().next().unwrap_or_default(),
            // A PR's headline is its title verbatim (single line already); the
            // base branch is a separate origin fact, not part of the headline.
            Event::PullRequest { title, .. } => title,
            // A manual/api dispatch's headline is its (optional) reason (ADR-0057
            // §3). `None` reason ⇒ no headline; the endpoint never requires one
            // (requiredness is an Environment ProtectionRule at admission, thread D).
            Event::Manual { reason, .. } | Event::Api { reason, .. } => {
                reason.as_deref().unwrap_or_default()
            }
            // A cron Run's headline is the schedule that fired.
            Event::Cron { schedule, .. } => schedule,
            _ => "",
        };
        cap_trigger_title(raw)
    }

    /// The repository this event targets. Every kind carries one: `manual`/`api`
    /// dispatch and `cron` name theirs explicitly (ADR-0043, git-bug 5d5fc8a).
    pub fn repo(&self) -> Option<&RepoRef> {
        match self {
            Event::Push { repo, .. }
            | Event::PullRequest { repo, .. }
            | Event::Tag { repo, .. }
            | Event::Release { repo, .. }
            | Event::Comment { repo, .. }
            | Event::Manual { repo, .. }
            | Event::Api { repo, .. }
            | Event::Upstream { repo, .. }
            | Event::Cron { repo, .. } => Some(repo),
        }
    }

    /// The trigger's values a `${{ event.* }}` template may read
    /// (ADR-0076 §9), as the event carries them, **unchecked**:
    /// `scarab_pipeline::event::facts` keeps the ones that pass their check.
    /// `repo.clone_url` is not here: the server computes it from the
    /// connection registry. `actor`, `body`, `schedule` and the provenance
    /// fields are never here.
    pub fn template_fields(&self) -> serde_json::Map<String, serde_json::Value> {
        use serde_json::json;
        let mut e = serde_json::Map::new();
        e.insert("kind".into(), json!(self.trigger_kind().as_str()));
        if let Some(r) = self.repo() {
            e.insert("repo".into(), json!({ "owner": r.owner, "name": r.name }));
        }
        let branch = |r: &str| json!(r.strip_prefix("refs/heads/").unwrap_or(r));
        match self {
            Event::Push { r#ref, after, .. } => {
                e.insert("ref".into(), json!(r#ref));
                e.insert("branch".into(), branch(r#ref));
                e.insert("sha".into(), json!(after));
            }
            Event::PullRequest {
                number, head, fork, ..
            } => {
                e.insert("number".into(), json!(number));
                e.insert("sha".into(), json!(head));
                e.insert("fork".into(), json!(fork));
            }
            Event::Tag { tag, sha, .. } | Event::Release { tag, sha, .. } => {
                e.insert("tag".into(), json!(tag));
                e.insert("ref".into(), json!(format!("refs/tags/{tag}")));
                if !sha.is_empty() {
                    e.insert("sha".into(), json!(sha));
                }
            }
            Event::Comment { issue, .. } => {
                e.insert("issue".into(), json!(issue));
            }
            Event::Manual { r#ref, sha, .. }
            | Event::Api { r#ref, sha, .. }
            | Event::Cron { r#ref, sha, .. } => {
                e.insert("ref".into(), json!(r#ref));
                e.insert("branch".into(), branch(r#ref));
                e.insert("sha".into(), json!(sha));
            }
            Event::Upstream {
                run, r#ref, sha, ..
            } => {
                e.insert("run".into(), json!(run));
                if !r#ref.is_empty() {
                    e.insert("ref".into(), json!(r#ref));
                    e.insert("branch".into(), branch(r#ref));
                }
                e.insert("sha".into(), json!(sha));
            }
        }
        e
    }

    /// The paths this event changed, or why they are unknown (git-bug
    /// 418f55e). A push's come from the forge's compare API (ADR-0081) and a
    /// pull request's from its files API; the server asks either only when a
    /// Pipeline reads them, so here they are
    /// [`NotFetched`](PathsUnknown::NotFetched), or for a push whatever its
    /// payload already decided ([`push_payload_paths`]). Every other kind has
    /// none.
    pub fn changed_paths(&self) -> ChangedPaths {
        match self {
            Event::Push { changed_paths, .. } => changed_paths.clone(),
            Event::PullRequest { .. } => ChangedPaths::Unknown(PathsUnknown::NotFetched),
            _ => ChangedPaths::Unknown(PathsUnknown::NotGiven),
        }
    }

    /// The context a `when:` evaluates against: [`context`](Self::context)
    /// plus `event.changed_paths` when they are known and
    /// `event.changed_paths_known` ([`ChangedPaths::apply_to`]). Kept out of
    /// `context()`, which the Run stores, so a Run never stores the list.
    pub fn when_context(&self) -> serde_json::Value {
        let mut ctx = self.context();
        self.changed_paths().apply_to(&mut ctx);
        ctx
    }

    /// A stable, flat JSON context for CEL trigger matching / interpolation
    /// (ADR-0010): `{ "event": { "kind", "repo", … } }` with event-specific
    /// fields (`branch`/`ref`/`sha` for push, `tag`, `number`, …). Authoring
    /// reads e.g. `event.branch == 'main'`.
    ///
    /// **Security boundary (ADR-0057 §2, Q6/Q7 — load-bearing, do not undo):**
    /// the provenance/**Headline** fields (`Push::message`,
    /// `PullRequest::title` / `PullRequest::base`, and the manual/api dispatch
    /// `reason`) are **deliberately excluded** from
    /// this map. `${{ event.message }}` spliced into a `run:` script is the
    /// GitHub-Actions script-injection class, and shell has no context-free
    /// escape (the sink — quoted / unquoted / env / arg — is unknowable at
    /// template time). These fields have no matching or interpolation use, so
    /// exposing them would be pure attack surface with zero benefit; they flow
    /// only adapter → `Event` field → `trigger_title` / origin column → DTO →
    /// UI (which escapes). `Comment::body` *is* here because comment-command
    /// triggers structurally need to match it.
    pub fn context(&self) -> serde_json::Value {
        use serde_json::json;
        let mut e = serde_json::Map::new();
        e.insert("kind".into(), json!(self.trigger_kind().as_str()));
        if let Some(r) = self.repo() {
            e.insert("repo".into(), json!({ "owner": r.owner, "name": r.name }));
        }
        match self {
            Event::Push { r#ref, after, .. } => {
                e.insert("ref".into(), json!(r#ref));
                e.insert(
                    "branch".into(),
                    json!(r#ref.strip_prefix("refs/heads/").unwrap_or(r#ref)),
                );
                e.insert("sha".into(), json!(after));
            }
            Event::Tag { tag, sha, .. } | Event::Release { tag, sha, .. } => {
                e.insert("tag".into(), json!(tag));
                e.insert("ref".into(), json!(format!("refs/tags/{tag}")));
                // Empty until the server resolved the tag: a Pipeline that
                // reads `event.sha` is then refused as for a trigger with
                // none, not for a malformed commit.
                if !sha.is_empty() {
                    e.insert("sha".into(), json!(sha));
                }
            }
            Event::PullRequest {
                number, head, fork, ..
            } => {
                e.insert("number".into(), json!(number));
                e.insert("sha".into(), json!(head));
                e.insert("fork".into(), json!(fork));
            }
            Event::Comment { issue, body, .. } => {
                e.insert("issue".into(), json!(issue));
                e.insert("body".into(), json!(body));
            }
            Event::Cron {
                r#ref,
                sha,
                schedule,
                ..
            } => {
                e.insert("schedule".into(), json!(schedule));
                e.insert("ref".into(), json!(r#ref));
                e.insert(
                    "branch".into(),
                    json!(r#ref.strip_prefix("refs/heads/").unwrap_or(r#ref)),
                );
                e.insert("sha".into(), json!(sha));
            }
            Event::Manual {
                actor,
                r#ref,
                sha,
                fork,
                ..
            }
            | Event::Api {
                actor,
                r#ref,
                sha,
                fork,
                ..
            } => {
                e.insert("actor".into(), json!(actor));
                // Whether the dispatched commit is fork code (ADR-0086 §9),
                // recorded with the Run like a pull request's, so the paths
                // that read the recorded trigger back see it: a fork dispatch
                // starts no follow-up, its launches count as fork code, and it
                // gets no cloud identity outside an Environment.
                e.insert("fork".into(), json!(fork));
                // Exposed like push's (ADR-0043): `ref` is the symbolic dispatch
                // ref, `branch` its short form, and `sha` the resolved commit the
                // run is pinned to — so a `when:` guard on `manual`/`api`, the
                // self-describing Run, and commit-status posting all see them.
                e.insert("ref".into(), json!(r#ref));
                e.insert(
                    "branch".into(),
                    json!(r#ref.strip_prefix("refs/heads/").unwrap_or(r#ref)),
                );
                e.insert("sha".into(), json!(sha));
            }
            Event::Upstream {
                run,
                pipeline,
                status,
                r#ref,
                sha,
                chain,
                allowed_failures,
                skipped_by_condition,
                skipped_by_condition_truncated,
                check_lanes,
                ..
            } => {
                e.insert("run".into(), json!(run));
                e.insert("pipeline".into(), json!(pipeline));
                e.insert("status".into(), json!(status));
                e.insert("ref".into(), json!(r#ref));
                e.insert(
                    "branch".into(),
                    json!(r#ref.strip_prefix("refs/heads/").unwrap_or(r#ref)),
                );
                e.insert("sha".into(), json!(sha));
                e.insert("chain".into(), json!(chain));
                e.insert("allowed_failures".into(), json!(allowed_failures));
                e.insert("skipped_by_condition".into(), json!(skipped_by_condition));
                e.insert(
                    "skipped_by_condition_truncated".into(),
                    json!(skipped_by_condition_truncated),
                );
                e.insert("check_lanes".into(), json!(check_lanes));
            }
        }
        json!({ "event": serde_json::Value::Object(e) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::TRIGGER_TITLE_MAX;

    fn repo() -> RepoRef {
        RepoRef {
            owner: "acme".into(),
            name: "app".into(),
        }
    }

    fn cron(schedule: &str) -> Event {
        Event::Cron {
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            sha: "c0ffee".into(),
            schedule: schedule.into(),
        }
    }

    #[test]
    fn every_event_maps_to_its_trigger_kind() {
        let cases = [
            (
                Event::Push {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    r#ref: "refs/heads/main".into(),
                    after: "deadbeef".into(),
                    message: "fix: the thing".into(),
                    before: String::new(),
                    changed_paths: Default::default(),
                },
                TriggerKind::Push,
            ),
            (
                Event::PullRequest {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    number: 7,
                    head: "cafe".into(),
                    title: "add the widget".into(),
                    base: "main".into(),
                    head_branch: "feature".into(),
                    fork: false,
                },
                TriggerKind::PullRequest,
            ),
            (
                Event::Tag {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    tag: "v1".into(),
                    sha: String::new(),
                },
                TriggerKind::Tag,
            ),
            (
                Event::Release {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    tag: "v1".into(),
                    sha: String::new(),
                },
                TriggerKind::Release,
            ),
            (
                Event::Comment {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    issue: 1,
                    body: "/deploy".into(),
                    pull_request: false,
                },
                TriggerKind::Comment,
            ),
            (cron("0 * * * *"), TriggerKind::Cron),
            (
                Event::Manual {
                    fork: false,
                    actor: "u".into(),
                    repo: repo(),
                    r#ref: "refs/heads/main".into(),
                    sha: "deadbeef".into(),
                    reason: None,
                    via: None,
                },
                TriggerKind::Manual,
            ),
            (
                Event::Api {
                    fork: false,
                    actor: "bot".into(),
                    repo: repo(),
                    r#ref: "refs/heads/main".into(),
                    sha: "deadbeef".into(),
                    reason: None,
                    via: None,
                },
                TriggerKind::Api,
            ),
            (
                Event::Upstream {
                    repo: repo(),
                    run: "r1".into(),
                    generation: 0,
                    pipeline: "ci".into(),
                    status: "succeeded".into(),
                    r#ref: "refs/heads/main".into(),
                    sha: "deadbeef".into(),
                    actor: "octocat".into(),
                    chain: vec!["ci".into()],
                    allowed_failures: Vec::new(),
                    skipped_by_condition: Vec::new(),
                    skipped_by_condition_truncated: false,
                    check_lanes: Default::default(),
                    rerun_by: Vec::new(),
                },
                TriggerKind::Upstream,
            ),
        ];
        for (event, kind) in cases {
            assert_eq!(event.trigger_kind(), kind);
        }
    }

    #[test]
    fn actor_is_exposed_for_principal_events_and_none_otherwise() {
        // A webhook variant carries its normalized sender login.
        assert_eq!(
            Event::Push {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                after: "abc".into(),
                message: "subject".into(),
                before: String::new(),
                changed_paths: Default::default(),
            }
            .actor(),
            Some("octocat")
        );
        // A dispatch carries its actor too.
        assert_eq!(
            Event::Manual {
                fork: false,
                actor: "alice".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "abc".into(),
                reason: None,
                via: None,
            }
            .actor(),
            Some("alice")
        );
        // Internally-originated events have no forge principal.
        assert_eq!(cron("0 * * * *").actor(), None);
        // An empty stored login (payload had no sender) reads as None, not "".
        assert_eq!(
            Event::Push {
                actor: String::new(),
                actor_id: String::new(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                after: "abc".into(),
                message: "subject".into(),
                before: String::new(),
                changed_paths: Default::default(),
            }
            .actor(),
            None
        );
    }

    #[test]
    fn fork_pr_is_detected() {
        let fork = Event::PullRequest {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            number: 1,
            head: "x".into(),
            title: "fork PR".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork: true,
        };
        let internal = Event::PullRequest {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            number: 2,
            head: "y".into(),
            title: "internal PR".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork: false,
        };
        assert!(fork.is_fork_code());
        assert!(!internal.is_fork_code());
        assert!(fork.context()["event"]["fork"].as_bool().unwrap());
        // Non-PR events are never fork PRs.
        assert!(!Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            r#ref: "main".into(),
            after: "z".into(),
            message: "subject".into(),
            before: String::new(),
            changed_paths: Default::default(),
        }
        .is_fork_code());
    }

    #[test]
    fn every_event_carries_its_repo() {
        // A cron fire names its repo, default branch and head (git-bug 5d5fc8a).
        let c = cron("@daily");
        assert_eq!(c.repo(), Some(&repo()));
        assert_eq!(c.trigger_title().as_deref(), Some("@daily"));
        let ctx = c.context();
        assert_eq!(ctx["event"]["branch"], "main");
        assert_eq!(ctx["event"]["sha"], "c0ffee");
        assert_eq!(ctx["event"]["schedule"], "@daily");
        assert_eq!(c.template_fields()["sha"], "c0ffee");
        // `manual`/`api` dispatch now carry (and return) their target repo + ref,
        // and `context()` still exposes the actor (ADR-0043).
        for event in [
            Event::Manual {
                fork: false,
                actor: "u".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "cafef00d".into(),
                reason: None,
                via: None,
            },
            Event::Api {
                fork: false,
                actor: "bot".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "cafef00d".into(),
                reason: None,
                via: None,
            },
        ] {
            assert_eq!(event.repo(), Some(&repo()));
            let ctx = event.context();
            assert_eq!(ctx["event"]["repo"]["owner"], "acme");
            assert_eq!(ctx["event"]["ref"], "refs/heads/main");
            assert_eq!(ctx["event"]["branch"], "main");
            assert_eq!(ctx["event"]["sha"], "cafef00d", "resolved commit exposed");
            assert!(ctx["event"]["actor"].is_string(), "actor still exposed");
        }
        assert_eq!(
            Event::Push {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                r#ref: "main".into(),
                after: "x".into(),
                message: "subject".into(),
                before: String::new(),
                changed_paths: Default::default(),
            }
            .repo(),
            Some(&repo())
        );
    }

    #[test]
    fn protection_ref_is_the_symbolic_branch_tag_ref_not_the_commit() {
        // Push/Manual/Api carry the symbolic ref verbatim; the commit lives
        // elsewhere (Push::after, Manual/Api::sha), never returned here.
        assert_eq!(
            Event::Push {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                after: "deadbeef".into(),
                message: "subject".into(),
                before: String::new(),
                changed_paths: Default::default(),
            }
            .protection_ref()
            .as_deref(),
            Some("refs/heads/main"),
        );
        assert_eq!(
            Event::Manual {
                fork: false,
                actor: "u".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "deadbeef".into(),
                reason: None,
                via: None,
            }
            .protection_ref()
            .as_deref(),
            Some("refs/heads/main"),
        );
        assert_eq!(
            Event::Api {
                fork: false,
                actor: "bot".into(),
                repo: repo(),
                r#ref: "refs/heads/release/1.2".into(),
                sha: "deadbeef".into(),
                reason: None,
                via: None,
            }
            .protection_ref()
            .as_deref(),
            Some("refs/heads/release/1.2"),
        );
        // Tag/Release synthesize a `refs/tags/*` ref.
        assert_eq!(
            Event::Tag {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                tag: "v1".into(),
                sha: String::new(),
            }
            .protection_ref()
            .as_deref(),
            Some("refs/tags/v1"),
        );
        assert_eq!(
            Event::Release {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                tag: "v2".into(),
                sha: String::new(),
            }
            .protection_ref()
            .as_deref(),
            Some("refs/tags/v2"),
        );
        // A PR's protection ref is its pull ref — never a branch ref, so a PR is
        // fenced out of a branch-scoped Environment (the fail-safe).
        assert_eq!(
            Event::PullRequest {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                number: 7,
                head: "cafe".into(),
                title: "add the widget".into(),
                base: "main".into(),
                head_branch: "feature".into(),
                fork: false
            }
            .protection_ref()
            .as_deref(),
            Some("refs/pull/7/head"),
        );
        // A cron fire runs on the default branch it read at fire time.
        assert_eq!(
            cron("@daily").protection_ref().as_deref(),
            Some("refs/heads/main")
        );
        assert_eq!(
            Event::Comment {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                issue: 1,
                body: "/deploy".into(),
                pull_request: false,
            }
            .protection_ref(),
            None,
        );
        // A follow-up runs on its upstream's ref; none when it had none.
        let upstream = |r#ref: &str| Event::Upstream {
            repo: repo(),
            run: "r1".into(),
            generation: 0,
            pipeline: "ci".into(),
            status: "succeeded".into(),
            r#ref: r#ref.into(),
            sha: "deadbeef".into(),
            actor: String::new(),
            chain: Vec::new(),
            allowed_failures: Vec::new(),
            skipped_by_condition: Vec::new(),
            skipped_by_condition_truncated: false,
            check_lanes: Default::default(),
            rerun_by: Vec::new(),
        };
        assert_eq!(
            upstream("refs/heads/main").protection_ref().as_deref(),
            Some("refs/heads/main"),
        );
        assert_eq!(upstream("").protection_ref(), None);
    }

    #[test]
    fn push_context_exposes_branch_and_sha_for_cel() {
        let ctx = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            after: "deadbeef".into(),
            message: "feat: add the widget".into(),
            before: String::new(),
            changed_paths: Default::default(),
        }
        .context();
        assert_eq!(ctx["event"]["kind"], "push");
        assert_eq!(ctx["event"]["branch"], "main");
        assert_eq!(ctx["event"]["ref"], "refs/heads/main");
        assert_eq!(ctx["event"]["sha"], "deadbeef");
        assert_eq!(ctx["event"]["repo"]["owner"], "acme");
    }

    /// A tag or release Run reads the commit the server pinned as
    /// `event.sha`, in the stored trigger (`context`) and in its templates,
    /// and both kinds carry their `refs/tags/` ref, which a follow-up of a
    /// release Run inherits. Before the commit is pinned there is no `sha`
    /// at all (GH 285).
    #[test]
    fn a_tag_or_release_carries_its_pinned_commit_and_ref() {
        let commit = "c".repeat(40);
        for kind in [TriggerKind::Tag, TriggerKind::Release] {
            let mut event = match kind {
                TriggerKind::Tag => Event::Tag {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    tag: "v1".into(),
                    sha: String::new(),
                },
                _ => Event::Release {
                    actor: "octocat".into(),
                    actor_id: String::new(),
                    repo: repo(),
                    tag: "v1".into(),
                    sha: String::new(),
                },
            };
            assert!(event.context()["event"].get("sha").is_none(), "{kind:?}");
            assert!(!event.template_fields().contains_key("sha"), "{kind:?}");

            event.pin_tag_commit(&commit);
            let ctx = event.context();
            let fields = event.template_fields();
            assert_eq!(ctx["event"]["sha"], commit.as_str(), "{kind:?}");
            assert_eq!(ctx["event"]["ref"], "refs/tags/v1", "{kind:?}");
            assert_eq!(fields["sha"], commit.as_str(), "{kind:?}");
            assert_eq!(fields["ref"], "refs/tags/v1", "{kind:?}");
        }
    }

    #[test]
    fn push_message_is_excluded_from_context_map() {
        // Security boundary (ADR-0057 §2, Q6/Q7): the commit message is a
        // provenance/Headline field — it MUST NOT enter the CEL/`${{ }}` context
        // map, or `${{ event.message }}` becomes a shell script-injection sink.
        let ctx = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            after: "deadbeef".into(),
            message: "$(rm -rf /) evil subject".into(),
            before: String::new(),
            changed_paths: Default::default(),
        }
        .context();
        assert!(
            ctx["event"].get("message").is_none(),
            "the commit message must never appear in the trigger-matching context"
        );
        // Belt-and-suspenders: the injection string appears nowhere in the map.
        assert!(
            !ctx.to_string().contains("rm -rf"),
            "no part of the message may leak into the flat context"
        );
    }

    // Attack: a forge answer names files with shell and template syntax and
    // a newline, and repeats a path.
    // Safe outcome: the names are list items in the `when:` context only, once
    // each, and never in the context `${{ }}` templates read.
    #[test]
    fn hostile_path_names_stay_out_of_the_template_context() {
        let hostile = ["$(rm -rf /)", "${{ secrets.TOKEN }}", "a\n- b: c", "q\"';`"];
        let changed_paths = ChangedPaths::from_paths(
            hostile
                .iter()
                .chain(hostile.iter())
                .chain(["src/a.rs", "", "src/a.rs"].iter())
                .map(|p| p.to_string()),
        );
        let ChangedPaths::Known(paths) = &changed_paths else {
            panic!("expected a known list, got {changed_paths:?}");
        };
        assert_eq!(
            paths.len(),
            hostile.len() + 1,
            "each path once: {}",
            paths.len()
        );
        let event = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            before: "1111111111111111111111111111111111111111".into(),
            after: "deadbeef".into(),
            message: "subject".into(),
            changed_paths,
        };
        let template_ctx = event.context();
        assert!(template_ctx["event"].get("changed_paths").is_none());
        assert!(!template_ctx.to_string().contains("rm -rf"));
        assert!(!template_ctx.to_string().contains("secrets.TOKEN"));
        assert!(
            !template_ctx.to_string().contains("1111111111"),
            "`before` is not a context field"
        );
        assert_eq!(
            event.when_context()["event"]["changed_paths"]
                .as_array()
                .map(Vec::len),
            Some(hostile.len() + 1)
        );
    }

    /// A pull request's paths come from the forge's files API, asked later,
    /// so the event itself says they were not fetched; a tag carries none.
    #[test]
    fn only_a_push_carries_its_own_changed_paths() {
        let pr = Event::PullRequest {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            number: 1,
            head: "2222222222222222222222222222222222222222".into(),
            title: "t".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork: false,
        };
        assert_eq!(
            pr.changed_paths(),
            ChangedPaths::Unknown(PathsUnknown::NotFetched)
        );
        let tag = Event::Tag {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            tag: "v1".into(),
            sha: String::new(),
        };
        assert_eq!(
            tag.changed_paths(),
            ChangedPaths::Unknown(PathsUnknown::NotGiven)
        );
    }

    #[test]
    fn pull_request_title_and_base_are_excluded_from_context_map() {
        // Security boundary (ADR-0057 §2, Q6/Q7): a PR's title (fork-PR titles are
        // attacker-controlled) and base branch are provenance fields — they MUST
        // NOT enter the CEL/`${{ }}` context map. The matching context stays
        // byte-for-byte as lean as before the enrichment.
        let ctx = Event::PullRequest {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            number: 7,
            head: "cafe".into(),
            title: "$(rm -rf /) evil title".into(),
            base: "release/injected".into(),
            head_branch: "fork/injected".into(),
            fork: true,
        }
        .context();
        assert!(
            ctx["event"].get("title").is_none(),
            "the PR title must never appear in the trigger-matching context"
        );
        assert!(
            ctx["event"].get("base").is_none(),
            "the PR base must never appear in the trigger-matching context"
        );
        // Belt-and-suspenders: neither value leaks anywhere into the flat map.
        let flat = ctx.to_string();
        assert!(!flat.contains("rm -rf"), "no part of the title may leak");
        assert!(
            !flat.contains("release/injected"),
            "no part of the base may leak"
        );
        assert!(
            !flat.contains("fork/injected"),
            "no part of the head branch may leak"
        );
    }

    #[test]
    fn trigger_title_drops_a_nul() {
        // Postgres cannot store U+0000 in `text` (git-bug 10584e2).
        let title = Event::PullRequest {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            number: 7,
            head: "cafe".into(),
            title: "feat:\u{0} add\u{0} the widget".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork: false,
        }
        .trigger_title();
        assert_eq!(title.as_deref(), Some("feat: add the widget"));
        assert_eq!(cap_trigger_title("\u{0} \u{0}"), None);
    }

    #[test]
    fn trigger_title_of_a_pull_request_is_its_title() {
        // A PR's headline is its title verbatim; the base branch is NOT part of it.
        let title = Event::PullRequest {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            number: 7,
            head: "cafe".into(),
            title: "feat: add the widget".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork: false,
        }
        .trigger_title();
        assert_eq!(title.as_deref(), Some("feat: add the widget"));

        // An empty title yields no headline (graceful degrade).
        assert_eq!(
            Event::PullRequest {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                number: 7,
                head: "cafe".into(),
                title: String::new(),
                base: "main".into(),
                head_branch: "feature".into(),
                fork: false,
            }
            .trigger_title(),
            None
        );
    }

    #[test]
    fn manual_and_api_reason_is_excluded_from_context_map() {
        // Security boundary (ADR-0057 §2, Q6/Q7): a dispatch reason is a
        // provenance/Headline field — it MUST NOT enter the CEL/`${{ }}` context
        // map (`${{ event.reason }}` spliced into a `run:` is a shell-injection
        // sink). Assert absence on BOTH dispatch kinds; the matching context stays
        // exactly as lean as a reason-less dispatch.
        for event in [
            Event::Manual {
                fork: false,
                actor: "alice".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "cafef00d".into(),
                reason: Some("$(rm -rf /) ship it".into()),
                via: None,
            },
            Event::Api {
                fork: false,
                actor: "bot".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "cafef00d".into(),
                reason: Some("$(rm -rf /) ship it".into()),
                via: None,
            },
        ] {
            let ctx = event.context();
            assert!(
                ctx["event"].get("reason").is_none(),
                "the dispatch reason must never appear in the trigger-matching context"
            );
            // Belt-and-suspenders: the injection string appears nowhere in the map.
            assert!(
                !ctx.to_string().contains("rm -rf"),
                "no part of the reason may leak into the flat context"
            );
        }
    }

    #[test]
    fn trigger_title_of_a_dispatch_is_its_reason() {
        // A manual/api dispatch's headline is its operator-supplied reason verbatim
        // (ADR-0057 §3). Present on both kinds; a `None` reason yields no headline.
        assert_eq!(
            Event::Manual {
                fork: false,
                actor: "alice".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "abc".into(),
                reason: Some("  hotfix the prod outage  ".into()),
                via: None,
            }
            .trigger_title()
            .as_deref(),
            // Trimmed like every other headline; body/whitespace normalized.
            Some("hotfix the prod outage")
        );
        assert_eq!(
            Event::Api {
                fork: false,
                actor: "bot".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "abc".into(),
                reason: Some("nightly deploy".into()),
                via: None,
            }
            .trigger_title()
            .as_deref(),
            Some("nightly deploy")
        );
        // No reason ⇒ no headline (optional at dispatch; requiredness is thread D).
        assert_eq!(
            Event::Api {
                fork: false,
                actor: "bot".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "abc".into(),
                reason: None,
                via: None,
            }
            .trigger_title(),
            None
        );
    }

    #[test]
    fn trigger_title_is_the_commit_subject_first_line_only() {
        // The subject is the first line; the body (blank line + prose) is dropped.
        let title = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            after: "deadbeef".into(),
            message: "fix: handle empty input\n\nA longer body explaining why.\n".into(),
            before: String::new(),
            changed_paths: Default::default(),
        }
        .trigger_title();
        assert_eq!(title.as_deref(), Some("fix: handle empty input"));

        // An empty message yields no headline (graceful degrade).
        assert_eq!(
            Event::Push {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                after: "deadbeef".into(),
                message: String::new(),
                before: String::new(),
                changed_paths: Default::default(),
            }
            .trigger_title(),
            None
        );

        // A manual dispatch with no reason carries no headline (graceful degrade).
        assert_eq!(
            Event::Manual {
                fork: false,
                actor: "u".into(),
                repo: repo(),
                r#ref: "refs/heads/main".into(),
                sha: "abc".into(),
                reason: None,
                via: None,
            }
            .trigger_title(),
            None
        );
    }

    #[test]
    fn trigger_title_caps_on_a_char_boundary_without_splitting_utf8() {
        // A subject of multi-byte chars past the cap: the result is exactly
        // TRIGGER_TITLE_MAX chars, no partial UTF-8 sequence, no ellipsis.
        let subject = "é".repeat(TRIGGER_TITLE_MAX + 50);
        let title = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            after: "deadbeef".into(),
            message: subject,
            before: String::new(),
            changed_paths: Default::default(),
        }
        .trigger_title()
        .expect("a non-empty subject yields a headline");
        assert_eq!(title.chars().count(), TRIGGER_TITLE_MAX);
        assert!(!title.ends_with('…'), "stored value is clean — no ellipsis");
        // `String` is always valid UTF-8; assert we cut at a boundary explicitly.
        assert!(title.is_char_boundary(title.len()));
    }

    #[test]
    fn trigger_kind_as_str_matches_serde_token() {
        assert_eq!(TriggerKind::PullRequest.as_str(), "pull_request");
        assert_eq!(TriggerKind::Push.as_str(), "push");
    }
}
