//! Org-level Environments (ADR-0071): the rules an Environment's protection
//! is written with, checked, and its store's errors as the API answers them.
//! The admin and read API is `api::org_environments`.

use scarab_engine::DbError;
use scarab_project::{EnvironmentId, EnvironmentProtectionRules, OrgEnvironmentError};

use crate::base::approvers::Approvers;
use crate::base::error::ApiError;

/// An [`OrgEnvironmentError`] as the API answers it.
impl From<OrgEnvironmentError> for ApiError {
    fn from(e: OrgEnvironmentError) -> Self {
        match e {
            OrgEnvironmentError::Invalid(m) => ApiError::BadRequest(m),
            OrgEnvironmentError::NotFound { .. } => ApiError::NotFound,
            // ADR-0071 §3, §8: a Project's overlay or grant pins the Environment.
            in_use @ OrgEnvironmentError::InUse(_) => ApiError::Conflict(in_use.to_string()),
            owned @ OrgEnvironmentError::OwnedByChart(_) => ApiError::Conflict(owned.to_string()),
            // ADR-0073 §3: a governance change lost to a concurrent one.
            OrgEnvironmentError::Conflict(m) => ApiError::Conflict(m),
            OrgEnvironmentError::PreconditionFailed(m) => ApiError::PreconditionFailed(m),
            OrgEnvironmentError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
    }
}

/// A new Environment's id, from the OS RNG.
pub(crate) fn new_environment_id() -> EnvironmentId {
    let mut bytes = [0u8; scarab_project::ENVIRONMENT_ID_RANDOM_CHARS];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    EnvironmentId::from_random_bytes(bytes)
}

/// The rules a request writes, checked: no empty entry (an empty
/// approver or ref glob matches nobody, so it is a typo, not a rule), and
/// every approver resolved to the Principal it names (ADR-0069 §3), or to a
/// member group of `org` ([`Approvers::checked`]): approvers are matched by
/// exact string at the gate. Then the
/// approval gate's settings (a baseline's; an overlay carries the default)
/// against the resolved approvers.
///
/// Last, a wait timer: it is a minimum wait on the Environment approval
/// gate (ADR-0078 §4), so it needs approvers: a non-zero one is refused
/// where the effective approvers, `inherited_approvers` (the baseline's,
/// under an overlay; none for the baseline itself) and the resolved ones,
/// are empty. Stored data from before this check keeps a timer with no
/// approvers; it is read back and does nothing.
///
/// `stored` is the approver list the rules replace.
pub(crate) async fn checked_rules(
    approvers: Approvers<'_>,
    org: &str,
    requested: EnvironmentProtectionRules,
    inherited_approvers: &[String],
    stored: &[String],
) -> Result<EnvironmentProtectionRules, ApiError> {
    if requested.allowed_refs.iter().any(|r| r.trim().is_empty()) {
        return Err(ApiError::BadRequest(
            "an allowed ref must not be empty".into(),
        ));
    }
    let resolved = approvers.checked(org, &requested.approvers, stored).await?;
    requested.approval_gate.validate(&resolved)?;
    if requested.wait_timer_s > 0 && inherited_approvers.is_empty() && resolved.is_empty() {
        return Err(ApiError::BadRequest(
            "a wait timer needs approvers: it is a minimum wait on the Environment's approval \
             gate, and an Environment with no approvers has none; add an approver or set the \
             wait timer to 0"
                .into(),
        ));
    }
    Ok(EnvironmentProtectionRules {
        approvers: resolved,
        ..requested
    })
}
