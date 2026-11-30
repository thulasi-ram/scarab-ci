//! The Policy API (ADR-0075 §7, §9, §10, §11): org Policies, Project typed
//! settings, their version history, the decision logs, and the policy test
//! API.
//!
//! - **Org Policies** (`/v1/orgs/{org}/policies`) take CEL rules or a typed
//!   setting. Read on the Org to read them, Administer on the Org to write.
//! - **Project typed settings** (`/v1/orgs/{org}/projects/{project}/policies`)
//!   take a typed setting only (§7): a CEL body is a 400. Read on the
//!   Project to read them, Administer on the Project to write; an org admin
//!   passes both.
//! - Every body is compiled before it is saved, for its level: a Policy whose
//!   checkpoint the engine does not consult yet is refused there (400).
//!
//! **Step-up (§10).** Adding a Policy tightens (`policy.create` is Exempt). An
//! edit or delete is Conditional on the Policy as stored: when it is in
//! `audit` mode it enforces nothing, so changing it needs no step-up (this
//! covers moving it from `audit` to `enforce`); otherwise any change to an
//! enforced Policy counts as loosening, since whether an edited rule is
//! looser cannot be decided in general (fail closed). A save that changes
//! nothing is exempt. The confirmation that approved a save is recorded on
//! its PolicyVersion (`step_up_ref`).
//!
//! **Optimistic concurrency (ADR-0073 §3).** A write names the version it
//! was judged against: `expected_version` in the body of a PUT, and the
//! `expected_version` query parameter of a DELETE (a DELETE has no body).
//! A version other than the stored one is a 409 before anything is judged,
//! and the store writes only if it is still that version, so a concurrent
//! edit cannot slip a loosening past a write judged as exempt.
//!
//! **The policy test API** (`POST /v1/orgs/{org}/policy-test`) evaluates
//! without enforcing and without recording (§9). It takes a draft Policy, a
//! stored one, or none (the Project's effective Policies, what admission
//! would consult), against a supplied input, a recorded decision's input,
//! or a Pipeline compiled here from the YAML and library sources the caller
//! sends (no forge read). `scarab validate --server` calls the last form.
//! The effective Policies need Read on the input's Project, an org Policy by
//! id needs Read on the org, and a draft needs Administer on the org. Every
//! checkpoint is evaluated; the Pipeline form builds a `run.create` input.
//! `…/policy-test/replay` evaluates a draft over the newest recorded
//! decisions at its checkpoint and answers the ones whose outcome changes.
//!
//! **The policy editor's reads.** `…/policies/check` compiles a draft and
//! answers its diagnostics (errors and `has()` warnings, each at a path and
//! a line and column of the rule) and the fields each rule reads, without
//! saving. `GET /v1/policy-checkpoints` serves each checkpoint's input
//! schema, the effects it allows and its `match` keys.
//! `…/policy-decisions/counts` counts each Policy's denies and would-denies
//! since a time; the decision log filters by checkpoint, Policy and time.

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::{DbError, RunId};
use scarab_identity::Action;
use scarab_policy::decision::{PolicyDecision, PolicyOutcome, PolicyResult};
use scarab_policy::evaluate::{evaluate, evaluate_stored, MatchContext};
use scarab_policy::ir::{check_policy, compile, Level, Predicate, RuleIr};
use scarab_policy::policy::{Checkpoint, Mode, Policy};
use scarab_policy::run_create::{self, TriggerKind};
use scarab_policy::schema::Schema;
use scarab_policy::store::{
    DecisionCursor, DecisionFilter, DecisionRecord, NewPolicy, PolicyChange, PolicyScope,
    PolicyStore, PolicyStoreError, PolicyVersion, StoredPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::base::orgs::rbac_scope;
use crate::step_up::GuardCtx;
use crate::{authorize_scoped, run_scope, ApiError, AppState};

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// A stored Policy, at its current version.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyDto {
    pub id: String,
    /// `org` or `project`.
    pub level: String,
    pub org: String,
    /// The Project of a Project typed setting; absent at the org level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub name: String,
    /// 1 on create; each save, the delete included, adds one. A PUT or
    /// DELETE names it as `expected_version`.
    pub version: u64,
    /// The authored Policy: `name`, `checkpoint`, `match`,
    /// `mode`, and `rules` or `setting`.
    #[schema(value_type = Object)]
    pub policy: Policy,
    /// SHA-256 of the Policy's canonical JSON.
    pub content_hash: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Deleted Policies keep their history and are not consulted.
    pub deleted: bool,
}

impl From<StoredPolicy> for PolicyDto {
    fn from(p: StoredPolicy) -> Self {
        PolicyDto {
            id: p.id,
            level: match p.scope.level() {
                Level::Org => "org",
                Level::Project => "project",
            }
            .to_string(),
            org: p.scope.org().to_string(),
            project: p.scope.project().map(str::to_string),
            name: p.name,
            version: p.version,
            policy: p.body,
            content_hash: p.content_hash,
            created_at: p.created_at,
            updated_at: p.updated_at,
            deleted: p.deleted,
        }
    }
}

/// One saved version of a Policy.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyVersionDto {
    pub version: u64,
    #[schema(value_type = Object)]
    pub policy: Policy,
    pub content_hash: String,
    /// The handle of the Principal who saved it.
    pub author: String,
    pub reason: String,
    /// The StepUpConfirmation that approved this save, when one was needed.
    pub step_up_ref: Option<String>,
    /// This version deleted the Policy.
    pub deleted: bool,
    pub at: i64,
}

impl From<PolicyVersion> for PolicyVersionDto {
    fn from(v: PolicyVersion) -> Self {
        PolicyVersionDto {
            version: v.version,
            policy: v.body,
            content_hash: v.content_hash,
            author: v.author,
            reason: v.reason,
            step_up_ref: v.step_up_ref,
            deleted: v.deleted,
            at: v.at,
        }
    }
}

/// `POST …/policies`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePolicyRequest {
    /// The authored Policy. At the Project level it must be a
    /// typed `setting`.
    #[schema(value_type = Object)]
    pub policy: Value,
    /// Why, recorded on the PolicyVersion. At most 2,000 bytes.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `PUT …/policies/{id}`: the whole Policy, replaced.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePolicyRequest {
    #[schema(value_type = Object)]
    pub policy: Value,
    /// The version this edit was made against; another stored version is a
    /// 409.
    pub expected_version: u64,
    #[serde(default)]
    pub reason: Option<String>,
}

/// `DELETE …/policies/{id}` query.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct DeletePolicyQuery {
    /// The version the delete was judged against; another stored version is
    /// a 409.
    pub expected_version: u64,
    pub reason: Option<String>,
}

/// A recorded PolicyDecision.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyDecisionRecordDto {
    pub id: String,
    pub org: String,
    pub project: Option<String>,
    /// The Run the decision admitted; absent for a refused `run.create`.
    pub run_id: Option<String>,
    pub step_id: Option<String>,
    pub attempt: Option<u32>,
    pub at: i64,
    /// The PolicyDecision: `checkpoint`, `schema_version`, `input`,
    /// `policy_set_digest`, `results` (one per Policy: `policy_id`,
    /// `version`, `name`, `level`, `mode`, `outcome`), and `outcome`
    /// (`{kind: allow}` or `{kind: deny, messages}`).
    #[schema(value_type = Object)]
    pub decision: PolicyDecision,
}

impl From<DecisionRecord> for PolicyDecisionRecordDto {
    fn from(d: DecisionRecord) -> Self {
        PolicyDecisionRecordDto {
            id: d.id,
            org: d.org,
            project: d.project,
            run_id: d.run_id,
            step_id: d.step_id,
            attempt: d.attempt,
            at: d.at,
            decision: d.decision,
        }
    }
}

/// One page of the org decision log, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyDecisionPageDto {
    pub decisions: Vec<PolicyDecisionRecordDto>,
    /// Pass as `before` for the next page; absent on the last one.
    pub next: Option<String>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PolicyDecisionsQuery {
    /// At most this many (default and cap 200).
    pub limit: Option<usize>,
    /// The `next` of the previous page.
    pub before: Option<String>,
    /// Only decisions at this checkpoint: `run.create`, `step.admit` or
    /// `gate.resolve`.
    pub checkpoint: Option<String>,
    /// Only decisions with a result for this Policy, matched or not.
    pub policy_id: Option<String>,
    /// Only decisions made at or after this time, in unix milliseconds.
    pub since: Option<i64>,
}

#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct PolicyDecisionCountsQuery {
    /// Count decisions made at or after this time, in unix milliseconds.
    pub since: i64,
}

/// `GET …/policy-decisions/counts`.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyDecisionCountsDto {
    pub since: i64,
    /// One per Policy whose `match` selected at least one decision since
    /// then, by id.
    pub policies: Vec<PolicyCountsDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyCountsDto {
    pub policy_id: String,
    /// Decisions its `match` selected.
    pub matched: u64,
    /// It denied, or a rule failed while it was enforced (which denies).
    pub denied: u64,
    /// In audit mode it would have denied, or a rule failed.
    pub would_deny: u64,
}

/// `POST /v1/orgs/{org}/policy-test`. Name at most one of `policy` and
/// `policy_id` (neither: the Project's effective Policies), and exactly one
/// of `input`, `decision_id` and `pipeline`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyTestRequest {
    /// A draft Policy, compiled at the org level. Needs Administer on the
    /// org; stored Policies need Read on the input's Project (an org Policy
    /// by id, Read on the org).
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// A stored Policy of this org (either level).
    #[serde(default)]
    pub policy_id: Option<String>,
    /// A checkpoint input, as a PolicyDecision records it.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub input: Option<Value>,
    /// The checkpoint of `input`: `run.create`, `step.admit` or
    /// `gate.resolve`. Default: the checkpoint of `policy` or `policy_id`,
    /// else `run.create`. A recorded decision is at its own checkpoint, and
    /// a `pipeline` builds a `run.create` input.
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// A recorded decision of this org, whose input is evaluated again.
    #[serde(default)]
    pub decision_id: Option<String>,
    /// A Pipeline to compile here and build the input from.
    #[serde(default)]
    pub pipeline: Option<PolicyTestPipeline>,
}

/// The Pipeline form of the policy test: what `scarab validate --server`
/// sends.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyTestPipeline {
    /// The Pipeline file's YAML.
    pub yaml: String,
    /// The Pipeline file's repository path; the Pipeline's name when it
    /// declares none. Default `.scarab/ci.yaml`.
    #[serde(default)]
    pub path: Option<String>,
    /// Every `file:` library the Pipeline invokes, transitively: repository
    /// path (`.scarab/lib/deploy.yaml`) to source.
    #[serde(default)]
    pub libs: BTreeMap<String, String>,
    /// The Project the Run would be created in.
    pub project: String,
    pub trigger: PolicyTestTrigger,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyTestTrigger {
    /// `push`, `pull_request`, `tag`, `release`, `comment`, `cron`,
    /// `manual`, `api` or `upstream`.
    pub kind: String,
    /// The symbolic ref, as admission sees it: `refs/heads/main` for a push,
    /// a dispatch or a cron fire (the default branch), `refs/pull/<n>/head`
    /// for a pull request, `refs/tags/<tag>` for a tag or release. Required
    /// for those kinds; `comment` has none, and for `upstream` it is the
    /// upstream Run's ref, if any.
    #[serde(default, rename = "ref")]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
    /// The forge account that caused the event. Default: the caller for
    /// `manual` and `api` (as a dispatch is), none otherwise.
    #[serde(default)]
    pub actor: Option<String>,
    /// The forge's immutable id of that account (a webhook's `sender.id`),
    /// which admission resolves to the linked Principal; webhook
    /// kinds only. Default none: the Run has no `principal`.
    #[serde(default)]
    pub actor_id: Option<String>,
    /// A pull request from a fork; `pull_request` only. Default false.
    #[serde(default)]
    pub fork: bool,
    /// The dispatch reason; `manual` and `api` only. Default none.
    #[serde(default)]
    pub reason: Option<String>,
}

/// What `policy-test` answers. Nothing is recorded.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyTestResponse {
    /// The PolicyDecision, as admission would record it (see
    /// [`PolicyDecisionRecordDto::decision`]). A draft Policy has
    /// `policy_id` "" and `version` 0.
    #[schema(value_type = Object)]
    pub decision: PolicyDecision,
    /// Per evaluated Policy, what each rule reads.
    pub policies: Vec<PolicyReadsDto>,
    /// For a `pipeline`: what the server compiled. Absent for the other
    /// input forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PolicyTestCompiledDto>,
    /// For a `pipeline`: why Run creation would refuse the Run before it
    /// consults Policies (a yanked library version, a forge credential, the
    /// build sandbox). The decision is then a deny whose first message is
    /// this; its results are still each Policy's. Absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

/// The Pipeline the policy test compiled, as the Run would store it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyTestCompiledDto {
    /// The Run's Steps: every `file:` and `lib:` library inlined, and the
    /// gate the Environment would add.
    pub steps: usize,
    pub ir_version: u32,
    /// Each installed library the Run's Steps come from, by the name `lib:`
    /// invokes it by, transitively.
    pub libraries: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyReadsDto {
    pub policy_id: String,
    pub version: u64,
    pub name: String,
    /// Empty when the stored Policy no longer compiles.
    pub rules: Vec<RuleReadsDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RuleReadsDto {
    /// The rule's index in `rules`; 0 for a typed setting.
    pub index: usize,
    /// `cel` or `typed`.
    pub predicate: String,
    /// The input fields a CEL rule reads (`trigger.ref`, `steps`); empty for
    /// a typed setting, which reads Step and gate origins.
    pub reads: Vec<String>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The longest `reason` a Policy change records, in bytes.
pub const MAX_REASON_BYTES: usize = 2_000;
/// The most live Policies one scope (an org, or one Project) may hold. Each
/// is compiled again at every Run admission it applies to.
pub const MAX_POLICIES_PER_SCOPE: usize = 256;

/// A change's `reason`, refused over [`MAX_REASON_BYTES`].
fn reason_of(reason: Option<String>) -> Result<String, ApiError> {
    let reason = reason.unwrap_or_default();
    if reason.len() > MAX_REASON_BYTES {
        return Err(ApiError::BadRequest(format!(
            "`reason` is at most {MAX_REASON_BYTES} bytes; this one is {}",
            reason.len()
        )));
    }
    Ok(reason)
}

fn store(st: &AppState) -> Result<&dyn PolicyStore, ApiError> {
    st.policies.as_deref().ok_or(ApiError::NotFound)
}

fn store_api_error(e: PolicyStoreError) -> ApiError {
    match e {
        PolicyStoreError::NotFound => ApiError::NotFound,
        PolicyStoreError::Conflict => ApiError::Conflict(
            "the policy changed since it was read; read it again and retry".into(),
        ),
        e @ PolicyStoreError::NameTaken(_) => ApiError::Conflict(e.to_string()),
        PolicyStoreError::Invalid(m) => ApiError::BadRequest(m),
        e @ (PolicyStoreError::Store(_) | PolicyStoreError::DeliveryClaimed) => {
            ApiError::Db(DbError::Other(e.to_string()))
        }
    }
}

fn org_scope(org: &str) -> PolicyScope {
    PolicyScope::Org {
        org: org.to_string(),
    }
}

fn project_scope(org: &str, project: &str) -> PolicyScope {
    PolicyScope::Project {
        org: org.to_string(),
        project: project.to_string(),
    }
}

/// The RBAC scope a Policy at `scope` is read and written at.
fn rbac_scope_of(scope: &PolicyScope) -> scarab_identity::Scope {
    rbac_scope(scope.org(), scope.project())
}

/// Runs CEL checking or evaluation off the async workers: both run on the
/// engine's own large-stack thread, and this keeps that join from blocking
/// a worker.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(format!("policy evaluation: {e}"))))
}

fn diagnostics_text(ds: &[scarab_policy::check::Diagnostic]) -> String {
    let lines: Vec<String> = ds.iter().map(|d| format!("- {d}")).collect();
    format!("the Policy does not compile:\n{}", lines.join("\n"))
}

/// Parses an authored Policy and compiles it for `level`, every finding in
/// the 400.
async fn compiled_body(raw: Value, level: Level) -> Result<Policy, ApiError> {
    let policy =
        Policy::from_json(raw).map_err(|e| ApiError::BadRequest(format!("invalid Policy: {e}")))?;
    let checked = policy.clone();
    blocking(move || compile(&checked, level))
        .await?
        .map_err(|ds| ApiError::BadRequest(diagnostics_text(&ds)))?;
    Ok(policy)
}

/// The Policy `id` at exactly `scope`; 404 for another scope's.
async fn stored_at(
    store: &dyn PolicyStore,
    scope: &PolicyScope,
    id: &str,
) -> Result<StoredPolicy, ApiError> {
    let p = store
        .get(id)
        .await
        .map_err(store_api_error)?
        .ok_or(ApiError::NotFound)?;
    if &p.scope != scope {
        return Err(ApiError::NotFound);
    }
    Ok(p)
}

/// The live Policy a write changes, at the version the caller judged it
/// against.
async fn live_at_version(
    store: &dyn PolicyStore,
    scope: &PolicyScope,
    id: &str,
    expected_version: u64,
) -> Result<StoredPolicy, ApiError> {
    let p = stored_at(store, scope, id).await?;
    if p.deleted {
        return Err(ApiError::NotFound);
    }
    if p.version != expected_version {
        return Err(ApiError::Conflict(format!(
            "the policy is at version {}, not {expected_version}; read it again and retry",
            p.version
        )));
    }
    Ok(p)
}

/// What an edit of `stored` into `new` loosens (ADR-0075 §10). A Policy in
/// `audit` mode enforces nothing, so no edit of it loosens, moving it to
/// `enforce` included. An enforced Policy: any change counts (fail closed).
fn update_loosenings(stored: &StoredPolicy, new: &Policy) -> Result<&'static str, Vec<String>> {
    if stored.body.mode == Mode::Audit {
        return Ok("the stored Policy is in audit mode and enforces nothing");
    }
    if &stored.body == new {
        return Ok("the save changes nothing");
    }
    let mut out = Vec::new();
    if new.mode == Mode::Audit {
        out.push(format!(
            "moves the enforced policy `{}` to audit mode",
            stored.name
        ));
    }
    let same_but_mode = Policy {
        mode: stored.body.mode,
        ..new.clone()
    };
    if same_but_mode != stored.body {
        out.push(format!(
            "edits the enforced policy `{}`; an edit is not known to tighten, so it counts \
             as loosening",
            stored.name
        ));
    }
    Err(out)
}

async fn judge(
    st: &AppState,
    guard: &GuardCtx,
    judged: Result<&'static str, Vec<String>>,
) -> Result<(), ApiError> {
    match judged {
        Ok(why) => {
            guard.exempt(why);
            Ok(())
        }
        Err(loosenings) => guard.require(st, loosenings).await,
    }
}

// ---------------------------------------------------------------------------
// Shared handler bodies (org and Project)
// ---------------------------------------------------------------------------

async fn list_at(
    st: &AppState,
    headers: &HeaderMap,
    scope: PolicyScope,
) -> Result<Json<Vec<PolicyDto>>, ApiError> {
    authorize_scoped(st, headers, Action::Read, Some(&rbac_scope_of(&scope))).await?;
    let list = store(st)?.list(&scope).await.map_err(store_api_error)?;
    Ok(Json(list.into_iter().map(Into::into).collect()))
}

async fn create_at(
    st: &AppState,
    headers: &HeaderMap,
    scope: PolicyScope,
    body: CreatePolicyRequest,
) -> Result<(StatusCode, Json<PolicyDto>), ApiError> {
    let principal = authorize_scoped(
        st,
        headers,
        Action::Administer,
        Some(&rbac_scope_of(&scope)),
    )
    .await?;
    let store = store(st)?;
    let reason = reason_of(body.reason)?;
    let policy = compiled_body(body.policy, scope.level()).await?;
    // A soft cap: two creates racing at the limit can both pass.
    let live = store.list(&scope).await.map_err(store_api_error)?.len();
    if live >= MAX_POLICIES_PER_SCOPE {
        return Err(ApiError::Conflict(format!(
            "this scope already has {live} Policies, the most it may hold \
             ({MAX_POLICIES_PER_SCOPE}); delete one first"
        )));
    }
    crate::base::orgs::note_org(st, scope.org()).await?;
    let now = st.clock.now().await.0;
    let stored = store
        .create(&NewPolicy {
            id: uuid::Uuid::now_v7().to_string(),
            scope,
            body: policy,
            author: principal.subject,
            reason,
            at: now,
        })
        .await
        .map_err(store_api_error)?;
    Ok((StatusCode::CREATED, Json(stored.into())))
}

async fn get_at(
    st: &AppState,
    headers: &HeaderMap,
    scope: PolicyScope,
    id: &str,
) -> Result<Json<PolicyDto>, ApiError> {
    authorize_scoped(st, headers, Action::Read, Some(&rbac_scope_of(&scope))).await?;
    Ok(Json(stored_at(store(st)?, &scope, id).await?.into()))
}

async fn versions_at(
    st: &AppState,
    headers: &HeaderMap,
    scope: PolicyScope,
    id: &str,
) -> Result<Json<Vec<PolicyVersionDto>>, ApiError> {
    authorize_scoped(st, headers, Action::Read, Some(&rbac_scope_of(&scope))).await?;
    let store = store(st)?;
    stored_at(store, &scope, id).await?;
    let versions = store.versions(id).await.map_err(store_api_error)?;
    let dtos: Vec<PolicyVersionDto> = versions.into_iter().map(Into::into).collect();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dtos).await,
    ))
}

impl crate::base::people::ShowsPeople for PolicyVersionDto {
    fn refs(&self) -> Vec<&str> {
        vec![&self.author]
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_one(&mut self.author);
    }
}

async fn update_at(
    st: &AppState,
    guard: &GuardCtx,
    headers: &HeaderMap,
    scope: PolicyScope,
    id: &str,
    body: UpdatePolicyRequest,
) -> Result<Json<PolicyDto>, ApiError> {
    let principal = authorize_scoped(
        st,
        headers,
        Action::Administer,
        Some(&rbac_scope_of(&scope)),
    )
    .await?;
    let store = store(st)?;
    let reason = reason_of(body.reason)?;
    let stored = live_at_version(store, &scope, id, body.expected_version).await?;
    let policy = compiled_body(body.policy, scope.level()).await?;
    judge(st, guard, update_loosenings(&stored, &policy)).await?;
    let now = st.clock.now().await.0;
    let saved = store
        .update(
            id,
            stored.version,
            &policy,
            &PolicyChange {
                author: principal.subject,
                reason,
                step_up_ref: guard.confirmation_id(),
                at: now,
            },
        )
        .await
        .map_err(store_api_error)?;
    Ok(Json(saved.into()))
}

async fn delete_at(
    st: &AppState,
    guard: &GuardCtx,
    headers: &HeaderMap,
    scope: PolicyScope,
    id: &str,
    q: DeletePolicyQuery,
) -> Result<Json<PolicyDto>, ApiError> {
    let principal = authorize_scoped(
        st,
        headers,
        Action::Administer,
        Some(&rbac_scope_of(&scope)),
    )
    .await?;
    let store = store(st)?;
    let reason = reason_of(q.reason)?;
    let stored = live_at_version(store, &scope, id, q.expected_version).await?;
    // ADR-0075 §10: deleting an enforced Policy loosens; an audit-mode one
    // enforces nothing.
    let judged = if stored.body.mode == Mode::Audit {
        Ok("the stored Policy is in audit mode and enforces nothing")
    } else {
        Err(vec![format!(
            "deletes the enforced policy `{}`",
            stored.name
        )])
    };
    judge(st, guard, judged).await?;
    let now = st.clock.now().await.0;
    let deleted = store
        .delete(
            id,
            stored.version,
            &PolicyChange {
                author: principal.subject,
                reason,
                step_up_ref: guard.confirmation_id(),
                at: now,
            },
        )
        .await
        .map_err(store_api_error)?;
    Ok(Json(deleted.into()))
}

// ---------------------------------------------------------------------------
// Org Policies
// ---------------------------------------------------------------------------

/// The org's own Policies (not its Projects' typed settings), by name.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/policies",
    params(("org" = String, Path, description = "org")),
    summary = "List the org's Policies",
    responses(
        (status = 200, body = [PolicyDto]),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "policies not configured")
    )
)]
pub(crate) async fn list_org_policies(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<PolicyDto>>, ApiError> {
    list_at(&st, &headers, org_scope(&org)).await
}

/// Add an org Policy: CEL rules or a typed setting, compiled before it is
/// saved. Adding a Policy tightens, so it never needs a step-up (§10).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policies",
    params(("org" = String, Path, description = "org")),
    request_body = CreatePolicyRequest,
    summary = "Add an org Policy",
    responses(
        (status = 201, body = PolicyDto),
        (status = 400, description = "not a Policy, or it does not compile (its checkpoint is not yet consulted, a CEL error, an effect the checkpoint does not allow), or `reason` is over 2,000 bytes"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "policies not configured"),
        (status = 409, description = "a live Policy here has that name, or the scope holds its 256 Policies")
    )
)]
pub(crate) async fn create_org_policy(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<CreatePolicyRequest>,
) -> Result<(StatusCode, Json<PolicyDto>), ApiError> {
    create_at(&st, &headers, org_scope(&org), body).await
}

/// One org Policy, deleted or not.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/policies/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "policy id")
    ),
    summary = "Read an org Policy",
    responses(
        (status = 200, body = PolicyDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Policy in this org, or not configured")
    )
)]
pub(crate) async fn get_org_policy(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<PolicyDto>, ApiError> {
    get_at(&st, &headers, org_scope(&org), &id).await
}

/// Replace an org Policy. A step-up is needed unless the stored version is
/// in `audit` mode (or the save changes nothing): any edit of an enforced
/// Policy counts as loosening (§10).
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/policies/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "policy id")
    ),
    request_body = UpdatePolicyRequest,
    summary = "Replace an org Policy",
    responses(
        (status = 200, body = PolicyDto),
        (status = 400, description = "not a Policy, or it does not compile, or `reason` is over 2,000 bytes"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such live Policy in this org, or not configured"),
        (status = 409, description = "`expected_version` is not the stored version, or the name is taken")
    )
)]
pub(crate) async fn update_org_policy(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    Json(body): Json<UpdatePolicyRequest>,
) -> Result<Json<PolicyDto>, ApiError> {
    update_at(&st, &guard, &headers, org_scope(&org), &id, body).await
}

/// Delete an org Policy (its history stays). A step-up is needed unless the
/// stored version is in `audit` mode (§10).
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/policies/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "policy id"),
        DeletePolicyQuery
    ),
    summary = "Delete an org Policy",
    responses(
        (status = 200, body = PolicyDto),
        (status = 400, description = "`reason` is over 2,000 bytes"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such live Policy in this org, or not configured"),
        (status = 409, description = "`expected_version` is not the stored version")
    )
)]
pub(crate) async fn delete_org_policy(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    Query(q): Query<DeletePolicyQuery>,
) -> Result<Json<PolicyDto>, ApiError> {
    delete_at(&st, &guard, &headers, org_scope(&org), &id, q).await
}

/// Every version of an org Policy, oldest first.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/policies/{id}/versions",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "policy id")
    ),
    summary = "An org Policy's version history",
    responses(
        (status = 200, body = [PolicyVersionDto]),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Policy in this org, or not configured")
    )
)]
pub(crate) async fn list_org_policy_versions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<Vec<PolicyVersionDto>>, ApiError> {
    versions_at(&st, &headers, org_scope(&org), &id).await
}

// ---------------------------------------------------------------------------
// Project typed settings
// ---------------------------------------------------------------------------

/// A Project's typed settings, by name.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/projects/{project}/policies",
    params(
        ("org" = String, Path, description = "org"),
        ("project" = String, Path, description = "project")
    ),
    summary = "List a Project's typed settings",
    responses(
        (status = 200, body = [PolicyDto]),
        (status = 403, description = "no Read on the Project"),
        (status = 404, description = "policies not configured")
    )
)]
pub(crate) async fn list_project_policies(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, project)): Path<(String, String)>,
) -> Result<Json<Vec<PolicyDto>>, ApiError> {
    list_at(&st, &headers, project_scope(&org, &project)).await
}

/// Add a Project typed setting. Project admins write typed settings only:
/// a `rules` body is a 400 (ADR-0075 §7). Adding one tightens (§10).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/projects/{project}/policies",
    params(
        ("org" = String, Path, description = "org"),
        ("project" = String, Path, description = "project")
    ),
    request_body = CreatePolicyRequest,
    summary = "Add a Project typed setting",
    responses(
        (status = 201, body = PolicyDto),
        (status = 400, description = "not a typed setting, or it does not compile, or `reason` is over 2,000 bytes"),
        (status = 403, description = "not a Project admin"),
        (status = 404, description = "policies not configured"),
        (status = 409, description = "a live Policy here has that name, or the scope holds its 256 Policies")
    )
)]
pub(crate) async fn create_project_policy(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, project)): Path<(String, String)>,
    Json(body): Json<CreatePolicyRequest>,
) -> Result<(StatusCode, Json<PolicyDto>), ApiError> {
    create_at(&st, &headers, project_scope(&org, &project), body).await
}

/// One Project typed setting, deleted or not.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/projects/{project}/policies/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("project" = String, Path, description = "project"),
        ("id" = String, Path, description = "policy id")
    ),
    summary = "Read a Project typed setting",
    responses(
        (status = 200, body = PolicyDto),
        (status = 403, description = "no Read on the Project"),
        (status = 404, description = "no such Policy in this Project, or not configured")
    )
)]
pub(crate) async fn get_project_policy(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, project, id)): Path<(String, String, String)>,
) -> Result<Json<PolicyDto>, ApiError> {
    get_at(&st, &headers, project_scope(&org, &project), &id).await
}

/// Replace a Project typed setting; step-up as for an org Policy (§10).
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/projects/{project}/policies/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("project" = String, Path, description = "project"),
        ("id" = String, Path, description = "policy id")
    ),
    request_body = UpdatePolicyRequest,
    summary = "Replace a Project typed setting",
    responses(
        (status = 200, body = PolicyDto),
        (status = 400, description = "not a typed setting, or it does not compile, or `reason` is over 2,000 bytes"),
        (status = 403, description = "not a Project admin"),
        (status = 404, description = "no such live Policy in this Project, or not configured"),
        (status = 409, description = "`expected_version` is not the stored version, or the name is taken")
    )
)]
pub(crate) async fn update_project_policy(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, project, id)): Path<(String, String, String)>,
    Json(body): Json<UpdatePolicyRequest>,
) -> Result<Json<PolicyDto>, ApiError> {
    update_at(
        &st,
        &guard,
        &headers,
        project_scope(&org, &project),
        &id,
        body,
    )
    .await
}

/// Delete a Project typed setting; step-up as for an org Policy (§10).
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/projects/{project}/policies/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("project" = String, Path, description = "project"),
        ("id" = String, Path, description = "policy id"),
        DeletePolicyQuery
    ),
    summary = "Delete a Project typed setting",
    responses(
        (status = 200, body = PolicyDto),
        (status = 400, description = "`reason` is over 2,000 bytes"),
        (status = 403, description = "not a Project admin"),
        (status = 404, description = "no such live Policy in this Project, or not configured"),
        (status = 409, description = "`expected_version` is not the stored version")
    )
)]
pub(crate) async fn delete_project_policy(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, project, id)): Path<(String, String, String)>,
    Query(q): Query<DeletePolicyQuery>,
) -> Result<Json<PolicyDto>, ApiError> {
    delete_at(&st, &guard, &headers, project_scope(&org, &project), &id, q).await
}

/// Every version of a Project typed setting, oldest first.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/projects/{project}/policies/{id}/versions",
    params(
        ("org" = String, Path, description = "org"),
        ("project" = String, Path, description = "project"),
        ("id" = String, Path, description = "policy id")
    ),
    summary = "A Project typed setting's version history",
    responses(
        (status = 200, body = [PolicyVersionDto]),
        (status = 403, description = "no Read on the Project"),
        (status = 404, description = "no such Policy in this Project, or not configured")
    )
)]
pub(crate) async fn list_project_policy_versions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, project, id)): Path<(String, String, String)>,
) -> Result<Json<Vec<PolicyVersionDto>>, ApiError> {
    versions_at(&st, &headers, project_scope(&org, &project), &id).await
}

// ---------------------------------------------------------------------------
// Decision logs
// ---------------------------------------------------------------------------

fn cursor_text(d: &DecisionRecord) -> String {
    format!("{}:{}", d.at, d.id)
}

fn parse_cursor(s: &str) -> Result<DecisionCursor, ApiError> {
    let bad = || ApiError::BadRequest(format!("`before` is not a page cursor: {s:?}"));
    let (at, id) = s.split_once(':').ok_or_else(bad)?;
    Ok(DecisionCursor {
        at: at.parse().map_err(|_| bad())?,
        id: id.to_string(),
    })
}

/// The org's decision log, newest first: every consultation, the
/// `run.create` decisions that refused a Run included (ADR-0075 §9).
/// `checkpoint`, `policy_id` and `since` narrow it; a page then holds up to
/// `limit` of the decisions they select.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/policy-decisions",
    params(("org" = String, Path, description = "org"), PolicyDecisionsQuery),
    summary = "The org's PolicyDecision log",
    responses(
        (status = 200, body = PolicyDecisionPageDto),
        (status = 400, description = "`before` is not a cursor, or `checkpoint` is not a checkpoint"),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "policies not configured")
    )
)]
pub(crate) async fn list_org_policy_decisions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<PolicyDecisionsQuery>,
) -> Result<Json<PolicyDecisionPageDto>, ApiError> {
    authorize_scoped(&st, &headers, Action::Read, Some(&rbac_scope(&org, None))).await?;
    let store = store(&st)?;
    let before = q.before.as_deref().map(parse_cursor).transpose()?;
    let limit = scarab_policy::store::decision_page_limit(q.limit.unwrap_or(0));
    let filter = DecisionFilter {
        checkpoint: q.checkpoint.as_deref().map(checkpoint_named).transpose()?,
        policy_id: q.policy_id,
        since: q.since,
    };
    let page = if filter == DecisionFilter::default() {
        store.org_decisions(&org, limit, before.as_ref()).await
    } else {
        store
            .filtered_org_decisions(&org, limit, before.as_ref(), &filter)
            .await
    }
    .map_err(store_api_error)?;
    let next = (page.len() == limit)
        .then(|| page.last().map(cursor_text))
        .flatten();
    Ok(Json(PolicyDecisionPageDto {
        decisions: page.into_iter().map(Into::into).collect(),
        next,
    }))
}

/// A Run's PolicyDecisions, oldest first. Read on the Run's Project.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/policy-decisions",
    params(("id" = String, Path, description = "run id")),
    summary = "A Run's PolicyDecisions",
    responses(
        (status = 200, body = [PolicyDecisionRecordDto]),
        (status = 403, description = "no Read on the Run's Project"),
        (status = 404, description = "no such run")
    )
)]
pub(crate) async fn list_run_policy_decisions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<PolicyDecisionRecordDto>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(&st, &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    // No store wired: no Policy was consulted, so the Run has none.
    let Some(store) = st.policies.as_deref() else {
        return Ok(Json(Vec::new()));
    };
    let decisions = store
        .decisions_for_run(&run.0)
        .await
        .map_err(store_api_error)?;
    Ok(Json(decisions.into_iter().map(Into::into).collect()))
}

// ---------------------------------------------------------------------------
// The policy test API
// ---------------------------------------------------------------------------

/// What an input's `match` is evaluated against, read from the input
/// itself, so a supplied or recorded input is matched as the checkpoint
/// matched it: the Project, the Environment (`pipeline.environment` at
/// `run.create`, `run.environment` at the other two), and at `run.create`
/// the trigger kind. `match.trigger_kinds` is refused outside `run.create`,
/// so the kind given there is never read, as at the checkpoints themselves.
fn match_context(checkpoint: Checkpoint, input: &Value) -> Result<MatchContext, String> {
    let bad = |what: &str| format!("the input has no {what}");
    let project = input
        .pointer("/project/name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("`project.name`"))?
        .to_string();
    let (env_at, env_name) = match checkpoint {
        Checkpoint::RunCreate => ("/pipeline/environment", "string `pipeline.environment`"),
        Checkpoint::StepAdmit | Checkpoint::GateResolve => {
            ("/run/environment", "string `run.environment`")
        }
    };
    let environment = match input.pointer(env_at) {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) => Some(e.clone()),
        Some(_) => return Err(bad(env_name)),
    };
    let trigger_kind: TriggerKind = match checkpoint {
        Checkpoint::RunCreate => input
            .pointer("/trigger/kind")
            .cloned()
            .and_then(|k| serde_json::from_value(k).ok())
            .ok_or_else(|| bad("valid `trigger.kind`"))?,
        Checkpoint::StepAdmit | Checkpoint::GateResolve => TriggerKind::Manual,
    };
    Ok(MatchContext {
        project,
        environment,
        trigger_kind,
    })
}

fn match_context_of(checkpoint: Checkpoint, input: &Value) -> Result<MatchContext, ApiError> {
    match_context(checkpoint, input).map_err(ApiError::BadRequest)
}

/// A checkpoint named in a request.
fn checkpoint_named(name: &str) -> Result<Checkpoint, ApiError> {
    Checkpoint::parse(name).ok_or_else(|| {
        ApiError::BadRequest(format!(
            "`{name}` is not a checkpoint: name `run.create`, `step.admit` or `gate.resolve`"
        ))
    })
}

/// The forge event admission would see for the Pipeline form's trigger.
/// The launch parameters Run creation would render a test Run's images
/// with: none for a webhook Run (Run creation passes none), the declared
/// inputs' defaults for a manual, api or cron Run (a dispatch or a schedule
/// resolves them; the policy test supplies no values). An input with no
/// default is left out, so an image that needs it renders as Run creation
/// would render it with no value.
fn test_params(
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
) -> BTreeMap<String, Value> {
    use scarab_forge::Event;
    if !matches!(
        event,
        Event::Manual { .. } | Event::Api { .. } | Event::Cron { .. }
    ) {
        return BTreeMap::new();
    }
    ir.interface
        .inputs
        .iter()
        .filter_map(|input| {
            let one = scarab_pipeline::Interface {
                inputs: vec![input.clone()],
                ..Default::default()
            };
            scarab_pipeline::params::resolve_params(&one, &BTreeMap::new())
                .ok()
                .and_then(|mut resolved| resolved.remove(&input.name))
                .map(|v| (input.name.clone(), v))
        })
        .collect()
}

fn test_event(
    t: PolicyTestTrigger,
    repo: scarab_forge::RepoRef,
    caller: &str,
) -> Result<scarab_forge::Event, ApiError> {
    use scarab_forge::Event;
    let kind: TriggerKind = serde_json::from_value(Value::String(t.kind.clone()))
        .map_err(|_| ApiError::BadRequest(format!("`{}` is not a trigger kind", t.kind)))?;
    let bad = |m: String| ApiError::BadRequest(m);
    let dispatched = matches!(kind, TriggerKind::Manual | TriggerKind::Api);
    if t.fork && kind != TriggerKind::PullRequest {
        return Err(bad(
            "only a pull_request trigger can come from a fork".into()
        ));
    }
    if t.reason.is_some() && !dispatched {
        return Err(bad("only a manual or api trigger carries a reason".into()));
    }
    if t.actor_id.is_some() && dispatched {
        return Err(bad(
            "a manual or api trigger's actor is a Principal; `actor_id` is for webhook kinds"
                .into(),
        ));
    }
    let actor_id = t.actor_id.clone().unwrap_or_default();
    let needs_ref = || {
        t.r#ref
            .clone()
            .ok_or_else(|| bad(format!("a {} trigger needs `ref`", t.kind)))
    };
    let tag_of = || {
        let r = needs_ref()?;
        r.strip_prefix("refs/tags/")
            .filter(|tag| !tag.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                bad(format!(
                    "a {} trigger's ref is refs/tags/<tag>, not {r}",
                    t.kind
                ))
            })
    };
    let sha = t.sha.clone().unwrap_or_default();
    let actor = match (&t.actor, dispatched) {
        (Some(a), _) => a.clone(),
        (None, true) => caller.to_string(),
        (None, false) => String::new(),
    };
    Ok(match kind {
        TriggerKind::Push => Event::Push {
            actor,
            actor_id: actor_id.clone(),
            repo,
            r#ref: needs_ref()?,
            after: sha,
            message: String::new(),
            before: String::new(),
            changed_paths: Default::default(),
        },
        TriggerKind::PullRequest => {
            let r = needs_ref()?;
            let number = r
                .strip_prefix("refs/pull/")
                .and_then(|rest| rest.strip_suffix("/head"))
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| {
                    bad(format!(
                        "a pull_request trigger's ref is refs/pull/<n>/head, as admission sees \
                         it, not {r}"
                    ))
                })?;
            Event::PullRequest {
                actor,
                actor_id: actor_id.clone(),
                repo,
                number,
                head: sha,
                title: String::new(),
                base: String::new(),
                head_branch: String::new(),
                fork: t.fork,
            }
        }
        TriggerKind::Tag => Event::Tag {
            actor,
            actor_id: actor_id.clone(),
            repo,
            tag: tag_of()?,
        },
        TriggerKind::Release => Event::Release {
            actor,
            actor_id: actor_id.clone(),
            repo,
            tag: tag_of()?,
        },
        TriggerKind::Manual => Event::Manual {
            actor,
            repo,
            r#ref: needs_ref()?,
            sha,
            fork: false,
            reason: t.reason,
            via: None,
        },
        TriggerKind::Api => Event::Api {
            actor,
            repo,
            r#ref: needs_ref()?,
            sha,
            fork: false,
            reason: t.reason,
            via: None,
        },
        TriggerKind::Cron => Event::Cron {
            repo,
            r#ref: needs_ref()?,
            sha,
            schedule: String::new(),
        },
        TriggerKind::Comment if t.r#ref.is_some() => {
            return Err(bad(format!("a {} trigger has no ref", t.kind)))
        }
        TriggerKind::Comment => Event::Comment {
            actor,
            actor_id: actor_id.clone(),
            repo,
            issue: 0,
            body: String::new(),
            pull_request: false,
        },
        TriggerKind::Upstream => Event::Upstream {
            repo,
            run: String::new(),
            generation: 0,
            pipeline: String::new(),
            status: "succeeded".into(),
            r#ref: t.r#ref.clone().unwrap_or_default(),
            sha,
            actor,
            chain: Vec::new(),
        },
    })
}

/// The Pipeline form's input (an `Err` when it could not be built), what
/// `match` sees, the Pipeline's plugin gates, what was compiled, and the
/// refusal Run creation makes before it consults Policies, if any.
struct PipelineInput {
    input: Result<Value, String>,
    ctx: MatchContext,
    plugin_gates: Vec<run_create::PluginGate>,
    compiled: PolicyTestCompiledDto,
    refusal: Option<String>,
}

/// The input of the Pipeline form: compiled here from the sent sources,
/// then built through the code admission runs (`admission_before_policies`,
/// `run_create_facts`, `run_create_input`), so the input evaluated is the
/// one admission would record for the same event. An Environment refusal
/// admission makes before consulting Policies is a 400. A library or
/// credential refusal (a yanked version, a forge credential, the build
/// sandbox) comes from the same check Run creation runs
/// (`library_admission`), and so does a Step's privilege request or
/// `k8s_overlay` refusal (`step_privilege_refusals`); each is returned to be
/// answered as a deny. An input
/// that cannot be built (a Run over a list or string cap) is an `Err`
/// evaluated as admission evaluates it, with the Pipeline's plugin gates.
async fn pipeline_input(
    st: &AppState,
    org: &str,
    caller: &str,
    p: PolicyTestPipeline,
) -> Result<PipelineInput, ApiError> {
    let repo = scarab_forge::RepoRef {
        owner: org.to_string(),
        name: p.project.clone(),
    };
    let event = test_event(p.trigger, repo.clone(), caller)?;
    // `lib:` resolves against the org's installations, as at admission.
    let installed = crate::launch::admission::installed_libraries(
        st.libraries.as_deref(),
        st.plugins.as_deref(),
        org,
    )
    .await
    .map_err(ApiError::Db)?;
    let libraries = scarab_pipeline::Libraries {
        files: p.libs,
        ..installed
    };
    let (ir, _) = crate::launch::admission::compile_bounded(p.yaml, libraries)
        .await
        .map_err(|e| ApiError::BadRequest(format!("the Pipeline does not compile: {e}")))?;

    let refused = |why: String| {
        ApiError::BadRequest(format!(
            "admission refuses this Run before its Policies are consulted: {why}"
        ))
    };
    let gov = match crate::launch::admission::admission_before_policies(
        st.environment_governance.as_deref(),
        &event,
        &ir,
        &repo,
    )
    .await
    {
        Ok(Ok(gov)) => gov,
        Ok(Err(refusal)) => {
            return Err(refused(
                crate::launch::governance::admission_refusal_message(&refusal, org, &repo.name),
            ))
        }
        Err(crate::launch::origin::TriggerError::ReasonRequired(m)) => return Err(refused(m)),
        Err(crate::launch::origin::TriggerError::Db(e)) => return Err(ApiError::Db(e)),
        Err(e) => return Err(ApiError::Db(DbError::Other(e.to_string()))),
    };
    // As admission does: the gate the Environment adds is part of the Run
    // its Policies see (ADR-0078 §2), and missing-gate mode `refuse` refuses.
    let (ir, _) = crate::launch::admission::environment_approval_ir(&ir, &gov, &[]).map_err(
        |(refusal, _)| {
            refused(crate::launch::governance::admission_refusal_message(
                &refusal, org, &repo.name,
            ))
        },
    )?;
    // The library and credential refusals, as Run creation decides them.
    let refusal = match crate::launch::admission::library_admission(
        st.forge.as_deref(),
        st.admission_ports(),
        &event,
        &repo,
        &ir,
        &gov,
    )
    .await
    {
        Ok(Ok(_)) => None,
        // With no forge port this server cannot ask whether the forge mints
        // tokens, and Run creation always has one: a forge credential is not
        // checked here rather than refused for a reason Run creation would
        // not give (AUD-11).
        Ok(Err(crate::launch::governance::AdmissionRefusal::ForgeToken { messages }))
            if st.forge.is_none() =>
        {
            tracing::info!(
                org,
                project = %repo.name,
                ?messages,
                "policy test: forge credentials not checked, this server has no forge"
            );
            None
        }
        Ok(Err(refusal)) => Some(crate::launch::governance::admission_refusal_message(
            &refusal, org, &repo.name,
        )),
        Err(crate::launch::origin::TriggerError::Db(e)) => return Err(ApiError::Db(e)),
        Err(e) => return Err(ApiError::Db(DbError::Other(e.to_string()))),
    };
    // Then each Step's privilege request, `k8s_overlay` and placement
    // profiles, through the function Run creation admits them with: a Run
    // it would fail for any of them is a deny here too. Images render
    // against the event values and the launch parameters as Run creation
    // renders them: a webhook Run has none; a manual, api or cron Run has
    // its inputs' defaults, the policy test supplying no values of its own
    // (RT-R2-5).
    let refusal = refusal.or_else(|| {
        let facts = crate::exec::forge_token::event_facts(&event, None, &ir).unwrap_or_default();
        let params = test_params(&event, &ir);
        let refused = crate::launch::governance::step_privilege_refusals(
            &ir,
            &gov,
            &params,
            &facts,
            &st.author_overlay,
            st.placement.as_deref(),
        );
        (!refused.is_empty()).then(|| refused.join("; "))
    });
    let compiled = PolicyTestCompiledDto {
        steps: ir.steps.len(),
        ir_version: ir.ir_version,
        libraries: ir
            .steps
            .iter()
            .flat_map(|s| &s.origin)
            .filter(|o| o.kind == scarab_pipeline::OriginKind::Library)
            .map(|o| o.name.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
    };

    let path = p.path.unwrap_or_else(|| ".scarab/ci.yaml".to_string());
    let now = st.clock.now().await.0;
    // The actor's linked Principal, as admission resolves it.
    let linked = st
        .actor_links()
        .principal_of(&event, &repo)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    let (facts, ctx) =
        crate::launch::admission::run_create_facts(&event, linked, &path, &repo, &gov, now, None);
    let plugin_gates = run_create::plugin_gates(&ir);
    let input = match facts {
        Ok(facts) => {
            blocking(move || crate::launch::admission::run_create_input(&ir, facts)).await?
        }
        Err(e) => Err(e),
    };
    Ok(PipelineInput {
        input,
        ctx,
        plugin_gates,
        compiled,
        refusal,
    })
}

/// A supplied or recorded input with a string or a list over its cap is a
/// 400: the evaluator would refuse to bind it, no checkpoint records one,
/// and the plugin default, which reads the gates without binding them, would
/// walk an uncapped list whole.
fn check_input_caps(
    checkpoint: Checkpoint,
    input: &Value,
    schema_version: u32,
) -> Result<(), ApiError> {
    input_over_cap(checkpoint, input, schema_version).map_err(ApiError::BadRequest)
}

fn input_over_cap(
    checkpoint: Checkpoint,
    input: &Value,
    schema_version: u32,
) -> Result<(), String> {
    use scarab_policy::schema::OverCap;
    let Some(schema) = scarab_policy::ir::schema_for(checkpoint, schema_version) else {
        return Ok(());
    };
    scarab_policy::schema::check_caps(&schema, input).map_err(|e| match e {
        OverCap::String(e) => format!(
            "the input's `{}` is {} bytes; a {checkpoint} input string is at most {} bytes",
            e.path, e.len, e.max
        ),
        OverCap::List(e) => format!(
            "the input's `{}` has {} items; a {checkpoint} input holds at most {} there",
            e.path, e.len, e.cap
        ),
    })
}

/// A draft Policy as a stored row, so the evaluator that takes stored
/// Policies takes it too: id `id` ("" for a plain draft), version 0.
fn draft_row(org: &str, id: String, policy: Policy) -> StoredPolicy {
    StoredPolicy {
        id,
        scope: org_scope(org),
        name: policy.name.clone(),
        version: 0,
        content_hash: policy.content_hash(),
        body: policy,
        created_at: 0,
        updated_at: 0,
        deleted: false,
    }
}

/// What each rule of `policies` reads.
fn reads_of(policies: &[StoredPolicy]) -> Vec<PolicyReadsDto> {
    policies
        .iter()
        .map(|p| PolicyReadsDto {
            policy_id: p.id.clone(),
            version: p.version,
            name: p.name.clone(),
            rules: p
                .compile()
                .map(|ir| {
                    ir.rules
                        .iter()
                        .enumerate()
                        .map(|(index, r)| rule_reads(index, r))
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

/// Evaluate Policies without enforcing and without recording (ADR-0075 §9),
/// at any checkpoint. Read on the org evaluates stored Policies: the answer
/// names org Policies and can replay any recorded decision of the org, both
/// of which org Read already shows. Read on a Project evaluates that
/// Project's effective Policies and replays its decisions, which is what a
/// refused Run of the Project shows. A draft `policy` needs Administer on the
/// org, as saving it would: it runs rules the caller wrote, and only an org
/// admin's rules run at admission.
///
/// Policies: `policy` (a draft, compiled at the org level; a 400 when it
/// does not compile), `policy_id` (a stored Policy of this org), or neither
/// (the org's and the input's Project's effective Policies, as the
/// checkpoint consults them). Input: `input` (at `checkpoint`, by default
/// the Policy's, else `run.create`), `decision_id` (its recorded input,
/// checkpoint and schema version), or `pipeline` (a `run.create` input,
/// compiled here with `libs`; no forge read). A Policy at another checkpoint
/// than the input is a 400. A supplied or recorded input with a string or a
/// list over its cap is a 400. The built-in Environment rules a recorded
/// `step.admit` or `gate.resolve` decision holds are not evaluated again.
/// A Pipeline whose Run is over an input cap is answered as admission
/// decides it: each matched Policy is an error, which denies when the Policy
/// is enforced. A Pipeline that Run creation would refuse for a library or
/// credential reason (a yanked version, a forge credential, the build
/// sandbox) is a deny with that reason, from the check Run creation runs;
/// the answer names the reason in `refusal`, and `pipeline` says what was
/// compiled.
///
/// Permissions: Read on the input's Project for its effective Policies
/// (neither `policy` nor `policy_id`, which is what `scarab validate
/// --server` sends) or its own typed setting by id; Read on the org for an
/// org Policy by id; Administer on the org for a draft `policy`, as saving it
/// would need. Org Read covers every Project.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policy-test",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyTestRequest,
    summary = "Evaluate Policies without enforcing or recording",
    responses(
        (status = 200, body = PolicyTestResponse),
        (status = 400, description = "not one input form, a draft that does not compile, a Pipeline that does not compile, a Run admission refuses before its Policies, a Policy at another checkpoint than the input, an input that cannot be matched, or a supplied input with a string or a list over its cap"),
        (status = 403, description = "no Read on the input's Project or the org, an org Policy by id without Read on the org, or a draft `policy` without Administer on the org"),
        (status = 404, description = "no such Policy or decision in this org, or policies not configured")
    )
)]
pub(crate) async fn policy_test(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<PolicyTestRequest>,
) -> Result<Json<PolicyTestResponse>, ApiError> {
    // A draft runs rules the caller wrote: org Administer, as saving one.
    let action = if body.policy.is_some() {
        Action::Administer
    } else {
        Action::Read
    };
    let caller = crate::authenticate(&st, &headers, action).await?;
    let org_allowed =
        caller.may_globally(action) || caller.may(&st, action, &rbac_scope(&org, None)).await?;
    if body.policy.is_some() && !org_allowed {
        return Err(ApiError::Forbidden);
    }
    // Without org Read, Read on the input's Project evaluates that
    // Project's Policies: the decision a refused Run of the Project shows.
    // Checked before the input is compiled or evaluated.
    let project_allowed = |project: String| {
        let (st, caller, org) = (&st, &caller, &org);
        async move {
            let scope = rbac_scope(org, Some(&project));
            if org_allowed || caller.may(st, Action::Read, &scope).await? {
                Ok(())
            } else {
                Err(ApiError::Forbidden)
            }
        }
    };
    let store = store(&st)?;
    if body.policy.is_some() && body.policy_id.is_some() {
        return Err(ApiError::BadRequest(
            "name `policy` or `policy_id`, not both".into(),
        ));
    }
    let forms = [
        body.input.is_some(),
        body.decision_id.is_some(),
        body.pipeline.is_some(),
    ];
    if forms.iter().filter(|f| **f).count() != 1 {
        return Err(ApiError::BadRequest(
            "name exactly one of `input`, `decision_id` and `pipeline`".into(),
        ));
    }

    // A draft is compiled first: its checkpoint is the input's default.
    let draft = match body.policy {
        Some(raw) => Some(compiled_body(raw, Level::Org).await?),
        None => None,
    };
    // A stored Policy by id: read now for its checkpoint, but a missing one
    // is answered only after the input's permissions are, as before.
    let stored: Option<Option<StoredPolicy>> = match &body.policy_id {
        Some(id) => Some(
            store
                .get(id)
                .await
                .map_err(store_api_error)?
                .filter(|p| p.scope.org() == org && !p.deleted),
        ),
        None => None,
    };
    let policy_checkpoint = draft.as_ref().map(|p| p.checkpoint).or(stored
        .as_ref()
        .and_then(Option::as_ref)
        .map(|p| p.body.checkpoint));

    // For a Pipeline: what was compiled, and the refusal Run creation would
    // make before its Policies.
    let mut compiled = None;
    // The input (an `Err` when a Pipeline's could not be built), its
    // checkpoint and schema version, what `match` sees, and the Pipeline's
    // plugin gates.
    let (input, checkpoint, schema_version, ctx, plugin_gates) = if let Some(input) = body.input {
        let checkpoint = match body.checkpoint.as_deref() {
            Some(name) => checkpoint_named(name)?,
            None => policy_checkpoint.unwrap_or(Checkpoint::RunCreate),
        };
        let version =
            scarab_policy::ir::schema_version(checkpoint).expect("every checkpoint has a schema");
        let ctx = match_context_of(checkpoint, &input)?;
        project_allowed(ctx.project.clone()).await?;
        check_input_caps(checkpoint, &input, version)?;
        (Ok(input), checkpoint, version, ctx, None)
    } else if let Some(id) = body.decision_id {
        let record = store
            .decision(&id)
            .await
            .map_err(store_api_error)?
            .filter(|d| d.org == org)
            .ok_or(ApiError::NotFound)?;
        match record.project.clone() {
            Some(project) => project_allowed(project).await?,
            None if org_allowed => {}
            None => return Err(ApiError::Forbidden),
        }
        let checkpoint = record.decision.checkpoint;
        if body
            .checkpoint
            .as_deref()
            .is_some_and(|c| Checkpoint::parse(c) != Some(checkpoint))
        {
            return Err(ApiError::BadRequest(format!(
                "decision `{id}` is at `{checkpoint}`; leave out `checkpoint` or name that one"
            )));
        }
        if record.decision.input.is_null() {
            return Err(ApiError::BadRequest(format!(
                "decision `{id}` recorded no input (its Run did not fit an input list cap)"
            )));
        }
        check_input_caps(
            checkpoint,
            &record.decision.input,
            record.decision.schema_version,
        )?;
        let ctx = match_context_of(checkpoint, &record.decision.input)?;
        let version = record.decision.schema_version;
        (Ok(record.decision.input), checkpoint, version, ctx, None)
    } else {
        let pipeline = body.pipeline.expect("one form is present");
        if body
            .checkpoint
            .as_deref()
            .is_some_and(|c| c != Checkpoint::RunCreate.as_str())
        {
            return Err(ApiError::BadRequest(
                "a `pipeline` builds a run.create input; leave out `checkpoint`".into(),
            ));
        }
        project_allowed(pipeline.project.clone()).await?;
        let p = pipeline_input(&st, &org, caller.principal.handle(), pipeline).await?;
        compiled = Some((p.compiled, p.refusal));
        (
            p.input,
            Checkpoint::RunCreate,
            run_create::SCHEMA_VERSION,
            p.ctx,
            Some(p.plugin_gates),
        )
    };
    if let Some(at) = policy_checkpoint.filter(|c| *c != checkpoint) {
        return Err(ApiError::BadRequest(format!(
            "the policy is at `{at}` and the input at `{checkpoint}`; a Policy is evaluated at \
             its own checkpoint only"
        )));
    }

    // The Policies, as stored rows, so one evaluator serves all three.
    let policies: Vec<StoredPolicy> = if let Some(policy) = draft {
        vec![draft_row(&org, String::new(), policy)]
    } else if let Some(p) = stored {
        let p = p.ok_or(ApiError::NotFound)?;
        let id = p.id.clone();
        // An org Policy is read with org Read, as listing it is.
        if p.scope.project().is_none() && !org_allowed {
            return Err(ApiError::Forbidden);
        }
        // A Project typed setting applies to its own Project's Runs only.
        if let Some(project) = p.scope.project().filter(|p| *p != ctx.project) {
            return Err(ApiError::BadRequest(format!(
                "policy `{id}` is a typed setting of project `{project}`; the input is for \
                 project `{}`",
                ctx.project
            )));
        }
        vec![p]
    } else {
        store
            .effective(&org, Some(&ctx.project), checkpoint)
            .await
            .map_err(store_api_error)?
    };

    let reads_input = policies.clone();
    let decision = blocking(move || {
        evaluate_stored(
            checkpoint,
            schema_version,
            input.as_ref().map_err(String::as_str),
            plugin_gates.as_deref(),
            &ctx,
            &policies,
        )
    })
    .await?;
    let mut decision = decision;
    let reads = blocking(move || reads_of(&reads_input)).await?;
    let (pipeline, refusal) = match compiled {
        Some((compiled, refusal)) => (Some(compiled), refusal),
        None => (None, None),
    };
    // Run creation refuses before it consults Policies: a deny, whatever
    // the Policies answer.
    if let Some(why) = &refusal {
        let mut messages = vec![why.clone()];
        messages.extend(decision.messages().iter().cloned());
        decision.outcome = scarab_policy::decision::DecisionOutcome::Deny { messages };
    }
    Ok(Json(PolicyTestResponse {
        decision,
        policies: reads,
        pipeline,
        refusal,
    }))
}

// ---------------------------------------------------------------------------
// Counts, checking a draft, the checkpoint schemas, and replay
// ---------------------------------------------------------------------------

/// Each Policy's denies and would-denies over the org's decisions since a
/// time: what the Policies page shows as "denied N in 7 days". Counted in
/// the store, so it is not limited to one page of the log.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/policy-decisions/counts",
    params(("org" = String, Path, description = "org"), PolicyDecisionCountsQuery),
    summary = "Each Policy's decision counts since a time",
    responses(
        (status = 200, body = PolicyDecisionCountsDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "policies not configured")
    )
)]
pub(crate) async fn org_policy_decision_counts(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<PolicyDecisionCountsQuery>,
) -> Result<Json<PolicyDecisionCountsDto>, ApiError> {
    authorize_scoped(&st, &headers, Action::Read, Some(&rbac_scope(&org, None))).await?;
    let counts = store(&st)?
        .org_decision_counts(&org, q.since)
        .await
        .map_err(store_api_error)?;
    Ok(Json(PolicyDecisionCountsDto {
        since: q.since,
        policies: counts
            .into_iter()
            .map(|c| PolicyCountsDto {
                policy_id: c.policy_id,
                matched: c.matched,
                denied: c.denied,
                would_deny: c.would_deny,
            })
            .collect(),
    }))
}

/// `POST …/policies/check`: name exactly one of `policy` and `yaml`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyCheckRequest {
    /// The draft Policy, as `POST …/policies` takes it.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// The draft as YAML, such as a `kind: policy` file pasted into the
    /// editor. At most 64 KiB.
    #[serde(default)]
    pub yaml: Option<String>,
}

/// The longest `yaml` a check reads, in bytes.
pub const MAX_POLICY_YAML: usize = 64 * 1024;

/// What checking a draft found. Nothing is saved.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyCheckResponse {
    /// No error: saving this Policy at the org level would compile it.
    pub ok: bool,
    /// The draft as `POST …/policies` takes it: what `yaml` parsed to (with
    /// `kind` dropped), or `policy` itself. Absent when the body is not a
    /// Policy.
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// Errors first, then the `has()` warnings of the rules that compiled.
    pub diagnostics: Vec<PolicyDiagnosticDto>,
    /// Each rule that compiled, with the input fields it reads.
    pub rules: Vec<RuleReadsDto>,
}

/// One finding about a draft.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyDiagnosticDto {
    /// `error` (the Policy cannot be saved) or `warning`.
    pub severity: String,
    /// Where in the Policy: `name`, `match.projects`, `rules[0].when`,
    /// `rules[0].message`. Empty when the body is not a Policy.
    pub at: String,
    /// 1-based line and column in the rule's `when`; 0 for a finding that
    /// is not about CEL.
    pub line: u32,
    pub column: u32,
    /// The sub-expression the finding is about, as the checker renders it.
    pub expr: String,
    pub message: String,
}

fn diagnostic_dto(severity: &str, d: &scarab_policy::check::Diagnostic) -> PolicyDiagnosticDto {
    PolicyDiagnosticDto {
        severity: severity.to_string(),
        at: d.at.clone(),
        line: d.line,
        column: d.column,
        expr: d.expr.clone(),
        message: d.message.clone(),
    }
}

fn rule_reads(index: usize, r: &RuleIr) -> RuleReadsDto {
    match &r.predicate {
        Predicate::Cel(c) => RuleReadsDto {
            index,
            predicate: "cel".into(),
            reads: c.reads.clone(),
        },
        Predicate::Typed(_) => RuleReadsDto {
            index,
            predicate: "typed".into(),
            reads: Vec::new(),
        },
    }
}

/// Compile a draft org Policy and answer every finding, without saving it:
/// the policy editor calls this as the author types. Errors and warnings
/// carry where they are (`rules[0].when`) and, for CEL, the line and column
/// in the rule. A body that is not a Policy is one error. `yaml` takes the
/// draft as YAML (a pasted `kind: policy` file) and answers it as JSON in
/// `policy`, so the editor can load it. Needs Administer
/// on the org, as testing a draft does: the checker runs on what the caller
/// wrote.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policies/check",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyCheckRequest,
    summary = "Check a draft org Policy without saving it",
    responses(
        (status = 200, body = PolicyCheckResponse),
        (status = 400, description = "not exactly one of `policy` and `yaml`, or `yaml` over 64 KiB"),
        (status = 403, description = "not an org admin")
    )
)]
pub(crate) async fn check_org_policy(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<PolicyCheckRequest>,
) -> Result<Json<PolicyCheckResponse>, ApiError> {
    authorize_scoped(
        &st,
        &headers,
        Action::Administer,
        Some(&rbac_scope(&org, None)),
    )
    .await?;
    let not_a_policy = |message: String| {
        Json(PolicyCheckResponse {
            ok: false,
            policy: None,
            diagnostics: vec![PolicyDiagnosticDto {
                severity: "error".into(),
                at: String::new(),
                line: 0,
                column: 0,
                expr: String::new(),
                message,
            }],
            rules: Vec::new(),
        })
    };
    let raw = match (body.policy, body.yaml) {
        (Some(p), None) => p,
        (None, Some(y)) if y.len() > MAX_POLICY_YAML => {
            return Err(ApiError::BadRequest(format!(
                "`yaml` is at most {MAX_POLICY_YAML} bytes; this one is {}",
                y.len()
            )))
        }
        (None, Some(y)) => match serde_yaml::from_str::<Value>(&y) {
            Ok(v) => v,
            Err(e) => return Ok(not_a_policy(format!("the YAML does not parse: {e}"))),
        },
        _ => {
            return Err(ApiError::BadRequest(
                "name exactly one of `policy` and `yaml`".into(),
            ))
        }
    };
    let policy = match Policy::from_json(raw) {
        Ok(p) => p,
        Err(e) => return Ok(not_a_policy(format!("invalid Policy: {e}"))),
    };
    let parsed = serde_json::to_value(&policy).ok();
    let checked = blocking(move || check_policy(&policy, Level::Org)).await?;
    let mut diagnostics: Vec<PolicyDiagnosticDto> = checked
        .errors
        .iter()
        .map(|d| diagnostic_dto("error", d))
        .collect();
    diagnostics.extend(checked.warnings().map(|d| diagnostic_dto("warning", d)));
    Ok(Json(PolicyCheckResponse {
        ok: checked.errors.is_empty(),
        policy: parsed,
        diagnostics,
        rules: checked
            .rules
            .iter()
            .map(|(i, r)| rule_reads(*i, r))
            .collect(),
    }))
}

/// One PolicyCheckpoint as the policy editor needs it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyCheckpointDto {
    /// `run.create`, `step.admit` or `gate.resolve`.
    pub checkpoint: String,
    pub schema_version: u32,
    /// The effects a Policy saved here may use. Only `deny` is evaluated
    /// today, at every checkpoint.
    pub effects: Vec<String>,
    /// The `match` keys a Policy here may set: `projects`,
    /// `except_projects`, `environments`, and `trigger_kinds` at
    /// `run.create` only.
    pub match_keys: Vec<String>,
    /// The values `match.trigger_kinds` takes; empty where it is refused.
    pub trigger_kinds: Vec<String>,
    /// The input schema: `variables` (the CEL variables a rule reads), and
    /// `structs` and `enums` by name. Each field has `name`, `ty` (`{kind,
    /// of}`), `optional`, `max_len` and `doc`.
    #[schema(value_type = Object)]
    pub schema: Schema,
}

/// Each PolicyCheckpoint's input schema, the effects a Policy there may use
/// and its `match` keys: what the policy editor completes field names from.
/// Generated from the Rust types that build each input, so it is the schema
/// the checker uses.
#[utoipa::path(
    get,
    path = "/v1/policy-checkpoints",
    summary = "Each PolicyCheckpoint's input schema",
    responses(
        (status = 200, body = [PolicyCheckpointDto]),
        (status = 401, description = "not signed in")
    )
)]
pub(crate) async fn list_policy_checkpoints(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PolicyCheckpointDto>>, ApiError> {
    crate::authenticate(&st, &headers, Action::Read).await?;
    Ok(Json(
        Checkpoint::ALL
            .into_iter()
            .filter(|c| c.is_consulted())
            .map(checkpoint_dto)
            .collect(),
    ))
}

fn checkpoint_dto(c: Checkpoint) -> PolicyCheckpointDto {
    let version = scarab_policy::ir::schema_version(c).expect("a consulted checkpoint");
    let schema = scarab_policy::ir::schema_for(c, version).expect("its current schema");
    let run_create = c == Checkpoint::RunCreate;
    let mut match_keys = vec!["projects", "except_projects", "environments"];
    if run_create {
        match_keys.push("trigger_kinds");
    }
    PolicyCheckpointDto {
        checkpoint: c.as_str().to_string(),
        schema_version: version,
        // `compile` refuses every other effect, here or not yet built.
        effects: vec!["deny".to_string()],
        match_keys: match_keys.into_iter().map(str::to_string).collect(),
        trigger_kinds: if run_create {
            schema.enum_decl("TriggerKind").variants.clone()
        } else {
            Vec::new()
        },
        schema,
    }
}

/// `POST …/policy-test/replay`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyReplayRequest {
    /// The draft Policy, compiled at the org level.
    #[schema(value_type = Object)]
    pub policy: Value,
    /// The stored org Policy the draft edits: each decision's `before` is
    /// that Policy's part in it. Absent for a new Policy: `before` is
    /// `allow`.
    #[serde(default)]
    pub policy_id: Option<String>,
    /// How many of the newest decisions at the draft's checkpoint to read
    /// (default and cap 200).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// What a draft would change over the recorded decisions. Nothing is
/// enforced or recorded.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyReplayResponse {
    pub checkpoint: String,
    /// Decisions read: the newest at the checkpoint, at most `limit`.
    pub read: usize,
    /// Decisions the draft was evaluated against.
    pub evaluated: usize,
    /// Decisions not evaluated: no recorded input (the Run was over an
    /// input list cap), or an input of a schema version this server does
    /// not evaluate.
    pub skipped: usize,
    /// The decisions whose outcome for this Policy would change, newest
    /// first.
    pub changed: Vec<ReplayChangeDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ReplayChangeDto {
    pub decision_id: String,
    /// The Run the decision is about; absent for a refused `run.create`.
    pub run_id: Option<String>,
    pub project: Option<String>,
    /// The Step and attempt of a `step.admit` decision.
    pub step_id: Option<String>,
    pub attempt: Option<u32>,
    pub at: i64,
    /// `allow`, `deny` or `would_deny`: the stored Policy's part in the
    /// recorded decision, or `allow` when it had none.
    pub before: String,
    /// The same for the draft.
    pub after: String,
    /// The messages of the draft's rules that matched, or why one failed;
    /// empty when `after` is `allow`.
    pub messages: Vec<String>,
}

/// The most decisions one replay reads.
pub const MAX_REPLAY: usize = 200;

/// A Policy's part in a decision: an enforced deny or failed rule denies,
/// an audit-mode one would deny, anything else allows.
fn verdict_of(r: &PolicyResult) -> &'static str {
    match (&r.outcome, r.mode) {
        (PolicyOutcome::Denied { .. }, _) | (PolicyOutcome::Error { .. }, Mode::Enforce) => "deny",
        (PolicyOutcome::WouldDeny { .. }, _) | (PolicyOutcome::Error { .. }, Mode::Audit) => {
            "would_deny"
        }
        _ => "allow",
    }
}

fn messages_of(r: &PolicyResult) -> Vec<String> {
    match &r.outcome {
        PolicyOutcome::Denied { messages } | PolicyOutcome::WouldDeny { messages } => {
            messages.clone()
        }
        PolicyOutcome::Error { message } => vec![message.clone()],
        _ => Vec::new(),
    }
}

/// The draft's part in each recorded decision, against the stored Policy's
/// (`policy_id`): the decisions whose outcome changes, how many were
/// evaluated, and how many had no input to evaluate. Runs on the blocking
/// pool.
fn replay(
    checkpoint: Checkpoint,
    draft: &scarab_policy::ir::PolicyIr,
    policy_id: Option<&str>,
    records: &[DecisionRecord],
) -> (Vec<ReplayChangeDto>, usize, usize) {
    let (mut changed, mut evaluated, mut skipped) = (Vec::new(), 0, 0);
    for record in records {
        let d = &record.decision;
        let input = &d.input;
        let readable = !input.is_null()
            && scarab_policy::ir::schema_for(checkpoint, d.schema_version).is_some()
            && input_over_cap(checkpoint, input, d.schema_version).is_ok();
        let ctx = match match_context(checkpoint, input) {
            Ok(ctx) if readable => ctx,
            _ => {
                skipped += 1;
                continue;
            }
        };
        evaluated += 1;
        let decision = evaluate(
            checkpoint,
            d.schema_version,
            input,
            &ctx,
            std::slice::from_ref(draft),
        );
        let Some(after) = decision.results.first() else {
            continue;
        };
        let before = policy_id
            .and_then(|id| d.results.iter().find(|r| r.policy_id == id))
            .map(verdict_of)
            .unwrap_or("allow");
        if before != verdict_of(after) {
            changed.push(ReplayChangeDto {
                decision_id: record.id.clone(),
                run_id: record.run_id.clone(),
                project: record.project.clone(),
                step_id: record.step_id.clone(),
                attempt: record.attempt,
                at: record.at,
                before: before.to_string(),
                after: verdict_of(after).to_string(),
                messages: messages_of(after),
            });
        }
    }
    (changed, evaluated, skipped)
}

/// Evaluate a draft Policy over the newest recorded decisions at its
/// checkpoint and answer the ones whose outcome for this Policy would
/// change: "Try it" in the policy editor. With `policy_id`, `before` is the
/// stored Policy's part in each decision; without, a new Policy's `before`
/// is `allow`. A decision with no recorded input is skipped and counted.
/// The built-in Environment rules and the plugin default are not part of
/// the comparison. Nothing is enforced or recorded. Needs Administer on the
/// org, as a draft does.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policy-test/replay",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyReplayRequest,
    summary = "Replay a draft Policy over recorded decisions",
    responses(
        (status = 200, body = PolicyReplayResponse),
        (status = 400, description = "the draft does not compile"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such org Policy, or policies not configured")
    )
)]
pub(crate) async fn policy_test_replay(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<PolicyReplayRequest>,
) -> Result<Json<PolicyReplayResponse>, ApiError> {
    authorize_scoped(
        &st,
        &headers,
        Action::Administer,
        Some(&rbac_scope(&org, None)),
    )
    .await?;
    let store = store(&st)?;
    let policy = compiled_body(body.policy, Level::Org).await?;
    if let Some(id) = &body.policy_id {
        // The Policy being edited: an org Policy of this org, live or not.
        stored_at(store, &org_scope(&org), id).await?;
    }
    let checkpoint = policy.checkpoint;
    let limit = body.limit.unwrap_or(MAX_REPLAY).clamp(1, MAX_REPLAY);
    let records = store
        .filtered_org_decisions(
            &org,
            limit,
            None,
            &DecisionFilter {
                checkpoint: Some(checkpoint),
                ..DecisionFilter::default()
            },
        )
        .await
        .map_err(store_api_error)?;
    let read = records.len();
    let policy_id = body.policy_id;
    let (changed, evaluated, skipped) = blocking(move || {
        let id = policy_id.clone().unwrap_or_default();
        let ir = draft_row(&org, id, policy)
            .compile()
            .expect("the draft compiled above");
        replay(checkpoint, &ir, policy_id.as_deref(), &records)
    })
    .await?;
    Ok(Json(PolicyReplayResponse {
        checkpoint: checkpoint.as_str().to_string(),
        read,
        evaluated,
        skipped,
        changed,
    }))
}
