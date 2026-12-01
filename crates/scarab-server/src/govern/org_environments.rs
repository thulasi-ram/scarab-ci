//! Org-level Environments (ADR-0071): the rules an Environment's protection
//! is written with, checked, and its store's errors as the API answers them.
//! The admin and read API is `api::org_environments`.

use scarab_engine::DbError;
use scarab_project::{EnvironmentNameClaim, EnvironmentProtectionRules, OrgEnvironmentError};

use crate::base::error::ApiError;
use crate::base::orgs::resolve_typed_subject;

/// An [`OrgEnvironmentError`] as the API answers it.
impl From<OrgEnvironmentError> for ApiError {
    fn from(e: OrgEnvironmentError) -> Self {
        match e {
            OrgEnvironmentError::Invalid(m) => ApiError::BadRequest(m),
            OrgEnvironmentError::NotFound { .. } => ApiError::NotFound,
            // ADR-0071 §3, §8: a Project's overlay or grant pins the Environment.
            in_use @ OrgEnvironmentError::InUse(_) => ApiError::Conflict(in_use.to_string()),
            // ADR-0073 §3: a governance change lost to a concurrent one.
            OrgEnvironmentError::Conflict(m) => ApiError::Conflict(m),
            OrgEnvironmentError::PreconditionFailed(m) => ApiError::PreconditionFailed(m),
            OrgEnvironmentError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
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

/// The four rules from a request, checked: no empty entry (an empty
/// approver or ref glob matches nobody, so it is a typo, not a rule), and
/// every approver resolved to the Principal
/// it names (ADR-0069 §3) — exactly what the retired per-repo PUT checked,
/// because approvers are matched by exact string at the gate.
pub(crate) async fn checked_rules(
    identities: Option<&dyn scarab_identity::IdentityStore>,
    approvers: Vec<String>,
    allowed_refs: Vec<String>,
    wait_timer_s: u32,
    require_reason: bool,
) -> Result<EnvironmentProtectionRules, ApiError> {
    checked_rules_with_gate(
        identities,
        approvers,
        allowed_refs,
        wait_timer_s,
        require_reason,
        Default::default(),
    )
    .await
}

/// [`checked_rules`] with the approval gate settings a baseline carries.
pub(crate) async fn checked_rules_with_gate(
    identities: Option<&dyn scarab_identity::IdentityStore>,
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
        let principal = resolve_typed_subject(identities, approver).await?;
        // Two entries that resolve to one Principal are one approval.
        if !resolved.contains(&principal) {
            resolved.push(principal);
        }
    }
    approval_gate.validate(&resolved)?;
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
pub(crate) fn refuse_wait_timer_without_approvers(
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
