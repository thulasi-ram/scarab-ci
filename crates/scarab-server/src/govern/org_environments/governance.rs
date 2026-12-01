//! Who may deploy into an org Environment and under what rules: project
//! eligibility, protection rules, per-project overlays and privilege grants.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::Action;
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProjectRecord,
    EnvironmentProtectionRules, ImageGrant, Loosening, OrgEnvironment,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::orgs::{rbac_scope, resolve_typed_subject};
use crate::govern::state::GovernState;
use crate::step_up::GuardCtx;

use crate::govern::org_environments::{
    org_environment_api_error, EnvironmentProjectPrivilegeGrantDto, EnvironmentProtectionRulesDto,
    ImageGrantDto, MissingGateModeDto, OrgEnvironmentDto,
};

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
        .await
        .map_err(org_environment_api_error)?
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
        ("env" = String, Path, description = "environment name")
    ),
    request_body = EnvironmentEligibilityDto,
    summary = "Replace which projects may deploy into an org Environment",
    responses(
        (status = 200, body = EnvironmentEligibilityDto),
        (status = 400, description = "an empty, `*`-only or duplicated pattern (after trimming, case ignored), or patterns with all_projects"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn put_environment_eligibility(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    Json(body): Json<EnvironmentEligibilityDto>,
) -> Result<Json<EnvironmentEligibilityDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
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
    }
    // Patterns are stored trimmed; the rules and the loosening judge that.
    .normalized();
    eligibility.validate().map_err(org_environment_api_error)?;
    // ADR-0073 §3 rule E2: widening who may deploy is a crown jewel.
    let current = stored_environment(store, &org, &env).await?;
    let change = EnvironmentGovernanceChange::Eligibility {
        org: &org,
        environment: &env,
        eligibility: &eligibility,
        expected: Some(&current.eligibility),
    };
    step_up_unless_tightening(&guard, change.loosenings()).await?;
    let stored = changed_environment(&st, store, change, &principal.subject).await?;
    Ok(Json((&stored.eligibility).into()))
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
        .await
        .map_err(org_environment_api_error)?
        .ok_or(ApiError::NotFound)
}

/// ADR-0073 §3: a conditional crown jewel's one decision. A write that
/// loosens nothing is exempt; one that loosens needs a step-up, and the
/// human confirms exactly what loosens (the summary's changes).
async fn step_up_unless_tightening(
    guard: &GuardCtx,
    loosenings: Vec<Loosening>,
) -> Result<(), ApiError> {
    if loosenings.is_empty() {
        guard.exempt("tightening");
        return Ok(());
    }
    guard
        .require(loosenings.into_iter().map(|l| l.what).collect())
        .await
}

/// Make a baseline or eligibility `change` now, as `updated_by`, and answer
/// the Environment as stored.
async fn changed_environment(
    st: &GovernState,
    store: &dyn EnvironmentGovernanceStore,
    change: EnvironmentGovernanceChange<'_>,
    updated_by: &str,
) -> Result<OrgEnvironment, ApiError> {
    let now = st.clock.now().await.0;
    store
        .change_environment_governance(change, updated_by, now)
        .await
        .map_err(org_environment_api_error)?
        .ok_or_else(|| {
            ApiError::Db(DbError::Other(
                "the governance store answered an Environment change without the Environment"
                    .into(),
            ))
        })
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
    /// Principal handles or ids: each must name an
    /// existing Principal; a merged one is stored as the Principal it now is.
    /// All must approve.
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
    /// How many of `approvers` must approve, 1 to their number; omitted =
    /// every one.
    #[serde(default)]
    pub required_approvals: Option<u32>,
    /// Seconds an approval stays good for at launch; omitted = 86400.
    #[serde(default)]
    pub max_approval_age_s: Option<u32>,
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
    pub project: String,
    /// Whether the Environment's eligibility admits it now.
    pub eligible: bool,
    pub overlay: Option<EnvironmentProjectOverlayDto>,
    pub privilege_grant: Option<EnvironmentProjectPrivilegeGrantDto>,
}

impl From<&EnvironmentProjectRecord> for EnvironmentProjectDto {
    fn from(r: &EnvironmentProjectRecord) -> Self {
        Self {
            project: r.project.clone(),
            eligible: r.eligible,
            overlay: r.overlay.as_ref().map(Into::into),
            privilege_grant: r.privilege_grant.as_ref().map(Into::into),
        }
    }
}

/// The four rules from a request, checked: no empty entry (an empty
/// approver or ref glob matches nobody, so it is a typo, not a rule), and
/// every approver resolved to the Principal
/// it names (ADR-0069 §3) — exactly what the retired per-repo PUT checked,
/// because approvers are matched by exact string at the gate.
async fn checked_rules(
    st: &GovernState,
    approvers: Vec<String>,
    allowed_refs: Vec<String>,
    wait_timer_s: u32,
    require_reason: bool,
) -> Result<EnvironmentProtectionRules, ApiError> {
    checked_rules_with_gate(
        st,
        approvers,
        allowed_refs,
        wait_timer_s,
        require_reason,
        Default::default(),
    )
    .await
}

/// [`checked_rules`] with the approval gate settings a baseline carries.
async fn checked_rules_with_gate(
    st: &GovernState,
    approvers: Vec<String>,
    allowed_refs: Vec<String>,
    wait_timer_s: u32,
    require_reason: bool,
    approval_gate: scarab_project::ApprovalGateRules,
) -> Result<EnvironmentProtectionRules, ApiError> {
    if allowed_refs.iter().any(|r| r.trim().is_empty()) {
        return Err(ApiError::BadRequest(
            "an allowed ref must not be empty".into(),
        ));
    }
    let mut resolved: Vec<String> = Vec::with_capacity(approvers.len());
    for approver in &approvers {
        if approver.trim().is_empty() {
            return Err(ApiError::BadRequest("an approver must not be empty".into()));
        }
        let principal = resolve_typed_subject(st.identities.as_deref(), approver).await?;
        // Two entries that resolve to one Principal are one approval.
        if !resolved.contains(&principal) {
            resolved.push(principal);
        }
    }
    approval_gate
        .validate(&resolved)
        .map_err(org_environment_api_error)?;
    Ok(EnvironmentProtectionRules {
        approvers: resolved,
        allowed_refs,
        wait_timer_s,
        require_reason,
        approval_gate,
    })
}

/// A wait timer is a minimum wait on the Environment approval gate
/// (ADR-0078 §4), so it needs approvers: refuse a non-zero one where the
/// effective approvers (`approvers`) are empty. Stored data from before this
/// check keeps a timer with no approvers; it is read back and does nothing.
fn refuse_wait_timer_without_approvers(
    wait_timer_s: u32,
    approvers: &[String],
) -> Result<(), ApiError> {
    if wait_timer_s > 0 && approvers.is_empty() {
        return Err(ApiError::BadRequest(
            "a wait timer needs approvers: it is a minimum wait on the Environment's approval \
             gate, and an Environment with no approvers has none; add an approver or set the \
             wait timer to 0"
                .into(),
        ));
    }
    Ok(())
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
        .await
        .map_err(org_environment_api_error)?
        .ok_or(ApiError::NotFound)?;
    let dto: EnvironmentProtectionRulesDto = (&environment.protection).into();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Replace an Environment's baseline. Administer on the Org (ADR-0071 §7).
/// Applies to every eligible Project's next admission, gate release and
/// launch; each Project's overlay still tightens it.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/protection",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    request_body = PutEnvironmentProtectionRequest,
    summary = "Replace an org Environment's baseline protection rules",
    responses(
        (status = 200, body = OrgEnvironmentDto),
        (status = 400, description = "an approver who is not a Scarab user, or an empty entry"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn put_environment_protection(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    Json(body): Json<PutEnvironmentProtectionRequest>,
) -> Result<Json<OrgEnvironmentDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = governance_store(&st)?;
    let rules = checked_rules_with_gate(
        &st,
        body.approvers,
        body.allowed_refs,
        body.wait_timer_s,
        body.require_reason,
        scarab_project::ApprovalGateRules {
            missing_gate: body.approval_gate.missing_gate_mode.into(),
            added_gate_expiry_s: body.approval_gate.added_gate_expiry_s,
            required_approvals: body.approval_gate.required_approvals,
            max_approval_age_s: body
                .approval_gate
                .max_approval_age_s
                .unwrap_or(scarab_project::DEFAULT_MAX_APPROVAL_AGE_S),
        },
    )
    .await?;
    refuse_wait_timer_without_approvers(rules.wait_timer_s, &rules.approvers)?;
    // ADR-0073 §3 rule E1: loosening the baseline is a crown jewel.
    let current = stored_environment(store, &org, &env).await?;
    // Judged over handles, so the person confirming reads "removes approver
    // `github:amy`" and not an id (ADR-0080 §3).
    let people = crate::base::people::People::lookup(
        st.identities.as_deref(),
        current
            .protection
            .approvers
            .iter()
            .chain(&rules.approvers)
            .map(String::as_str),
    )
    .await;
    let change = EnvironmentGovernanceChange::Baseline {
        org: &org,
        environment: &env,
        rules: &rules,
        expected: Some(&current.protection),
    };
    step_up_unless_tightening(
        &guard,
        change.loosenings_naming_approvers(|approvers| people.handles(approvers)),
    )
    .await?;
    let stored = changed_environment(&st, store, change, &principal.subject).await?;
    let dto: OrgEnvironmentDto = (&stored).into();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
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
        .await
        .map_err(org_environment_api_error)?;
    let dtos: Vec<EnvironmentProjectDto> = records.iter().map(Into::into).collect();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dtos).await,
    ))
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
        (status = 200, body = EnvironmentProjectOverlayDto),
        (status = 403, description = "no Read on the project"),
        (status = 404, description = "no such Environment, no overlay, or not configured")
    )
)]
pub(crate) async fn get_environment_project_overlay(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<Json<EnvironmentProjectOverlayDto>, ApiError> {
    let scope = rbac_scope(&org, Some(&project));
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let governance = governance_store(&st)?
        .deploy_governance(&org, &project, &env)
        .await
        .map_err(org_environment_api_error)?
        .ok_or(ApiError::NotFound)?;
    let overlay = governance.overlay.as_ref().ok_or(ApiError::NotFound)?;
    let dto: EnvironmentProjectOverlayDto = overlay.into();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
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
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name")
    ),
    request_body = PutEnvironmentProjectOverlayRequest,
    summary = "Tighten an org Environment for one project",
    responses(
        (status = 200, body = EnvironmentProjectOverlayDto),
        (status = 400, description = "an approver who is not a Scarab user, or an empty entry"),
        (status = 403, description = "not an admin of the project or org"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 409, description = "the project is not eligible for the Environment")
    )
)]
pub(crate) async fn put_environment_project_overlay(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
    Json(body): Json<PutEnvironmentProjectOverlayRequest>,
) -> Result<Json<EnvironmentProjectOverlayDto>, ApiError> {
    let scope = rbac_scope(&org, Some(&project));
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = governance_store(&st)?;
    let governance = store
        .deploy_governance(&org, &project, &env)
        .await
        .map_err(org_environment_api_error)?
        .ok_or(ApiError::NotFound)?;
    if !governance.eligible && governance.overlay.is_none() {
        return Err(ApiError::Conflict(format!(
            "`{project}` is not eligible for environment `{env}`, so it has nothing to \
             tighten; an org admin must make `{project}` eligible for `{env}` first"
        )));
    }
    let rules = checked_rules(
        &st,
        body.approvers,
        body.allowed_refs,
        body.wait_timer_s,
        body.require_reason,
    )
    .await?;
    let effective_approvers: Vec<String> = governance
        .environment
        .protection
        .approvers
        .iter()
        .chain(&rules.approvers)
        .cloned()
        .collect();
    refuse_wait_timer_without_approvers(rules.wait_timer_s, &effective_approvers)?;
    let overlay = EnvironmentProjectOverlay {
        org,
        environment: env,
        project,
        rules,
    };
    // ADR-0073 §3 rule E1: loosening an overlay
    // (toward the baseline) is a crown jewel; creating one never loosens.
    let people = crate::base::people::People::lookup(
        st.identities.as_deref(),
        governance
            .overlay
            .iter()
            .flat_map(|o| &o.rules.approvers)
            .chain(&overlay.rules.approvers)
            .map(String::as_str),
    )
    .await;
    let change = EnvironmentGovernanceChange::ProjectOverlay {
        overlay: &overlay,
        expected: Some(governance.overlay.as_ref()),
    };
    step_up_unless_tightening(
        &guard,
        change.loosenings_naming_approvers(|approvers| people.handles(approvers)),
    )
    .await?;
    let now = st.clock.now().await.0;
    store
        .change_environment_governance(change, &principal.subject, now)
        .await
        .map_err(org_environment_api_error)?;
    let dto: EnvironmentProjectOverlayDto = (&overlay).into();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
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
        ("project" = String, Path, description = "project (repo) name")
    ),
    summary = "Remove a project's overlay in an org Environment",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "not an admin of the project or org"),
        (status = 404, description = "no overlay, or not configured")
    )
)]
pub(crate) async fn delete_environment_project_overlay(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let scope = rbac_scope(&org, Some(&project));
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    if governance_store(&st)?
        .delete_environment_project_overlay(&org, &env, &project)
        .await
        .map_err(org_environment_api_error)?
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
        (status = 200, body = EnvironmentProjectPrivilegeGrantDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Environment, no grant, or not configured")
    )
)]
pub(crate) async fn get_environment_project_privilege_grant(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
) -> Result<Json<EnvironmentProjectPrivilegeGrantDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let governance = governance_store(&st)?
        .deploy_governance(&org, &project, &env)
        .await
        .map_err(org_environment_api_error)?
        .ok_or(ApiError::NotFound)?;
    let grant = governance
        .privilege_grant
        .as_ref()
        .ok_or(ApiError::NotFound)?;
    Ok(Json(grant.into()))
}

/// Create or replace one Project's privilege grant. Administer on the
/// **Org** only: a Project admin who could grant their own images
/// `privileged` would hold node-escape power nobody else approved (ADR-0071
/// §8; under ADR-0037 a Project admin could — owner default 6 retires that).
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("project" = String, Path, description = "project (repo) name")
    ),
    request_body = PutEnvironmentProjectPrivilegeGrantRequest,
    summary = "Grant a project privileges in an org Environment",
    responses(
        (status = 200, body = EnvironmentProjectPrivilegeGrantDto),
        (status = 400, description = "a digest that is not `sha256:…`, or one listed twice"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn put_environment_project_privilege_grant(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env, project)): Path<(String, String, String)>,
    Json(body): Json<PutEnvironmentProjectPrivilegeGrantRequest>,
) -> Result<Json<EnvironmentProjectPrivilegeGrantDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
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
        .await
        .map_err(org_environment_api_error)?
        .ok_or(ApiError::NotFound)?
        .privilege_grant;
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
    step_up_unless_tightening(&guard, change.loosenings()).await?;
    let now = st.clock.now().await.0;
    store
        .change_environment_governance(change, &principal.subject, now)
        .await
        .map_err(org_environment_api_error)?;
    Ok(Json((&grant).into()))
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
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    if governance_store(&st)?
        .delete_environment_project_privilege_grant(&org, &env, &project)
        .await
        .map_err(org_environment_api_error)?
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
        self.overlay.show(people);
    }
}
