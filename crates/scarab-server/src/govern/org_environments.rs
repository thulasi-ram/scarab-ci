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

/// The rules a request writes, checked: no empty entry (an empty
/// approver or ref glob matches nobody, so it is a typo, not a rule), and
/// every approver resolved to the Principal
/// it names (ADR-0069 §3) — exactly what the retired per-repo PUT checked,
/// because approvers are matched by exact string at the gate. Then the
/// approval gate's settings (a baseline's; an overlay carries the default)
/// against the resolved approvers.
///
/// Last, a wait timer: it is a minimum wait on the Environment approval
/// gate (ADR-0078 §4), so it needs approvers: a non-zero one is refused
/// where the effective approvers, `inherited_approvers` (the baseline's,
/// under an overlay; none for the baseline itself) and the resolved ones,
/// are empty. Stored data from before this check keeps a timer with no
/// approvers; it is read back and does nothing.
pub(crate) async fn checked_rules(
    identities: Option<&dyn scarab_identity::IdentityStore>,
    requested: EnvironmentProtectionRules,
    inherited_approvers: &[String],
) -> Result<EnvironmentProtectionRules, ApiError> {
    let EnvironmentProtectionRules {
        approvers,
        allowed_refs,
        wait_timer_s,
        require_reason,
        approval_gate,
    } = requested;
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
    if wait_timer_s > 0 && inherited_approvers.is_empty() && resolved.is_empty() {
        return Err(ApiError::BadRequest(
            "a wait timer needs approvers: it is a minimum wait on the Environment's approval \
             gate, and an Environment with no approvers has none; add an approver or set the \
             wait timer to 0"
                .into(),
        ));
    }
    Ok(EnvironmentProtectionRules {
        approvers: resolved,
        allowed_refs,
        wait_timer_s,
        require_reason,
        approval_gate,
    })
}
