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
//! **YAML.** A create or update takes the Policy as JSON (`policy`) or as
//! YAML (`yaml`), never both. YAML is read by one parser
//! ([`yaml::parse_policy_yaml`]), which refuses anchors, aliases, tags,
//! directives, duplicate keys and a second document, and its exact text
//! (less a leading byte order mark) is stored beside the body
//! so its comments come back: every read returns it as `yaml`. A save as
//! JSON stores no YAML. `…/policies/import/plan` reads a file of many
//! documents and says what saving each would do, without saving.
//!
//! **Nothing changed.** An update whose Policy and YAML both equal the
//! stored ones is a 409 that starts `nothing changed`. A change to the YAML
//! alone (a comment) is a change.
//!
//! **Step-up (§10).** Adding a Policy tightens, except one that grants: an
//! enforced `plugins_allowed` setting lets the listed plugins' gates run, so
//! creating one is Conditional and needs a step-up ([`Policy::grants`]). An
//! edit or delete is Conditional on the Policy as stored: when it is in
//! `audit` mode it enforces nothing, so changing it needs no step-up (this
//! covers moving it from `audit` to `enforce`) unless the edit makes it
//! grant; otherwise any change to an enforced Policy counts as loosening,
//! its comments included, since whether an edited rule is looser cannot be
//! decided in general (fail closed). The confirmation that approved a save
//! is recorded on its PolicyVersion (`step_up_ref`).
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

pub(crate) mod check;
pub(crate) mod dry_run;
pub(crate) mod import;
pub(crate) mod replay;
pub(crate) mod yaml;

pub use check::{
    PolicyCheckRequest, PolicyCheckResponse, PolicyCheckpointDto, PolicyDiagnosticDto, RuleReadsDto,
};
pub use dry_run::{
    PolicyReadsDto, PolicyTestCompiledDto, PolicyTestPipeline, PolicyTestRequest,
    PolicyTestResponse, PolicyTestTrigger,
};
pub use import::{
    PolicyImportDocumentDto, PolicyImportExistingDto, PolicyImportPlanDto, PolicyImportPlanRequest,
};
pub use replay::{PolicyReplayRequest, PolicyReplayResponse, ReplayChangeDto, MAX_REPLAY};
pub use yaml::{MAX_IMPORT_DOCUMENTS, MAX_IMPORT_YAML, MAX_POLICY_YAML};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::{DbError, RunId};
use scarab_identity::Action;
use scarab_policy::decision::PolicyDecision;
use scarab_policy::ir::{compile, Level};
use scarab_policy::policy::{Mode, Policy};
use scarab_policy::store::{
    DecisionCursor, DecisionFilter, DecisionRecord, NewPolicy, PolicyChange, PolicyScope,
    PolicyStore, PolicyStoreError, PolicyVersion, StoredPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::orgs::rbac_scope;
use crate::base::run_facts::run_scope;
use crate::state::AppState;
use crate::step_up::GuardCtx;

use crate::api::policies::dry_run::checkpoint_named;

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
    /// The YAML the Policy was saved from, comments included, as sent less
    /// a leading byte order mark. Absent when it was saved as JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yaml: Option<String>,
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
            yaml: p.source,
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
    /// The YAML this version was saved from; absent when it was saved as
    /// JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yaml: Option<String>,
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
            yaml: v.source,
            author: v.author,
            reason: v.reason,
            step_up_ref: v.step_up_ref,
            deleted: v.deleted,
            at: v.at,
        }
    }
}

/// `POST …/policies`: name exactly one of `policy` and `yaml`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePolicyRequest {
    /// The authored Policy as JSON. At the Project level it must be a
    /// typed `setting`. No YAML is stored.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// The authored Policy as YAML, stored as sent (less a leading byte
    /// order mark) so its comments come back. At most 64 KiB and one
    /// document. Refused: anchors, aliases, tags, directives, duplicate
    /// keys, nesting deeper than 64 levels, NUL, and U+2028, U+2029, U+0085
    /// and a carriage return not followed by a line feed (line breaks to
    /// YAML that editors do not show).
    #[serde(default)]
    pub yaml: Option<String>,
    /// Why, recorded on the PolicyVersion. At most 2,000 bytes, no NUL.
    #[serde(default)]
    pub reason: Option<String>,
}

/// `PUT …/policies/{id}`: the whole Policy, replaced. Name exactly one of
/// `policy` and `yaml`; a `policy` save drops the stored YAML.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdatePolicyRequest {
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// As in `POST …/policies`.
    #[serde(default)]
    pub yaml: Option<String>,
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

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The longest `reason` a Policy change records, in bytes.
pub const MAX_REASON_BYTES: usize = 2_000;

/// The most live Policies one scope (an org, or one Project) may hold. Each
/// is compiled again at every Run admission it applies to.
pub const MAX_POLICIES_PER_SCOPE: usize = 256;

/// A change's `reason`, refused over [`MAX_REASON_BYTES`] or holding a NUL
/// character, which Postgres cannot store in `text`.
fn reason_of(reason: Option<String>) -> Result<String, ApiError> {
    let reason = reason.unwrap_or_default();
    if reason.len() > MAX_REASON_BYTES {
        return Err(ApiError::BadRequest(format!(
            "`reason` is at most {MAX_REASON_BYTES} bytes; this one is {}",
            reason.len()
        )));
    }
    if reason.contains('\0') {
        return Err(ApiError::BadRequest(
            "`reason` may not hold the NUL character (`\\u0000`)".into(),
        ));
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

/// What a create or update saves: the Policy, and the YAML it was parsed
/// from when it came as YAML.
struct Authored {
    policy: Policy,
    source: Option<String>,
}

/// Reads exactly one of `policy` (JSON) and `yaml`, and compiles the Policy
/// for `level`, every finding in the 400.
async fn authored(
    policy: Option<Value>,
    yaml: Option<String>,
    level: Level,
) -> Result<Authored, ApiError> {
    let (raw, source) = match (policy, yaml) {
        (Some(raw), None) => (raw, None),
        (None, Some(text)) => {
            // The text stored is the text parsed: a byte order mark is
            // dropped from both, or an export would carry it mid-file.
            let text = yaml::without_bom(&text).to_string();
            let (parsed, text) = blocking(move || (yaml::parse_policy_yaml(&text), text)).await?;
            let raw = parsed.map_err(|e| ApiError::BadRequest(format!("`yaml`: {e}")))?;
            (raw, Some(text))
        }
        _ => {
            return Err(ApiError::BadRequest(
                "name exactly one of `policy` and `yaml`".into(),
            ))
        }
    };
    Ok(Authored {
        policy: compiled_body(raw, level).await?,
        source,
    })
}

/// Reads an authored Policy from JSON, as create, update, check and the
/// import plan do; the message is serde's, or why it is refused. A NUL
/// character in any string or key is refused: Postgres cannot store it in
/// `jsonb`, and no Policy needs one.
fn authored_policy(raw: Value) -> Result<Policy, String> {
    fn holds_nul(v: &Value) -> bool {
        match v {
            Value::String(s) => s.contains('\0'),
            Value::Array(items) => items.iter().any(holds_nul),
            Value::Object(m) => m.iter().any(|(k, v)| k.contains('\0') || holds_nul(v)),
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }
    if holds_nul(&raw) {
        return Err("a Policy's text may not hold the NUL character (`\\u0000`)".into());
    }
    Policy::from_json(raw)
}

/// Parses an authored Policy and compiles it for `level`, every finding in
/// the 400.
async fn compiled_body(raw: Value, level: Level) -> Result<Policy, ApiError> {
    let policy =
        authored_policy(raw).map_err(|e| ApiError::BadRequest(format!("invalid Policy: {e}")))?;
    let checked = policy.clone();
    blocking(move || compile(&checked, level))
        .await?
        .map_err(|ds| ApiError::BadRequest(diagnostics_text(&ds)))?;
    Ok(policy)
}

/// The step-up sentence for saving a Policy that grants.
fn grant_sentence(policy: &Policy) -> Option<String> {
    let installations = policy.grants()?;
    Some(format!(
        "the enforced plugins_allowed setting `{}` lets the gates of these plugins run: {}",
        policy.name,
        if installations.is_empty() {
            "(none listed)".to_string()
        } else {
            installations.join(", ")
        }
    ))
}

/// What creating `policy` loosens: nothing, unless it grants.
fn create_loosenings(policy: &Policy) -> Result<&'static str, Vec<String>> {
    match grant_sentence(policy) {
        None => Ok("adding a Policy that grants nothing tightens"),
        Some(sentence) => Err(vec![sentence]),
    }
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
/// `enforce` included, unless the edit makes it grant. An enforced Policy:
/// any change counts (fail closed), a change to its YAML alone included.
/// Whenever the saved Policy grants, the last line names what it lets run,
/// so the person confirming sees the list they approve. The handler
/// refuses a save that changes nothing before asking this.
fn update_loosenings(stored: &StoredPolicy, new: &Policy) -> Result<&'static str, Vec<String>> {
    let grant = grant_sentence(new);
    if stored.body.mode == Mode::Audit {
        return match grant {
            None => Ok("the stored Policy is in audit mode and enforces nothing"),
            Some(sentence) => Err(vec![sentence]),
        };
    }
    let mut out = Vec::new();
    if &stored.body == new {
        out.push(format!(
            "changes the YAML of the enforced policy `{}` (its comments or layout)",
            stored.name
        ));
        out.extend(grant);
        return Err(out);
    }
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
    out.extend(grant);
    Err(out)
}

async fn judge(
    guard: &GuardCtx,
    judged: Result<&'static str, Vec<String>>,
) -> Result<(), ApiError> {
    match judged {
        Ok(why) => {
            guard.exempt(why);
            Ok(())
        }
        Err(loosenings) => guard.require(loosenings).await,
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
    guard: &GuardCtx,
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
    let Authored { policy, source } = authored(body.policy, body.yaml, scope.level()).await?;
    if source.is_some() {
        // The catalog reads the name from `policy.name`, which a YAML body
        // does not have.
        guard.name_target(&policy.name);
    }
    // A soft cap: two creates racing at the limit can both pass.
    let live = store.list(&scope).await.map_err(store_api_error)?.len();
    if live >= MAX_POLICIES_PER_SCOPE {
        return Err(ApiError::Conflict(format!(
            "this scope already has {live} Policies, the most it may hold \
             ({MAX_POLICIES_PER_SCOPE}); delete one first"
        )));
    }
    judge(guard, create_loosenings(&policy)).await?;
    crate::base::orgs::note_org(st.connections.as_deref(), scope.org()).await?;
    let now = st.clock.now().await.0;
    let stored = store
        .create(&NewPolicy {
            id: uuid::Uuid::now_v7().to_string(),
            scope,
            body: policy,
            source,
            author: principal.subject,
            reason,
            step_up_ref: guard.confirmation_id(),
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
    // The catalog names the Policy by its id; the step-up and
    // `op.completed` name it by its name too (`acme/<id>/no-forks`).
    guard.name_target(&stored.name);
    let Authored { policy, source } = authored(body.policy, body.yaml, scope.level()).await?;
    if stored.body == policy && stored.source == source {
        return Err(ApiError::Conflict(
            "nothing changed: the Policy and its YAML are the stored ones".into(),
        ));
    }
    judge(guard, update_loosenings(&stored, &policy)).await?;
    let now = st.clock.now().await.0;
    let saved = store
        .update(
            id,
            stored.version,
            &policy,
            source.as_deref(),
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
    guard.name_target(&stored.name);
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
    judge(guard, judged).await?;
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

/// Add an org Policy: CEL rules or a typed setting, as JSON or YAML,
/// compiled before it is saved. Adding a Policy tightens, so it needs no
/// step-up, except an enforced `plugins_allowed` setting, which grants
/// (§10).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policies",
    params(("org" = String, Path, description = "org")),
    request_body = CreatePolicyRequest,
    summary = "Add an org Policy",
    responses(
        (status = 201, body = PolicyDto),
        (status = 400, description = "not exactly one of `policy` and `yaml`, the YAML is refused, not a Policy, or it does not compile (its checkpoint is not yet consulted, a CEL error, an effect the checkpoint does not allow), or `reason` is over 2,000 bytes or holds NUL"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "policies not configured"),
        (status = 409, description = "a live Policy here has that name, or the scope holds its 256 Policies")
    )
)]
pub(crate) async fn create_org_policy(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Json(body): Json<CreatePolicyRequest>,
) -> Result<(StatusCode, Json<PolicyDto>), ApiError> {
    create_at(&st, &guard, &headers, org_scope(&org), body).await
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

/// Replace an org Policy, from JSON or YAML. A step-up is needed unless the
/// stored version is in `audit` mode and the edit does not make it grant:
/// any edit of an enforced Policy counts as loosening, a comment included
/// (§10). A save that changes neither the Policy nor its YAML is a 409.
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
        (status = 400, description = "not exactly one of `policy` and `yaml`, the YAML is refused, not a Policy, or it does not compile, or `reason` is over 2,000 bytes or holds NUL"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such live Policy in this org, or not configured"),
        (status = 409, description = "`expected_version` is not the stored version, the name is taken, or nothing changed (the text starts `nothing changed`)")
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
        (status = 400, description = "`reason` is over 2,000 bytes or holds NUL"),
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

/// Add a Project typed setting, as JSON or YAML. Project admins write typed
/// settings only: a `rules` body is a 400 (ADR-0075 §7). Adding one
/// tightens, except an enforced `plugins_allowed` setting, which needs a
/// step-up as at the org (§10).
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
        (status = 400, description = "not exactly one of `policy` and `yaml`, the YAML is refused, not a typed setting, or it does not compile, or `reason` is over 2,000 bytes or holds NUL"),
        (status = 403, description = "not a Project admin"),
        (status = 404, description = "policies not configured"),
        (status = 409, description = "a live Policy here has that name, or the scope holds its 256 Policies")
    )
)]
pub(crate) async fn create_project_policy(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, project)): Path<(String, String)>,
    Json(body): Json<CreatePolicyRequest>,
) -> Result<(StatusCode, Json<PolicyDto>), ApiError> {
    create_at(&st, &guard, &headers, project_scope(&org, &project), body).await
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

/// Replace a Project typed setting, from JSON or YAML; step-up and the
/// nothing-changed 409 as for an org Policy (§10).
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
        (status = 400, description = "not exactly one of `policy` and `yaml`, the YAML is refused, not a typed setting, or it does not compile, or `reason` is over 2,000 bytes or holds NUL"),
        (status = 403, description = "not a Project admin"),
        (status = 404, description = "no such live Policy in this Project, or not configured"),
        (status = 409, description = "`expected_version` is not the stored version, the name is taken, or nothing changed (the text starts `nothing changed`)")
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
        (status = 400, description = "`reason` is over 2,000 bytes or holds NUL"),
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
    let scope = run_scope(st.db.as_ref(), &run).await;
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
// Decision counts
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
