//! Who may deploy into an org Environment and under what rules: project
//! eligibility, protection rules, per-project overlays and privilege grants.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::{Action, ChangeRecord};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProjectRecord,
    ImageGrant, Loosening, NewEnvironmentProjectEligibility, OrgEnvironment, WritePrecondition,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::{authenticate, authorize_scoped, authorize_scoped_caller, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::ApproverDto;
use crate::base::write_headers::etag::{
    etag_header_of, tag_of, unchanged_since_read, write_precondition,
};
use crate::govern::state::GovernState;
use crate::step_up::{change_event, ops, GuardCtx};

use crate::api::org_environments::maintainer_change::{
    baseline_authority, names_rules_read, BaselineAuthority, MaintainerChange,
};
use crate::api::org_environments::{
    etag_header, EnvironmentProjectPrivilegeGrantDto, EnvironmentProtectionRulesDto, ImageGrantDto,
    MissingGateModeDto, OrgEnvironmentDto,
};
use crate::govern::org_environments::checked_rules;

/// Which Projects may run Deploy Runs into an Environment:
/// every Project in the org, or exactly those matching one of `projects`
/// (project-name globs, `*` wildcards).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentEligibilityDto {
    /// Every Project in the org. `projects` must then be empty.
    pub all_projects: bool,
    /// Project-name globs, matched ignoring ASCII case. Stored trimmed; a
    /// pattern of only `*` is refused (use `all_projects`), and so is one
    /// listed twice. An empty list with `all_projects: false` admits **no**
    /// Project — eligibility starts closed.
    #[serde(default)]
    pub projects: Vec<String>,
}

impl From<&EnvironmentProjectEligibility> for EnvironmentEligibilityDto {
    fn from(e: &EnvironmentProjectEligibility) -> Self {
        match e {
            EnvironmentProjectEligibility::AllProjects => Self {
                all_projects: true,
                projects: Vec::new(),
            },
            EnvironmentProjectEligibility::Projects(p) => Self {
                all_projects: false,
                projects: p.clone(),
            },
        }
    }
}

/// An Environment's eligibility. Read on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}/eligibility",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    summary = "Which projects may deploy into an org Environment",
    responses(
        (status = 200, body = EnvironmentEligibilityDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn get_environment_eligibility(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
) -> Result<Json<EnvironmentEligibilityDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    let environment = store
        .get_org_environment(&org, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json((&environment.eligibility).into()))
}

/// Replace an Environment's eligibility. Administer on the Org: only an
/// Environment's admin decides who deploys into it (ADR-0071 §2, §7).
/// Takes effect for the next Run created, the next gate approval and the
/// next secret launch — each re-checks it.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/eligibility",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("If-Match" = Option<String>, Header, description = "replace only if the Environment's `ETag` is this one")
    ),
    request_body = EnvironmentEligibilityDto,
    summary = "Replace which projects may deploy into an org Environment",
    responses(
        (status = 200, body = EnvironmentEligibilityDto, headers(
            ("ETag" = String, description = "the Environment's entity tag as stored")
        )),
        (status = 400, description = "an empty, `*`-only or duplicated pattern (after trimming, case ignored), patterns with all_projects, or a malformed precondition"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 412, description = "`If-Match` did not hold: the Environment changed since it was read; reload")
    )
)]
pub(crate) async fn put_environment_eligibility(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    StrictJson(body): StrictJson<EnvironmentEligibilityDto>,
) -> Result<(HeaderMap, Json<EnvironmentEligibilityDto>), ApiError> {
    let scope = rbac_scope(&org, None);
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    super::chart(&st).refuse_environment(&org, &env).await?;
    let precondition = write_precondition(&headers)?;
    let store = governance_store(&st)?;
    let eligibility = match (body.all_projects, body.projects.is_empty()) {
        (true, true) => EnvironmentProjectEligibility::AllProjects,
        // Both would be read as "all", silently dropping the list the caller
        // thought was the rule.
        (true, false) => {
            return Err(ApiError::BadRequest(
                "`projects` must be empty when `all_projects` is true".into(),
            ))
        }
        (false, _) => EnvironmentProjectEligibility::Projects(body.projects),
    };
    // Patterns are stored trimmed; the rules and the loosening judge that.
    let eligibility = NewEnvironmentProjectEligibility::parse(eligibility)?;
    // ADR-0073 §3 rule E2: widening who may deploy is a crown jewel.
    let current = stored_environment(store, &org, &env).await?;
    // Judged against what the form was read from, before any step-up.
    unchanged_since_read(&precondition, Some(&current.etag()), "this Environment")?;
    let change = EnvironmentGovernanceChange::Eligibility {
        org: &org,
        environment: &env,
        eligibility: &eligibility,
        expected: Some(&current.eligibility),
    };
    let write = GovernanceWrite {
        guard: &guard,
        caller: &caller,
        store,
    };
    let loosenings = change.loosenings();
    let stored = write
        .make_to_environment(&st, change, loosenings, &current)
        .await?;
    Ok((etag_header(&stored), Json((&stored.eligibility).into())))
}

/// A Project overlay's entity tag, over its rules.
pub(super) fn overlay_etag(overlay: &EnvironmentProjectOverlay) -> String {
    tag_of(&overlay.rules)
}

/// A Project privilege grant's entity tag, over what it grants (flow audit
/// 0.14.0 M8): the grant form sends it back, so a Save from a form read
/// before another admin's change does not undo it.
fn privilege_grant_etag(grant: &EnvironmentProjectPrivilegeGrant) -> String {
    tag_of(&(&grant.privileged_images, grant.permit_k8s_overlay))
}

/// The `ETag` response header for a Project overlay.
fn overlay_etag_header(overlay: &EnvironmentProjectOverlay) -> HeaderMap {
    etag_header_of(&overlay_etag(overlay))
}

// ---------------------------------------------------------------------------
// Baseline, overlay and privilege grant (ADR-0071 §1, §3, §8) — c-full c3.
// ---------------------------------------------------------------------------

/// The governance store, or 404: a server without one has no org-level
/// governance to read or write.
pub(super) fn governance_store(
    st: &GovernState,
) -> Result<&dyn EnvironmentGovernanceStore, ApiError> {
    st.environment_governance
        .as_deref()
        .ok_or(ApiError::NotFound)
}

/// The Environment as `store` holds it now — what a conditional governance
/// write judges its loosenings against and then writes conditionally on
/// (ADR-0073 §3). Read from the store the write goes to, in its one
/// snapshot, as the Environment itself — never through a Project's
/// governance view, whose answer may depend on that Project (git-bug
/// 0485f41). 404 when there is no such Environment.
pub(super) async fn stored_environment(
    store: &dyn EnvironmentGovernanceStore,
    org: &str,
    env: &str,
) -> Result<OrgEnvironment, ApiError> {
    store
        .org_environment(org, env)
        .await?
        .ok_or(ApiError::NotFound)
}

/// The Project of `org` that `typed` names, spelled as the forge registry
/// stores it (flow audit B16): `web-api` finds `Web-API`, the one rule
/// being [`scarab_forge::project_name_key`]. `Ok(None)` when the org has no
/// such Project. A server with no registry wired (some tests) has no
/// Project list to check against, and answers `typed` as given.
async fn stored_project_name(
    st: &GovernState,
    org: &str,
    typed: &str,
) -> Result<Option<String>, ApiError> {
    crate::base::orgs::stored_project_name(st.connections.as_deref(), org, typed).await
}

/// The Project name an overlay or grant read or delete uses, and the one
/// the orphaned secrets list shows: the stored spelling when the org has
/// the Project, else the name as typed, so a row left behind by a Project
/// since removed can still be read and removed.
pub(super) async fn project_or_typed(
    st: &GovernState,
    org: &str,
    typed: String,
) -> Result<String, ApiError> {
    Ok(stored_project_name(st, org, &typed).await?.unwrap_or(typed))
}

/// 409 for an overlay or grant write naming no Project of `org`: it would
/// be stored and listed, and no Run would ever read it.
fn no_such_project(org: &str, typed: &str) -> ApiError {
    ApiError::Conflict(format!(
        "`{org}` has no project `{typed}`; enable its repository on the org's \
         Repositories page first, or check the name"
    ))
}

/// A governance write by `caller`, whose passkey confirmation `guard` holds.
struct GovernanceWrite<'a> {
    guard: &'a GuardCtx,
    caller: &'a Caller,
    store: &'a dyn EnvironmentGovernanceStore,
}

impl GovernanceWrite<'_> {
    /// Make `change` now, recorded in the org's security events, and answer
    /// the Environment as stored for a baseline or an eligibility.
    ///
    /// ADR-0073 §3: a conditional crown jewel's one decision. A write that
    /// loosens nothing is exempt, and is made even when its record cannot
    /// be. One that loosens needs a step-up, where the human confirms
    /// exactly what loosens, and is not made without its record. One that
    /// changes nothing is not written, so the Environment keeps the name of
    /// whoever changed it last, and leaves no record: the answer is `None`.
    async fn make(
        self,
        st: &GovernState,
        change: EnvironmentGovernanceChange<'_>,
        loosenings: Vec<Loosening>,
    ) -> Result<Option<OrgEnvironment>, ApiError> {
        let Self {
            guard,
            caller,
            store,
        } = self;
        if change.changes_nothing() {
            guard.unchanged("nothing changes");
            return Ok(None);
        }
        let loosens = !loosenings.is_empty();
        if loosens {
            guard
                .require(loosenings.into_iter().map(|l| l.what).collect())
                .await?;
        } else {
            guard.exempt("tightening");
        }
        let now = st.clock.now().await.0;
        let (org, env, project) = change.target();
        let target: Vec<&str> = [org, env].into_iter().chain(project).collect();
        let mut event = change_event(
            caller,
            guard.op,
            Some(org.to_string()),
            &target,
            guard.confirmation_id(),
            now,
        );
        event.detail = serde_json::json!({ "changed": changed_fields(&change) });
        let record = if loosens {
            // Said with ids: the prompt's names are not kept in a record.
            let ways: Vec<String> = change.loosenings().into_iter().map(|l| l.what).collect();
            ChangeRecord::required(event).noting("loosens", ways.into())
        } else {
            ChangeRecord::best_effort(event)
        };
        Ok(store
            .change_environment_governance(change, &caller.principal.subject, now, Some(&record))
            .await?)
    }

    /// [`make`](Self::make) a baseline or eligibility `change` of `current`.
    async fn make_to_environment(
        self,
        st: &GovernState,
        change: EnvironmentGovernanceChange<'_>,
        loosenings: Vec<Loosening>,
        current: &OrgEnvironment,
    ) -> Result<OrgEnvironment, ApiError> {
        match self.make(st, change, loosenings).await? {
            Some(stored) => Ok(stored),
            None if change.changes_nothing() => Ok(current.clone()),
            None => Err(ApiError::Db(DbError::Other(
                "the governance store answered an Environment change without the Environment"
                    .into(),
            ))),
        }
    }
}

/// The most bytes of old and new settings one record holds.
const MAX_RECORDED_CHANGE: usize = 16 * 1024;

/// What `change` changes, for its record: each field that differs with its
/// `old` and `new` value, approvers as they are stored. Only the names of
/// the fields when the values are longer than [`MAX_RECORDED_CHANGE`]: a
/// record is never deleted, and a list of refs has no other limit.
fn changed_fields(change: &EnvironmentGovernanceChange<'_>) -> serde_json::Value {
    use serde_json::{json, Value};
    use EnvironmentGovernanceChange::{
        Baseline, Eligibility, ProjectOverlay, ProjectPrivilegeGrant,
    };
    fn fields(dto: impl Serialize) -> serde_json::Map<String, Value> {
        match serde_json::to_value(dto) {
            Ok(Value::Object(fields)) => fields,
            _ => Default::default(),
        }
    }
    let (old, new) = match *change {
        Baseline {
            rules, expected, ..
        } => (
            expected.map(|r| fields(EnvironmentProtectionRulesDto::from(r))),
            fields(EnvironmentProtectionRulesDto::from(rules)),
        ),
        Eligibility {
            eligibility,
            expected,
            ..
        } => (
            expected.map(|e| fields(EnvironmentEligibilityDto::from(e))),
            fields(EnvironmentEligibilityDto::from(&**eligibility)),
        ),
        ProjectOverlay { overlay, expected } => (
            expected
                .flatten()
                .map(|o| fields(EnvironmentProjectOverlayDto::from(o))),
            fields(EnvironmentProjectOverlayDto::from(overlay)),
        ),
        ProjectPrivilegeGrant { grant, expected } => (
            expected
                .flatten()
                .map(|g| fields(EnvironmentProjectPrivilegeGrantDto::from(g))),
            fields(EnvironmentProjectPrivilegeGrantDto::from(grant)),
        ),
    };
    let old = old.unwrap_or_default();
    let changed: serde_json::Map<String, Value> = new
        .into_iter()
        .filter_map(|(field, new)| {
            let old = old.get(&field).cloned().unwrap_or(Value::Null);
            (old != new).then(|| (field, json!({ "old": old, "new": new })))
        })
        .collect();
    let names: Vec<String> = changed.keys().cloned().collect();
    let changed = Value::Object(changed);
    if changed.to_string().len() > MAX_RECORDED_CHANGE {
        return names.into();
    }
    changed
}

/// A baseline (`…/protection`) body: the four rules and the approval gate
/// settings, replaced whole. Every field is optional and an omitted one
/// takes its default — never the stored value — so `{}` resets the baseline
/// to permissive (and the approval gate settings to theirs).
/// Unknown fields are refused, so the retired per-repo shape (`wait_timer`,
/// `concurrency`) — and the removed `deployment_concurrency` — is
/// a 400, not a silently ignored rule.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutEnvironmentProtectionRequest {
    /// Principal handles or ids, and ids of member groups. A person must be
    /// an existing Principal; a merged one is stored as the Principal it now
    /// is. A group must be one of this org. Every entry must be met, a group
    /// by any one of its members, unless `required_approvals` says how many
    /// people must approve.
    #[serde(default)]
    pub approvers: Vec<String>,
    /// Ref globs (`refs/heads/main`, `refs/tags/*`); empty = any ref.
    #[serde(default)]
    pub allowed_refs: Vec<String>,
    /// Seconds: a minimum wait on the Environment approval gate. Refused (400) above 0 with no approvers.
    #[serde(default)]
    pub wait_timer_s: u32,
    /// A human dispatch must carry a reason. Omitted = off.
    #[serde(default)]
    pub require_reason: bool,
    /// The approval gate settings, in the shape `GET` returns them under
    /// `protection.approval_gate`. Omitted = every default.
    #[serde(default)]
    pub approval_gate: PutApprovalGateRules,
}

/// The approval gate settings of a baseline `PUT`. Each omitted
/// field takes its default.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutApprovalGateRules {
    /// `add` (default) or `refuse`.
    #[serde(default)]
    pub missing_gate_mode: MissingGateModeDto,
    /// Seconds before the gate the Environment adds expires; omitted = it
    /// waits until approved or rejected.
    #[serde(default)]
    pub added_gate_expiry_s: Option<u32>,
    /// How many of `approvers` must approve, 1 to their number, or more when
    /// one of them is a group; omitted = every one.
    #[serde(default)]
    pub required_approvals: Option<u32>,
    /// Seconds an approval stays good for at launch; omitted = 86400.
    #[serde(default)]
    pub max_approval_age_s: Option<u32>,
    /// `allow` (default) or `refuse`: whether a newer Run of a
    /// `replace-waiting` concurrency group may replace a Run of this
    /// Environment that has not started deploying. `refuse` → `allow`
    /// needs a step-up. Omitted keeps what is stored.
    #[serde(default)]
    pub replace_waiting_runs: Option<super::ReplaceWaitingRunsDto>,
    /// `allow` (default) or `refuse`: whether whoever started a Run counts as
    /// an approver of it. `refuse` → `allow` needs a step-up. Omitted keeps
    /// what is stored.
    #[serde(default)]
    pub self_approval: Option<super::SelfApprovalSettingDto>,
    /// `two_approvals` (default) or `usual_approvals`: what a Run needs when
    /// Scarab does not know who started it, where `self_approval` is `refuse`.
    /// `two_approvals` → `usual_approvals` needs a step-up. Omitted keeps what
    /// is stored.
    #[serde(default)]
    pub unknown_starter: Option<super::UnknownStarterDto>,
}

/// A Project overlay (`…/projects/{project}/overlay`) body: the baseline's
/// four rules, which can only **tighten**. Replaced whole,
/// omitted = permissive default, unknown fields refused — as for the
/// baseline.
#[derive(Debug, Default, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutEnvironmentProjectOverlayRequest {
    #[serde(default)]
    pub approvers: Vec<String>,
    #[serde(default)]
    pub allowed_refs: Vec<String>,
    #[serde(default)]
    pub wait_timer_s: u32,
    #[serde(default)]
    pub require_reason: bool,
}

/// A Project's overlay as stored.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnvironmentProjectOverlayDto {
    pub approvers: Vec<String>,
    pub allowed_refs: Vec<String>,
    pub wait_timer_s: u32,
    pub require_reason: bool,
}

impl From<&EnvironmentProjectOverlay> for EnvironmentProjectOverlayDto {
    fn from(o: &EnvironmentProjectOverlay) -> Self {
        Self {
            approvers: o.rules.approvers.clone(),
            allowed_refs: o.rules.allowed_refs.clone(),
            wait_timer_s: o.rules.wait_timer_s,
            require_reason: o.rules.require_reason,
        }
    }
}

/// A Project's privilege grant (`…/projects/{project}/privilege-grant`)
/// body, replaced whole.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutEnvironmentProjectPrivilegeGrantRequest {
    /// The privileged-image whitelist; each digest listed once.
    #[serde(default)]
    pub privileged_images: Vec<ImageGrantDto>,
    /// May the Project's steps here set a raw `k8s_overlay`.
    #[serde(default)]
    pub permit_k8s_overlay: bool,
}

/// One Project's standing in one Environment, for the Environment's admin.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnvironmentProjectDto {
    /// The Project as the org's registry spells it; as stored when the org
    /// no longer has it.
    pub project: String,
    /// Whether the Environment's eligibility admits it now.
    pub eligible: bool,
    pub overlay: Option<EnvironmentProjectOverlayDto>,
    /// The overlay's `approvers`, one for one: whether each is a person or a
    /// group, its name, and how many people it stands for. Empty with no
    /// overlay.
    pub approver_details: Vec<ApproverDto>,
    pub privilege_grant: Option<EnvironmentProjectPrivilegeGrantDto>,
    /// The privilege grant's entity tag, for `If-Match` on its PUT; absent
    /// when there is no grant.
    pub privilege_grant_etag: Option<String>,
}

impl From<&EnvironmentProjectRecord> for EnvironmentProjectDto {
    fn from(r: &EnvironmentProjectRecord) -> Self {
        Self {
            project: r.project.clone(),
            eligible: r.eligible,
            overlay: r.overlay.as_ref().map(Into::into),
            approver_details: Vec::new(),
            privilege_grant: r.privilege_grant.as_ref().map(Into::into),
            privilege_grant_etag: r.privilege_grant.as_ref().map(privilege_grant_etag),
        }
    }
}

/// A stored approver as the confirmation of a change compares and names it.
fn named_approver(
    people: &crate::base::people::People,
    stored: &str,
) -> scarab_project::NamedApprover {
    scarab_project::NamedApprover {
        id: people.id(stored),
        shown: people.name(stored),
    }
}

/// An Environment's baseline protection rules. Read on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}/protection",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    summary = "An org Environment's baseline protection rules",
    responses(
        (status = 200, body = EnvironmentProtectionRulesDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn get_environment_protection(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
) -> Result<Json<EnvironmentProtectionRulesDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    let environment = store
        .get_org_environment(&org, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    let dto: EnvironmentProtectionRulesDto = (&environment.protection).into();
    Ok(Json(st.approvers().shown(&org, dto, true).await))
}

/// Replace an Environment's baseline. Administer on the Org (ADR-0071 §7), or
/// a maintainer of this Environment in a browser session, who confirms each
/// change with a passkey, also one that tightens.
/// Applies to every eligible Project's next admission, gate release and
/// launch; each Project's overlay still tightens it.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/protection",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("If-Match" = Option<String>, Header, description = "replace only if the Environment's `ETag` is this one; a maintainer must send it")
    ),
    request_body = PutEnvironmentProtectionRequest,
    summary = "Replace an org Environment's baseline protection rules",
    responses(
        (status = 200, body = OrgEnvironmentDto, headers(
            ("ETag" = String, description = "the Environment's entity tag as stored")
        )),
        (status = 400, description = "an approver who is neither a Scarab user nor a group of the org, an empty entry, or a malformed precondition"),
        (status = 403, description = "neither an org admin nor a maintainer of the Environment, or `step_up_required`"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 412, description = "`If-Match` did not hold: the Environment changed since it was read; reload"),
        (status = 428, description = "a maintainer sent no `If-Match` with the `ETag` they read"),
        (status = 503, description = "a group a maintainer adds could not be read; try again")
    )
)]
pub(crate) async fn put_environment_protection(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    StrictJson(body): StrictJson<PutEnvironmentProtectionRequest>,
) -> Result<(HeaderMap, Json<OrgEnvironmentDto>), ApiError> {
    // As a write: the action says that a cookie needs its CSRF token.
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    let authority = baseline_authority(&st, &caller, &org, &env).await?;
    super::chart(&st).refuse_environment(&org, &env).await?;
    let precondition = write_precondition(&headers)?;
    if let BaselineAuthority::Maintainer(_) = authority {
        names_rules_read(&precondition)?;
    }
    let store = governance_store(&st)?;
    let current = stored_environment(store, &org, &env).await?;
    let rules = checked_rules(
        st.approvers(),
        &org,
        scarab_project::EnvironmentProtectionRules {
            approvers: body.approvers,
            allowed_refs: body.allowed_refs,
            wait_timer_s: body.wait_timer_s,
            require_reason: body.require_reason,
            approval_gate: scarab_project::ApprovalGateRules {
                missing_gate: body.approval_gate.missing_gate_mode.into(),
                added_gate_expiry_s: body.approval_gate.added_gate_expiry_s,
                required_approvals: body.approval_gate.required_approvals,
                max_approval_age_s: body
                    .approval_gate
                    .max_approval_age_s
                    .unwrap_or(scarab_project::DEFAULT_MAX_APPROVAL_AGE_S),
                // Omitted keeps what is stored: a client from before the
                // setting existed never changes it.
                replace_waiting_runs: body
                    .approval_gate
                    .replace_waiting_runs
                    .map(Into::into)
                    .unwrap_or(current.protection.approval_gate.replace_waiting_runs),
                self_approval: body
                    .approval_gate
                    .self_approval
                    .map(Into::into)
                    .unwrap_or(current.protection.approval_gate.self_approval),
                unknown_starter: body
                    .approval_gate
                    .unknown_starter
                    .map(Into::into)
                    .unwrap_or(current.protection.approval_gate.unknown_starter),
            },
        },
        &[],
        &current.protection.approvers,
    )
    .await?;
    // ADR-0073 §3 rule E1: loosening the baseline is a crown jewel.
    // Judged against what the form was read from, before any step-up.
    unchanged_since_read(&precondition, Some(&current.etag()), "this Environment")?;
    // Judged on ids, and said in names, so the person confirming reads
    // "removes approver `github:amy`" and not an id (ADR-0080 §3).
    let listed = current.protection.approvers.iter().chain(&rules.approvers);
    let people = st
        .approvers()
        .people(&org, listed.map(String::as_str), false)
        .await;
    let change = EnvironmentGovernanceChange::Baseline {
        org: &org,
        environment: &env,
        rules: &rules,
        expected: Some(&current.protection),
    };
    let loosenings = change.loosenings_naming_approvers(|a| named_approver(&people, a));
    let stored = match authority {
        BaselineAuthority::Admin => {
            caller
                .refuse_naming_itself(
                    &st,
                    &rbac_scope(&org, None),
                    newly_named(&current.protection.approvers, &rules.approvers),
                )
                .await?;
            let write = GovernanceWrite {
                guard: &guard,
                caller: &caller,
                store,
            };
            write
                .make_to_environment(&st, change, loosenings, &current)
                .await?
        }
        BaselineAuthority::Maintainer(maintainers) => {
            MaintainerChange {
                caller: &caller,
                current: &current,
                rules: &rules,
                loosenings,
                people: &people,
            }
            .make(&st, &guard, maintainers)
            .await?
        }
    };
    let dto: OrgEnvironmentDto = (&stored).into();
    Ok((
        etag_header(&stored),
        Json(st.approvers().shown(&org, dto, true).await),
    ))
}

/// The approvers in `now` that `before` does not list.
fn newly_named<'a>(before: &'a [String], now: &'a [String]) -> impl Iterator<Item = &'a str> {
    now.iter()
        .filter(move |a| !before.contains(a))
        .map(String::as_str)
}

/// Every Project holding an overlay or privilege grant in an Environment,
/// with whether it is eligible now. Read on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}/projects",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    summary = "Projects with an overlay or privilege grant in an org Environment",
    responses(
        (status = 200, body = [EnvironmentProjectDto]),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn list_environment_projects(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
) -> Result<Json<Vec<EnvironmentProjectDto>>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let records = governance_store(&st)?
        .environment_projects(&org, &env)
        .await?;
    let mut dtos: Vec<EnvironmentProjectDto> = Vec::with_capacity(records.len());
    for record in &records {
        let mut dto: EnvironmentProjectDto = record.into();
        // A row stored under another spelling applies to the Project as the
        // registry spells it (flow audit 0.14.0 L49), so it is listed so.
        dto.project = project_or_typed(&st, &org, dto.project).await?;
        dtos.push(dto);
    }
    Ok(Json(st.approvers().shown(&org, dtos, true).await))
}

/// One Project's overlay in an Environment. Read on the Project (an org
/// member reads it through the Org). 404 when the Project has none.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name")
    ),
    summary = "A project's tighten-only overlay in an org Environment",
    responses(
        (status = 200, body = EnvironmentProjectOverlayDto, headers(
            ("ETag" = String, description = "the overlay's entity tag, for `If-Match` on its PUT")
        )),
        (status = 403, description = "no Read on the project"),
        (status = 404, description = "no such Environment, no overlay, or not configured")
    )
)]
pub(crate) async fn get_environment_project_overlay(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<(HeaderMap, Json<EnvironmentProjectOverlayDto>), ApiError> {
    let project = project_or_typed(&st, &org, project).await?;
    let scope = rbac_scope(&org, Some(&project));
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let governance = governance_store(&st)?
        .deploy_governance(&org, &project, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    let overlay = governance.overlay.as_ref().ok_or(ApiError::NotFound)?;
    let dto: EnvironmentProjectOverlayDto = overlay.into();
    Ok((
        overlay_etag_header(overlay),
        Json(crate::base::people::shown(st.identities.as_deref(), dto).await),
    ))
}

/// Create or replace one Project's overlay. Administer on that Project — or
/// on the Org, which covers it. A Project's admins may write it because an
/// overlay can only make **their own** deploys stricter than the baseline
/// (ADR-0071 §3); loosening below the baseline is unrepresentable.
///
/// Refused (409) for a Project the Environment does not admit and which
/// holds no overlay there yet: a Project that may not deploy here has
/// nothing to tighten, and an overlay pins the Environment against deletion
/// (ON DELETE RESTRICT), so a stray one would let any Project admin block an
/// org admin's delete. An existing overlay stays editable after eligibility
/// is withdrawn.
///
/// `{project}` is matched ignoring ASCII case and stored as the Project is
/// spelled (`web-api` writes `Web-API`'s overlay); a name that is no
/// Project of the org is refused (409), since no Run would read it.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name"),
        ("If-Match" = Option<String>, Header, description = "replace only the overlay whose `ETag` this is"),
        ("If-None-Match" = Option<String>, Header, description = "`*`: create only, when the project has no overlay")
    ),
    request_body = PutEnvironmentProjectOverlayRequest,
    summary = "Tighten an org Environment for one project",
    responses(
        (status = 200, body = EnvironmentProjectOverlayDto, headers(
            ("ETag" = String, description = "the overlay's entity tag as stored")
        )),
        (status = 400, description = "an approver who is neither a Scarab user nor a group of the org, an empty entry, or a malformed precondition"),
        (status = 403, description = "not an admin of the project or org"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 409, description = "the org has no such project, or the project is not eligible for the Environment"),
        (status = 412, description = "`If-Match` or `If-None-Match: *` did not hold: the overlay changed since it was read; reload")
    )
)]
pub(crate) async fn put_environment_project_overlay(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
    StrictJson(body): StrictJson<PutEnvironmentProjectOverlayRequest>,
) -> Result<(HeaderMap, Json<EnvironmentProjectOverlayDto>), ApiError> {
    // Authorized on the Project as stored, so a role on it covers any
    // spelling of its name; refused only after that, so a caller with no
    // role there learns nothing about which Projects exist.
    let stored = stored_project_name(&st, &org, &project).await?;
    let scope = rbac_scope(&org, Some(stored.as_deref().unwrap_or(&project)));
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    let project = stored.ok_or_else(|| no_such_project(&org, &project))?;
    let precondition = write_precondition(&headers)?;
    let store = governance_store(&st)?;
    let governance = store
        .deploy_governance(&org, &project, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    // Judged against the overlay the form was read from, before any step-up.
    unchanged_since_read(
        &precondition,
        governance.overlay.as_ref().map(overlay_etag).as_deref(),
        "this project's overlay",
    )?;
    if !governance.eligible && governance.overlay.is_none() {
        return Err(ApiError::Conflict(format!(
            "`{project}` is not eligible for environment `{env}`, so it has nothing to \
             tighten; an org admin must make `{project}` eligible for `{env}` first"
        )));
    }
    // An overlay carries the default approval gate: the baseline's is the
    // one that applies.
    let rules = checked_rules(
        st.approvers(),
        &org,
        scarab_project::EnvironmentProtectionRules {
            approvers: body.approvers,
            allowed_refs: body.allowed_refs,
            wait_timer_s: body.wait_timer_s,
            require_reason: body.require_reason,
            approval_gate: Default::default(),
        },
        &governance.environment.protection.approvers,
        governance
            .overlay
            .as_ref()
            .map_or(&[][..], |o| &o.rules.approvers),
    )
    .await?;
    let named_before = governance.overlay.as_ref().map(|o| &o.rules.approvers[..]);
    caller
        .refuse_naming_itself(
            &st,
            &scope,
            newly_named(named_before.unwrap_or_default(), &rules.approvers),
        )
        .await?;
    let overlay = EnvironmentProjectOverlay {
        org,
        environment: env,
        project,
        rules,
    };
    // ADR-0073 §3 rule E1: loosening an overlay
    // (toward the baseline) is a crown jewel; creating one never loosens.
    let listed = governance
        .overlay
        .iter()
        .flat_map(|o| &o.rules.approvers)
        .chain(&overlay.rules.approvers);
    let people = st
        .approvers()
        .people(&overlay.org, listed.map(String::as_str), false)
        .await;
    let change = EnvironmentGovernanceChange::ProjectOverlay {
        overlay: &overlay,
        expected: Some(governance.overlay.as_ref()),
    };
    let write = GovernanceWrite {
        guard: &guard,
        caller: &caller,
        store,
    };
    let loosenings = change.loosenings_naming_approvers(|a| named_approver(&people, a));
    write.make(&st, change, loosenings).await?;
    let dto: EnvironmentProjectOverlayDto = (&overlay).into();
    Ok((
        overlay_etag_header(&overlay),
        Json(crate::base::people::shown(st.identities.as_deref(), dto).await),
    ))
}

/// Remove one Project's overlay: its deploys fall back to the baseline.
/// Administer on the Project or the Org. 404 if it had none.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name"),
        ("If-Match" = Option<String>, Header, description = "remove only the overlay whose `ETag` this is")
    ),
    summary = "Remove a project's overlay in an org Environment",
    responses(
        (status = 204, description = "removed"),
        (status = 400, description = "a malformed precondition"),
        (status = 403, description = "not an admin of the project or org"),
        (status = 404, description = "no overlay, or not configured"),
        (status = 412, description = "`If-Match` did not hold: the overlay changed since it was read; reload")
    )
)]
pub(crate) async fn delete_environment_project_overlay(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let project = project_or_typed(&st, &org, project).await?;
    let scope = rbac_scope(&org, Some(&project));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let precondition = write_precondition(&headers)?;
    let store = governance_store(&st)?;
    // A delete from a page read before another admin's change would remove
    // rules its reader never saw (flow audit 0.14.0 M8).
    if !matches!(precondition, WritePrecondition::Any) {
        let current = store
            .deploy_governance(&org, &project, &env)
            .await?
            .and_then(|g| g.overlay);
        unchanged_since_read(
            &precondition,
            current.as_ref().map(overlay_etag).as_deref(),
            "this project's overlay",
        )?;
    }
    if store
        .delete_environment_project_overlay(&org, &env, &project)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

/// One Project's privilege grant in an Environment. Read on the Org. 404
/// when the Project holds none.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name")
    ),
    summary = "A project's privilege grant in an org Environment",
    responses(
        (status = 200, body = EnvironmentProjectPrivilegeGrantDto, headers(
            ("ETag" = String, description = "the grant's entity tag, for `If-Match` on its PUT")
        )),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Environment, no grant, or not configured")
    )
)]
pub(crate) async fn get_environment_project_privilege_grant(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<(HeaderMap, Json<EnvironmentProjectPrivilegeGrantDto>), ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let governance = governance_store(&st)?
        .deploy_governance(&org, &project, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    let grant = governance
        .privilege_grant
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    Ok((
        etag_header_of(&privilege_grant_etag(grant)),
        Json(grant.into()),
    ))
}

/// Create or replace one Project's privilege grant. `{project}` is matched
/// ignoring ASCII case and stored as the Project is spelled; a name that is
/// no Project of the org is refused (409), since no Run would read it.
/// Administer on the **Org** only: a Project admin who could grant their own images
/// `privileged` would hold node-escape power nobody else approved (ADR-0071
/// §8; under ADR-0037 a Project admin could — owner default 6 retires that).
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name"),
        ("If-Match" = Option<String>, Header, description = "replace only the grant whose `ETag` this is"),
        ("If-None-Match" = Option<String>, Header, description = "`*`: create only, when the project has no grant")
    ),
    request_body = PutEnvironmentProjectPrivilegeGrantRequest,
    summary = "Grant a project privileges in an org Environment",
    responses(
        (status = 200, body = EnvironmentProjectPrivilegeGrantDto, headers(
            ("ETag" = String, description = "the grant's entity tag as stored")
        )),
        (status = 400, description = "a digest that is not `sha256:…`, or one listed twice, or a malformed precondition"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 409, description = "the org has no such project"),
        (status = 412, description = "`If-Match` or `If-None-Match: *` did not hold: the grant changed since it was read; reload")
    )
)]
pub(crate) async fn put_environment_project_privilege_grant(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
    StrictJson(body): StrictJson<PutEnvironmentProjectPrivilegeGrantRequest>,
) -> Result<(HeaderMap, Json<EnvironmentProjectPrivilegeGrantDto>), ApiError> {
    let scope = rbac_scope(&org, None);
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    super::chart(&st).refuse_environment(&org, &env).await?;
    let project = stored_project_name(&st, &org, &project)
        .await?
        .ok_or_else(|| no_such_project(&org, &project))?;
    let precondition = write_precondition(&headers)?;
    let store = governance_store(&st)?;
    let mut privileged_images: Vec<ImageGrant> = Vec::with_capacity(body.privileged_images.len());
    for g in body.privileged_images {
        // Admission compares the image's `@sha256:…` part to this string
        // exactly, so anything else is an entry that can never match.
        let hex = g.image_digest.strip_prefix("sha256:").unwrap_or("");
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ApiError::BadRequest(format!(
                "`{}` is not an image digest; write it as `sha256:<hex>`",
                g.image_digest
            )));
        }
        if privileged_images
            .iter()
            .any(|p| p.image_digest == g.image_digest)
        {
            return Err(ApiError::BadRequest(format!(
                "`{}` is listed twice",
                g.image_digest
            )));
        }
        privileged_images.push(ImageGrant {
            image_digest: g.image_digest,
            privileged: g.privileged,
            capabilities: g.capabilities,
        });
    }
    // ADR-0073 §3 rule E4: widening what this Project's steps may do is a
    // crown jewel; a first grant reads as "nothing granted before".
    let old = store
        .deploy_governance(&org, &project, &env)
        .await?
        .ok_or(ApiError::NotFound)?
        .privilege_grant;
    // Judged against the grant the form was read from, before any step-up
    // (flow audit 0.14.0 M8); the write is then conditional on `old`.
    unchanged_since_read(
        &precondition,
        old.as_ref().map(privilege_grant_etag).as_deref(),
        "this project's privilege grant",
    )?;
    let grant = EnvironmentProjectPrivilegeGrant {
        org,
        environment: env,
        project,
        privileged_images,
        permit_k8s_overlay: body.permit_k8s_overlay,
    };
    let change = EnvironmentGovernanceChange::ProjectPrivilegeGrant {
        grant: &grant,
        expected: Some(old.as_ref()),
    };
    let write = GovernanceWrite {
        guard: &guard,
        caller: &caller,
        store,
    };
    let loosenings = change.loosenings();
    write.make(&st, change, loosenings).await?;
    Ok((
        etag_header_of(&privilege_grant_etag(&grant)),
        Json((&grant).into()),
    ))
}

/// Withdraw one Project's privilege grant. Administer on the Org. 404 if it
/// had none.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name")
    ),
    summary = "Withdraw a project's privilege grant in an org Environment",
    responses(
        (status = 204, description = "withdrawn"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no grant, or not configured")
    )
)]
pub(crate) async fn delete_environment_project_privilege_grant(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let scope = rbac_scope(&org, None);
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    super::chart(&st).refuse_environment(&org, &env).await?;
    let record = ChangeRecord::best_effort(change_event(
        &caller,
        &ops::PRIVILEGE_GRANT_DELETE,
        Some(org.clone()),
        &[&org, &env, &project],
        None,
        st.clock.now().await.0,
    ));
    if governance_store(&st)?
        .delete_environment_project_privilege_grant(&org, &env, &project, Some(&record))
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

impl crate::base::people::ShowsPeople for EnvironmentProjectOverlayDto {
    fn refs(&self) -> Vec<&str> {
        self.approvers.iter().map(String::as_str).collect()
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_all(&mut self.approvers);
    }
}

impl crate::base::people::ShowsPeople for EnvironmentProjectDto {
    fn refs(&self) -> Vec<&str> {
        self.overlay.refs()
    }
    fn show(&mut self, people: &crate::base::people::People) {
        if let Some(overlay) = &mut self.overlay {
            self.approver_details = people.approvers(&overlay.approvers);
            overlay.show(people);
        }
    }
}
