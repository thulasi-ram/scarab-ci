//! Org-level Environments (ADR-0071): the admin and read API for the
//! [`OrgEnvironment`] — a name and a description — and its
//! EnvironmentProjectEligibility.
//!
//! Since c-full c2 an OrgEnvironment is what admits Deploy Runs
//! (`resolve_governance`), so what is written here decides who may deploy
//! and under which rules:
//!
//! - `…/eligibility` — which Projects may deploy at all (ADR-0071 §2);
//! - `…/protection` — the baseline every Project's Deploy Runs obey (§1);
//! - `…/projects/{project}/overlay` — one Project's tighten-only overlay (§3);
//! - `…/projects/{project}/privilege-grant` — one Project's privileges (§8).
//!
//! The whole-Environment PUT never touches the baseline or the eligibility —
//! each has its own write — so the c-min form cannot reset either by
//! omission.
//!
//! Reads need Read on the Org and writes Administer on the Org: "org admins
//! administer Environments" until the RBAC Environment scope lands (ADR-0071
//! §7, MLP), with two exceptions. A Project's own overlay is written by that
//! Project's admins too: it can only tighten their own deploys. The baseline
//! is written by the Environment's maintainers too ([`maintainer_change`]).

pub(crate) mod chart_approvers;
/// What the Helm chart owns, for the Environment and Policy pages and the
/// refusal of their writes.
pub(crate) mod chart_items;
pub(crate) mod delete;
pub(crate) mod duplicate;
pub(crate) mod governance;
mod maintainer_change;
pub(crate) mod maintainers;
pub(crate) mod repository_differences;

pub use chart_approvers::ConfirmApproverRequest;
pub use delete::{
    DeleteOrgEnvironmentQuery, EnvironmentCloudIdentityDto, EnvironmentDeleteBlockersDto,
    EnvironmentProjectSecretKeysDto, OrphanedSecretsDto,
};
pub use duplicate::{
    DuplicateCopiedDto, DuplicateNotCopiedDto, DuplicateOrgEnvironmentRequest,
    DuplicateOrgEnvironmentResponse, DuplicatePolicyDto, DuplicatedSecretsDto,
};
pub use governance::{
    EnvironmentEligibilityDto, EnvironmentProjectDto, EnvironmentProjectOverlayDto,
    PutApprovalGateRules, PutEnvironmentProjectOverlayRequest,
    PutEnvironmentProjectPrivilegeGrantRequest, PutEnvironmentProtectionRequest,
};

pub use maintainers::{EnvironmentMaintainerDto, GrantEnvironmentMaintainerRequest};

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use scarab_identity::Action;
use scarab_project::{
    normalize_display_name, DeployGovernance, EffectiveProtection, EnvironmentId,
    EnvironmentNameClaim, EnvironmentProjectEligibility, EnvironmentProjectPrivilegeGrant,
    EnvironmentProtectionRules, ImageGrant, MissingGateMode, NewOrgEnvironmentName, OrgEnvironment,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::caller::Caller;
use crate::auth::{authorize_caller, authorize_scoped};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::{ApproverDto, ShowsPeople};
use crate::base::write_headers::etag::{etag_header_of, write_precondition};
use crate::govern::state::GovernState;
use crate::step_up::GuardCtx;

use crate::api::org_environments::chart_items::{ChartItems, ManagedByChartDto, OrgChartItems};
use crate::api::org_environments::duplicate::refuse_leftover_secrets;

/// Whether `answer` shows `caller` who is in the groups it names: whoever may
/// read `org` sees that, and someone who may read one Project of it a group's
/// name and size only. Not asked when it names no group.
pub(crate) async fn shows_members<S: crate::auth::AuthState + ?Sized>(
    st: &S,
    caller: &Caller,
    org: &str,
    answer: &(impl ShowsPeople + Sync),
) -> Result<bool, ApiError> {
    let names_a_group = answer
        .refs()
        .into_iter()
        .any(scarab_identity::names_a_group);
    if !names_a_group {
        return Ok(false);
    }
    match authorize_caller(st, caller, Action::Read, Some(&rbac_scope(org, None))).await {
        Ok(()) => Ok(true),
        Err(ApiError::Forbidden) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Free a handler's claim on an Environment name, and wait until it is
/// free, before the handler answers: a caller's next request on the name
/// must not find it still held. See [`EnvironmentNameClaim`].
pub(crate) async fn release_claim(claim: Option<EnvironmentNameClaim>) {
    if let Some(claim) = claim {
        claim.release().await;
    }
}

/// Run `write`, a write at `scope`, while the scope's Environment exists:
/// a value at an Environment scope lives only while its Environment does
/// (git-bug 52964b4). The check and the write hold the Environment name's
/// claim, which a delete and a Duplicate take too, so neither can
/// interleave (git-bug 1a81c63); it is released before this returns. A
/// scope with no Environment just runs `write`. `what` ends the 409 for a
/// missing Environment: "create it before {what}".
pub(crate) async fn while_environment_exists<T>(
    governance: Option<&dyn scarab_project::EnvironmentGovernanceStore>,
    environments: Option<&dyn scarab_project::OrgEnvironmentStore>,
    scope: &scarab_secrets::SecretScope,
    what: &str,
    write: impl std::future::Future<Output = Result<T, ApiError>>,
) -> Result<T, ApiError> {
    let Some((org, environment)) = scope.environment() else {
        return write.await;
    };
    let claim = match governance {
        Some(governance) => Some(
            governance
                .claim_environment_name(org, environment)
                .await?
                .ok_or_else(|| {
                    ApiError::Conflict(format!(
                        "environment `{environment}` is being changed (created, duplicated or \
                         deleted); try again"
                    ))
                })?,
        ),
        None => None,
    };
    let written = async {
        if let Some(envs) = environments {
            if envs.get_org_environment(org, environment).await?.is_none() {
                return Err(ApiError::Conflict(format!(
                    "environment `{environment}` does not exist in `{org}`: create it before \
                     {what}"
                )));
            }
        }
        write.await
    }
    .await;
    release_claim(claim).await;
    written
}

/// An org-level Environment in its minimal shape (MMP step 1).
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgEnvironmentDto {
    /// The Environment's id (`en` + 24 characters of `a-z2-7`): given when
    /// it is created, never changed, and new for an Environment created
    /// again under an old name. The Environment a cloud identity's
    /// credential names.
    pub id: String,
    pub org: String,
    /// The key pipeline YAML uses. Fixed once created.
    pub name: String,
    /// What people see in place of the name; `null` shows the name.
    pub display_name: Option<String>,
    pub description: String,
    /// The baseline every Project's Deploy Runs obey. Read-only here:
    /// written through `…/protection`, never by the whole-Environment PUT.
    pub protection: EnvironmentProtectionRulesDto,
    /// `protection.approvers`, one for one: whether each is a person or a
    /// group, its name, and how many people it stands for. Beside the rules,
    /// so `protection` can be sent back as it is.
    pub approver_details: Vec<ApproverDto>,
    /// Which Projects may deploy here. Read-only here: written through
    /// `…/eligibility`.
    pub eligibility: EnvironmentEligibilityDto,
    /// Set when the Helm chart owns the Environment: every write of it is
    /// refused (409), except a Project's overlay. Absent when the org's
    /// admins manage it here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed_by_chart: Option<ManagedByChartDto>,
    /// Unix-ms.
    pub created_at: i64,
    /// Unix-ms.
    pub updated_at: i64,
    /// Who last wrote it (a Principal's handle).
    pub updated_by: String,
}

impl From<&OrgEnvironment> for OrgEnvironmentDto {
    fn from(e: &OrgEnvironment) -> Self {
        Self {
            id: e.id.to_string(),
            org: e.org.clone(),
            name: e.name.clone(),
            display_name: e.display_name.clone(),
            description: e.description.clone(),
            protection: (&e.protection).into(),
            approver_details: Vec::new(),
            eligibility: (&e.eligibility).into(),
            managed_by_chart: None,
            created_at: e.created_at,
            updated_at: e.updated_at,
            updated_by: e.updated_by.clone(),
        }
    }
}

/// `PUT /v1/orgs/{org}/environments/{env}`: the whole Environment, replaced.
/// An omitted optional field takes its default — it does not keep the stored
/// value. Unknown fields are refused, so a misspelt field — or a removed one
/// (`deployment_deadline_ms`, `deployment_sources`) — is a 4xx rather
/// than silently ignored.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutOrgEnvironmentRequest {
    /// What people see in place of the name. Omitted, empty or blank shows
    /// the name. Changing it never needs a step-up: the name, which pipelines
    /// and cloud trust policies refer to, stays.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Free text; omitted = empty.
    #[serde(default)]
    pub description: Option<String>,
}

/// Protection rules as one layer holds them — an Environment's baseline or a
/// Project's overlay.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnvironmentProtectionRulesDto {
    /// Principal handles (stored as ids). Every one must approve
    /// (AND), unless the baseline's `approval_gate.required_approvals` says
    /// how many of its own must.
    pub approvers: Vec<String>,
    /// Ref globs a deploy's symbolic ref must match; empty = any ref.
    pub allowed_refs: Vec<String>,
    /// Seconds: a minimum wait on the Environment approval gate, counted on
    /// the gate's wait clock. It does nothing where the
    /// effective approvers are empty; a client shows that from `approvers`
    /// (here, or `effective.approvers` for a Project).
    pub wait_timer_s: u32,
    /// A human dispatch must carry a reason.
    pub require_reason: bool,
    /// The Environment approval gate's settings. Present on a
    /// baseline only: an overlay has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_gate: Option<ApprovalGateRulesDto>,
}

impl From<&EnvironmentProtectionRules> for EnvironmentProtectionRulesDto {
    /// A baseline's rules, approval gate settings included.
    fn from(r: &EnvironmentProtectionRules) -> Self {
        Self {
            approval_gate: Some((&r.approval_gate).into()),
            ..Self::overlay(r)
        }
    }
}

impl EnvironmentProtectionRulesDto {
    /// An overlay's rules: the four it has, no approval gate settings.
    pub(crate) fn overlay(r: &EnvironmentProtectionRules) -> Self {
        Self {
            approvers: r.approvers.clone(),
            allowed_refs: r.allowed_refs.clone(),
            wait_timer_s: r.wait_timer_s,
            require_reason: r.require_reason,
            approval_gate: None,
        }
    }
}

/// What Run creation does when a Step that uses the Environment's authority
/// has no `manual` gate upstream.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MissingGateModeDto {
    /// Add one Environment approval gate in front of those Steps.
    #[default]
    Add,
    /// Refuse the Run, naming the Steps and the YAML to add.
    Refuse,
}

impl From<MissingGateMode> for MissingGateModeDto {
    fn from(m: MissingGateMode) -> Self {
        match m {
            MissingGateMode::Add => Self::Add,
            MissingGateMode::Refuse => Self::Refuse,
        }
    }
}

impl From<MissingGateModeDto> for MissingGateMode {
    fn from(m: MissingGateModeDto) -> Self {
        match m {
            MissingGateModeDto::Add => Self::Add,
            MissingGateModeDto::Refuse => Self::Refuse,
        }
    }
}

/// Whether a newer Run of a `replace-waiting` concurrency group may replace
/// a Run of the Environment that has not started deploying.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReplaceWaitingRunsDto {
    /// It may.
    #[default]
    Allow,
    /// It may not: the newer Run waits its turn.
    Refuse,
}

impl From<scarab_project::ReplaceWaitingRuns> for ReplaceWaitingRunsDto {
    fn from(m: scarab_project::ReplaceWaitingRuns) -> Self {
        match m {
            scarab_project::ReplaceWaitingRuns::Allow => Self::Allow,
            scarab_project::ReplaceWaitingRuns::Refuse => Self::Refuse,
        }
    }
}

impl From<ReplaceWaitingRunsDto> for scarab_project::ReplaceWaitingRuns {
    fn from(m: ReplaceWaitingRunsDto) -> Self {
        match m {
            ReplaceWaitingRunsDto::Allow => Self::Allow,
            ReplaceWaitingRunsDto::Refuse => Self::Refuse,
        }
    }
}

/// Whether whoever started a Run, or reran it up to the gate, counts as an
/// approver of it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SelfApprovalSettingDto {
    /// They do, like any other approver.
    #[default]
    Allow,
    /// Their approval does not count. `unknown_starter` says what a Run needs
    /// whose starter Scarab does not know.
    Refuse,
}

impl From<scarab_project::SelfApproval> for SelfApprovalSettingDto {
    fn from(m: scarab_project::SelfApproval) -> Self {
        match m {
            scarab_project::SelfApproval::Allow => Self::Allow,
            scarab_project::SelfApproval::Refuse => Self::Refuse,
        }
    }
}

impl From<SelfApprovalSettingDto> for scarab_project::SelfApproval {
    fn from(m: SelfApprovalSettingDto) -> Self {
        match m {
            SelfApprovalSettingDto::Allow => Self::Allow,
            SelfApprovalSettingDto::Refuse => Self::Refuse,
        }
    }
}

/// What a Run needs when Scarab does not know who started it, where
/// `self_approval` is `refuse`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UnknownStarterDto {
    /// The approvals of at least two different people, so that one of them is
    /// not the starter.
    #[default]
    TwoApprovals,
    /// The approvals the Environment asks for anyway. Whoever started the Run
    /// may then be the one who approves it.
    UsualApprovals,
}

impl From<scarab_project::UnknownStarter> for UnknownStarterDto {
    fn from(m: scarab_project::UnknownStarter) -> Self {
        match m {
            scarab_project::UnknownStarter::TwoApprovals => Self::TwoApprovals,
            scarab_project::UnknownStarter::UsualApprovals => Self::UsualApprovals,
        }
    }
}

impl From<UnknownStarterDto> for scarab_project::UnknownStarter {
    fn from(m: UnknownStarterDto) -> Self {
        match m {
            UnknownStarterDto::TwoApprovals => Self::TwoApprovals,
            UnknownStarterDto::UsualApprovals => Self::UsualApprovals,
        }
    }
}

/// An Environment's settings for its Environment approval gate: the `manual` gate that has a Step using the Environment's
/// authority after it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ApprovalGateRulesDto {
    /// `add` (default) or `refuse`.
    pub missing_gate_mode: MissingGateModeDto,
    /// Seconds before the gate the Environment adds expires; absent = it
    /// waits until approved or rejected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added_gate_expiry_s: Option<u32>,
    /// How many of the baseline's approvers must approve; absent = every
    /// one. A Project overlay's approvers are each required as well.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub required_approvals: Option<u32>,
    /// Seconds an approval stays good for: a Step that uses the
    /// Environment's authority is refused at launch once its approval gate
    /// released longer ago than this. Default 86400 (24 hours).
    pub max_approval_age_s: u32,
    /// `allow` (default) or `refuse`: whether a newer Run of a
    /// `replace-waiting` concurrency group may replace a Run of this
    /// Environment that has not started deploying.
    pub replace_waiting_runs: ReplaceWaitingRunsDto,
    /// `allow` (default) or `refuse`: whether whoever started a Run counts as
    /// an approver of it.
    pub self_approval: SelfApprovalSettingDto,
    /// `two_approvals` (default) or `usual_approvals`: what a Run needs when
    /// Scarab does not know who started it. It matters only where
    /// `self_approval` is `refuse`.
    pub unknown_starter: UnknownStarterDto,
}

impl From<&scarab_project::ApprovalGateRules> for ApprovalGateRulesDto {
    fn from(r: &scarab_project::ApprovalGateRules) -> Self {
        Self {
            missing_gate_mode: r.missing_gate.into(),
            added_gate_expiry_s: r.added_gate_expiry_s,
            required_approvals: r.required_approvals,
            max_approval_age_s: r.max_approval_age_s,
            replace_waiting_runs: r.replace_waiting_runs.into(),
            self_approval: r.self_approval.into(),
            unknown_starter: r.unknown_starter.into(),
        }
    }
}

/// The rules admission enforces for one Project in one Environment: the
/// baseline merged with the Project's overlay, computed by the
/// server so no client re-implements the merge.
#[derive(Debug, Serialize, ToSchema)]
pub struct EffectiveProtectionDto {
    /// Baseline approvers, then the overlay's not already listed — all required.
    pub approvers: Vec<String>,
    /// One list per layer (baseline first, then overlay): a ref must match
    /// **every** non-empty layer. Never pre-intersected — `[main]` and
    /// `[tags/*]` intersect to `[]`, which would read as "any ref".
    pub allowed_ref_layers: Vec<Vec<String>>,
    /// The longer of the two layers' wait timers. It does nothing when
    /// `approvers` is empty.
    pub wait_timer_s: u32,
    pub require_reason: bool,
    /// The baseline's approval gate settings.
    pub approval_gate: ApprovalGateRulesDto,
}

impl From<&EffectiveProtection> for EffectiveProtectionDto {
    fn from(e: &EffectiveProtection) -> Self {
        Self {
            approvers: e.approvers.clone(),
            allowed_ref_layers: e.allowed_refs.layers().to_vec(),
            wait_timer_s: e.wait_timer_s,
            require_reason: e.require_reason,
            approval_gate: (&e.approval_gate).into(),
        }
    }
}

/// One entry of a privilege whitelist.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageGrantDto {
    /// `sha256:…` — the digest a step's image must be pinned to
    /// (`repo@sha256:…`). Matched exactly.
    pub image_digest: String,
    /// May run as a privileged container.
    #[serde(default)]
    pub privileged: bool,
    /// The Linux capabilities it may add.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl From<&ImageGrant> for ImageGrantDto {
    fn from(g: &ImageGrant) -> Self {
        Self {
            image_digest: g.image_digest.clone(),
            privileged: g.privileged,
            capabilities: g.capabilities.clone(),
        }
    }
}

/// The privileges one Project holds within one Environment.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnvironmentProjectPrivilegeGrantDto {
    pub privileged_images: Vec<ImageGrantDto>,
    pub permit_k8s_overlay: bool,
}

impl From<&EnvironmentProjectPrivilegeGrant> for EnvironmentProjectPrivilegeGrantDto {
    fn from(g: &EnvironmentProjectPrivilegeGrant) -> Self {
        Self {
            privileged_images: g.privileged_images.iter().map(Into::into).collect(),
            permit_k8s_overlay: g.permit_k8s_overlay,
        }
    }
}

/// An org-level Environment as one Project sees it: the read
/// model behind `GET /v1/repos/{org}/{repo}/environments`, which once
/// returned the repo's own per-repo environments.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectEnvironmentDto {
    pub name: String,
    /// What people see in place of the name; `null` shows the name.
    pub display_name: Option<String>,
    /// Whether this Project may deploy here now (EnvironmentProjectEligibility).
    /// `false` only for an Environment the Project still holds an overlay or
    /// grant in after an admin made it ineligible.
    pub eligible: bool,
    /// The Environment's baseline, set by an org admin.
    pub baseline: EnvironmentProtectionRulesDto,
    /// This Project's tighten-only overlay, if it has one.
    pub overlay: Option<EnvironmentProtectionRulesDto>,
    /// The overlay's entity tag, for `If-Match` on its PUT; `null` with no
    /// overlay (send `If-None-Match: *` to create one).
    pub overlay_etag: Option<String>,
    /// What admission enforces: the baseline merged with the overlay.
    pub effective: EffectiveProtectionDto,
    /// `effective.approvers`, one for one: whether each is a person or a
    /// group, its name, and how many people it stands for. Every approver of
    /// the baseline and of the overlay is among them.
    pub approver_details: Vec<ApproverDto>,
    /// This Project's privileges here, if an admin granted any.
    pub privilege_grant: Option<EnvironmentProjectPrivilegeGrantDto>,
}

impl From<&DeployGovernance> for ProjectEnvironmentDto {
    fn from(g: &DeployGovernance) -> Self {
        Self {
            name: g.environment.name.clone(),
            display_name: g.environment.display_name.clone(),
            eligible: g.eligible,
            baseline: (&g.environment.protection).into(),
            overlay: g
                .overlay
                .as_ref()
                .map(|o| EnvironmentProtectionRulesDto::overlay(&o.rules)),
            overlay_etag: g.overlay.as_ref().map(governance::overlay_etag),
            effective: (&g.effective_protection()).into(),
            approver_details: Vec::new(),
            privilege_grant: g.privilege_grant.as_ref().map(Into::into),
        }
    }
}

/// The org's Environments, by name. Read on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments",
    params(("org" = String, Path, description = "org")),
    summary = "List an org's Environments",
    responses(
        (status = 200, body = [OrgEnvironmentDto]),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "org Environments not configured")
    )
)]
pub(crate) async fn list_org_environments(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<OrgEnvironmentDto>>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    let environments = store.list_org_environments(&org).await?;
    let items = chart(&st).of_org(&org).await?;
    let mut dtos: Vec<OrgEnvironmentDto> = Vec::with_capacity(environments.len());
    for e in &environments {
        dtos.push(environment_dto(&st, &items, e).await?);
    }
    Ok(Json(st.approvers().shown(&org, dtos, true).await))
}

/// One Environment. Read on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    summary = "One org Environment",
    responses(
        (status = 200, body = OrgEnvironmentDto, headers(
            ("ETag" = String, description = "the Environment's entity tag, for `If-Match` on its PUT")
        )),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn get_org_environment(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
) -> Result<(HeaderMap, Json<OrgEnvironmentDto>), ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    let environment = store
        .get_org_environment(&org, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    let dto = shown_environment(&st, &environment).await?;
    Ok((etag_header(&environment), Json(dto)))
}

/// What the Helm chart owns.
fn chart(st: &GovernState) -> ChartItems<'_> {
    ChartItems::new(&st.chart_items, &st.identities)
}

/// A new Environment's id, from the OS RNG.
pub(crate) fn new_environment_id() -> EnvironmentId {
    let mut bytes = [0u8; scarab_project::ENVIRONMENT_ID_RANDOM_CHARS];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    EnvironmentId::from_random_bytes(bytes)
}

/// `e` with what the chart's records say of it, its people not named yet.
async fn environment_dto(
    st: &GovernState,
    items: &OrgChartItems,
    e: &OrgEnvironment,
) -> Result<OrgEnvironmentDto, ApiError> {
    let mut dto: OrgEnvironmentDto = e.into();
    dto.managed_by_chart = chart(st)
        .environment(items, &e.org, &e.name, &e.protection.approvers)
        .await?;
    Ok(dto)
}

/// `e` as an answer to someone who may read its org.
async fn shown_environment(
    st: &GovernState,
    e: &OrgEnvironment,
) -> Result<OrgEnvironmentDto, ApiError> {
    let items = chart(st).of_org(&e.org).await?;
    let dto = environment_dto(st, &items, e).await?;
    Ok(st.approvers().shown(&e.org, dto, true).await)
}

/// The `ETag` response header for `env`.
pub(super) fn etag_header(env: &OrgEnvironment) -> HeaderMap {
    etag_header_of(&env.etag())
}

/// Create or replace an Environment: its display name and description.
/// Administer on the Org
/// (ADR-0071 §7: org admins administer Environments).
///
/// A create takes the same claim on the name a Duplicate holds, and is
/// refused (409) while a Duplicate to that name is in progress: that
/// Duplicate has checked the name is free and may be writing secrets under
/// it, and its cleanup deletes what it wrote by name. A create is also
/// refused (409) while secrets an earlier Environment of the name left are
/// stored, the org's or any Project's. A replace of an existing Environment
/// takes no claim.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/environments/{env}",
    request_body = PutOrgEnvironmentRequest,
    summary = "Create or replace an org Environment",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("If-Match" = Option<String>, Header, description = "replace only the Environment whose `ETag` this is"),
        ("If-None-Match" = Option<String>, Header, description = "`*`: create only")
    ),
    responses(
        (status = 200, body = OrgEnvironmentDto, headers(
            ("ETag" = String, description = "the Environment's entity tag as stored")
        )),
        (status = 400, description = "invalid name, display name or description, an unknown field, or a malformed precondition"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "org Environments not configured"),
        (status = 409, description = "a create while a duplicate to the name is in progress, a create over secrets an earlier environment of the name left, the Helm chart owns the Environment, or a concurrent write won"),
        (status = 412, description = "`If-Match` or `If-None-Match: *` did not hold; reload")
    )
)]
pub(crate) async fn put_org_environment(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    StrictJson(body): StrictJson<PutOrgEnvironmentRequest>,
) -> Result<(HeaderMap, Json<OrgEnvironmentDto>), ApiError> {
    let scope = rbac_scope(&org, None);
    let principal = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let precondition = write_precondition(&headers)?;
    let store = st.org_environments.as_ref().ok_or(ApiError::NotFound)?;
    let now = st.clock.now().await.0;
    let environment = OrgEnvironment {
        // Used only on create; a replace keeps the stored one.
        id: new_environment_id(),
        org,
        name: env,
        display_name: normalize_display_name(body.display_name.as_deref()),
        description: body.description.unwrap_or_default(),
        // Ignored by the store (it keeps or defaults the stored ones): the
        // baseline and the eligibility have their own writes, ADR-0071 §1-2.
        protection: EnvironmentProtectionRules::default(),
        eligibility: EnvironmentProjectEligibility::default(),
        // Used only on create; a replace keeps the stored one.
        created_at: now,
        updated_at: now,
        updated_by: principal.subject,
    };
    environment.validate()?;
    chart(&st)
        .refuse_environment(&environment.org, &environment.name)
        .await?;
    let before = store
        .get_org_environment(&environment.org, &environment.name)
        .await?;
    // A reserved name may not be created; an Environment that already has
    // it (created before the rule) can still be written.
    if let (Err(reserved), None) = (NewOrgEnvironmentName::parse(&environment.name), &before) {
        return Err(ApiError::from(reserved));
    }
    // Saving what is stored writes nothing and leaves no event. A
    // precondition that does not hold is the store's to refuse.
    let same = before.as_ref().filter(|stored| {
        stored.display_name == environment.display_name
            && stored.description == environment.description
            && precondition.holds(Some(&stored.etag()))
    });
    if let Some(stored) = same {
        guard.unchanged("nothing changes");
        let dto: OrgEnvironmentDto = stored.into();
        return Ok((
            etag_header(stored),
            Json(st.approvers().shown(&stored.org, dto, true).await),
        ));
    }
    // Held through the write and released before the answer. Only a create
    // claims: a Duplicate never writes under a name that exists.
    let claim = match st.environment_governance.as_deref() {
        Some(governance) if before.is_none() => {
            let Some(claim) = governance
                .claim_environment_name(&environment.org, &environment.name)
                .await?
            else {
                return Err(ApiError::Conflict(format!(
                    "a duplicate to environment `{}` is in progress; retry when it has finished",
                    environment.name
                )));
            };
            Some(claim)
        }
        _ => None,
    };
    let creating = claim.is_some();
    let stored = async {
        // A create (the claim is held) must not take over secrets an earlier
        // Environment of the name left behind.
        if let (true, Some(secrets)) = (creating, st.secrets.as_deref()) {
            refuse_leftover_secrets(&st, secrets, &environment.org, &environment.name).await?;
        }
        crate::base::orgs::note_org(st.connections.as_deref(), &environment.org).await?;
        store
            .put_org_environment_if(&environment, &precondition)
            .await
            .map_err(ApiError::from)
    }
    .await;
    release_claim(claim).await;
    let stored = stored?;
    let dto: OrgEnvironmentDto = (&stored).into();
    Ok((
        etag_header(&stored),
        Json(st.approvers().shown(&stored.org, dto, true).await),
    ))
}

impl crate::base::people::ShowsPeople for EnvironmentProtectionRulesDto {
    fn refs(&self) -> Vec<&str> {
        self.approvers.iter().map(String::as_str).collect()
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_all(&mut self.approvers);
    }
}

impl crate::base::people::ShowsPeople for EffectiveProtectionDto {
    fn refs(&self) -> Vec<&str> {
        self.approvers.iter().map(String::as_str).collect()
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_all(&mut self.approvers);
    }
}

impl crate::base::people::ShowsPeople for OrgEnvironmentDto {
    fn refs(&self) -> Vec<&str> {
        let mut refs = self.protection.refs();
        refs.push(&self.updated_by);
        refs
    }
    fn show(&mut self, people: &crate::base::people::People) {
        self.approver_details = people.approvers(&self.protection.approvers);
        self.protection.show(people);
        people.show_one(&mut self.updated_by);
    }
}

impl crate::base::people::ShowsPeople for ProjectEnvironmentDto {
    fn refs(&self) -> Vec<&str> {
        let mut refs = self.baseline.refs();
        refs.extend(self.overlay.refs());
        refs.extend(self.effective.refs());
        refs
    }
    fn show(&mut self, people: &crate::base::people::People) {
        self.baseline.show(people);
        self.overlay.show(people);
        self.approver_details = people.approvers(&self.effective.approvers);
        self.effective.show(people);
    }
}
