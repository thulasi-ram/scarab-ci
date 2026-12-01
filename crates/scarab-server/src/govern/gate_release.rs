//! Whether a gate may release by request now: the governing Environment's
//! rules at release time, and the yank of a library version its Step was
//! inlined from. Also whose approval a `manual` gate's wait counts
//! ([`ApprovalRule`]), and the reason a gate failed by request must give.
//!
//! The public gate handlers and the Plugin gate routes all release and fail
//! gates by request, so this sits below both. The dashboard's waiting list
//! reads the same rules, so it lists a gate for the people whose approval
//! the approve route would count.

use scarab_engine::{Db, DbError, DeployContext, RunId, StepId};
use scarab_pipeline::StepSpec;
use scarab_policy::library::LibraryStore;
use scarab_project::{EffectiveProtection, EnvironmentGovernanceStore};

use crate::base::error::ApiError;
use crate::govern::libraries;
use crate::govern::refusal::Refusal;

/// What does not happen when a gate's Step was inlined from a yanked
/// library version.
const YANKED_REFUSED: &str = "the gate cannot release";

/// The checks a release of `step` of `run` by request must pass, made now
/// (ADR-0071 §2-3, ADR-0076 §6). Every path that releases a gate by request
/// (`approve_gate`, `release_gate_external`, a Plugin's release) reads one,
/// so none can drift into "no rules, release". Each caller applies the two
/// results in its own order: a token or Plugin release refuses on the
/// Environment first, while an approval takes the step-up decision from the
/// Environment, refuses a yanked Step before recording, and answers a held
/// Environment only after recording the approval.
///
/// Timer gates release inside the engine with no request to hold; the engine
/// asks [`Executor::gate_refusal`](scarab_engine::ports::Executor::gate_refusal)
/// first, and `SecretInjectingExecutor` answers it with the same Environment
/// check, so the gate fails with the reason.
pub(crate) struct GateRelease {
    /// The governing Environment's effective rules for this release.
    /// Fail-closed: a gate is the last point before the deploy proceeds, so
    /// an Environment that no longer exists, or no longer admits this
    /// Project, holds it with a 409 whose message starts with the caller's
    /// `held`; a store failure is its error. `Ok(None)` = a plain gate (no
    /// deploy context) or a hand-built state with no governance store,
    /// which releases as it always did.
    pub(crate) environment: Result<Option<EffectiveProtection>, ApiError>,
    /// A 409 when the gate's Step was inlined from a library version yanked
    /// in the Run's org, naming the version and the reason after "the gate
    /// cannot release"; a store failure is its error.
    pub(crate) step: Result<(), ApiError>,
}

impl GateRelease {
    /// Both checks for `step` of `run`, the Environment's under `ctx` (the
    /// Run's deploy context), with `held` before an Environment refusal.
    pub(crate) async fn check(
        db: &dyn Db,
        governance: Option<&dyn EnvironmentGovernanceStore>,
        libraries: Option<&dyn LibraryStore>,
        ctx: Option<&DeployContext>,
        run: &RunId,
        step: &StepId,
        held: &str,
    ) -> GateRelease {
        let environment = environment_rules(governance, ctx, held).await;
        let step = match libraries::stored_step_yank_refusal(db, libraries, run, &step.0).await {
            Ok(None) => Ok(()),
            Ok(Some(refusal)) => Err(ApiError::Conflict(format!("{YANKED_REFUSED}: {refusal}"))),
            Err(e) => Err(ApiError::Db(DbError::Other(e))),
        };
        GateRelease { environment, step }
    }
}

/// Whether a `manual` gate is an **Environment approval gate** (ADR-0078
/// §1): its Run is one an Environment governs (`governed`: it has a deploy
/// context) and Run creation marked its stored Step `spec` one. A Step that
/// cannot be read counts as one: fail-closed, the approvers are asked. A
/// Fork Run approval gate never is.
pub(crate) fn is_environment_approval_gate(governed: bool, spec: Option<&StepSpec>) -> bool {
    governed && spec.is_none_or(StepSpec::counts_as_environment_approval_gate)
}

/// Whose approval counts on a `manual` gate's wait, from its kind
/// ([`is_environment_approval_gate`]) and the Environment's rules resolved
/// now ([`GateRelease::environment`]). The approve route decides the
/// step-up and the release from it; the dashboard's waiting list decides
/// whom a wait waits on ([`ApprovalRule::awaits`]).
pub(crate) enum ApprovalRule<'a> {
    /// A plain gate, a Fork Run approval gate, or an Environment approval
    /// gate of an Environment with no approvers: the first approval of a
    /// person with write on the repository releases it.
    Plain,
    /// An Environment approval gate of an Environment with approvers: only
    /// theirs count, as many as its rules need, and each needs a step-up.
    Approvers(&'a EffectiveProtection),
    /// An Environment approval gate whose rules cannot be resolved (the
    /// Environment is gone, no longer admits the Project, or the store
    /// failed): an approval needs a step-up. The approve route records it
    /// and releases no gate of the Run, of any kind, until the rules
    /// resolve; a reject is the way out.
    Held,
}

impl<'a> ApprovalRule<'a> {
    pub(crate) fn of(
        approval_gate: bool,
        environment: &'a Result<Option<EffectiveProtection>, ApiError>,
    ) -> Self {
        match environment {
            _ if !approval_gate => ApprovalRule::Plain,
            Ok(Some(p)) if !p.approvers.is_empty() => ApprovalRule::Approvers(p),
            Ok(_) => ApprovalRule::Plain,
            Err(_) => ApprovalRule::Held,
        }
    }

    /// Whether the wait still waits on `person`'s approval, `given` who
    /// approved it so far, for a person with write on the Run's repository.
    /// The rules' approvers and `given` must be ids
    /// ([`people::canonical_protection`](crate::base::people::canonical_protection),
    /// [`people::canonical_ids`](crate::base::people::canonical_ids)).
    ///
    /// The static part of what the approve route judges: someone who
    /// already approved is not waited on again, nor is someone whose
    /// approval an Environment's rules would not count, nor anyone while the
    /// gate is held. (A plain or Fork Run approval gate of a Run whose
    /// Environment cannot be resolved is held too, though its rule is
    /// [`Plain`](Self::Plain): its caller checks
    /// [`GateRelease::environment`].) What is decided only when an
    /// approval arrives — a `gate.resolve` Policy's `require_approval` or `require_step_up`, the
    /// step-up itself, a token's kind — is not judged here: a person who
    /// passes these checks counts as one the wait waits on.
    pub(crate) fn awaits(&self, given: &[String], person: &str) -> bool {
        match self {
            ApprovalRule::Held => false,
            ApprovalRule::Plain => !given.iter().any(|g| g == person),
            ApprovalRule::Approvers(p) => p.awaits_approval_of(given, person),
        }
    }

    /// How many of `given` count toward [`needed`](Self::needed): every
    /// one on a plain gate; on an Environment approval gate with approvers,
    /// the ones its rules count
    /// ([`approvals_counted`](EffectiveProtection::approvals_counted)), so
    /// an approval from anyone else is recorded and counts for nothing.
    pub(crate) fn counted(&self, given: &[String]) -> usize {
        match self {
            ApprovalRule::Approvers(p) => p.approvals_counted(given),
            ApprovalRule::Plain | ApprovalRule::Held => given.len(),
        }
    }

    /// How many approvals release the gate: the Environment's rules for
    /// one with approvers, else 1. `None` while the gate is held.
    pub(crate) fn needed(&self) -> Option<usize> {
        match self {
            ApprovalRule::Plain => Some(1),
            ApprovalRule::Approvers(p) => Some(p.approvals_needed()),
            ApprovalRule::Held => None,
        }
    }
}

/// [`GateRelease::environment`]: the Run's Environment's effective rules
/// for its Project, resolved now.
async fn environment_rules(
    governance: Option<&dyn EnvironmentGovernanceStore>,
    ctx: Option<&DeployContext>,
    held: &str,
) -> Result<Option<EffectiveProtection>, ApiError> {
    let (Some(c), Some(store)) = (ctx, governance) else {
        return Ok(None);
    };
    let governance = store
        .deploy_governance(&c.org, &c.project, &c.environment)
        .await?;
    match governance {
        None => Err(ApiError::Conflict(format!(
            "{held}: {}",
            Refusal::UnknownEnvironment {
                org: &c.org,
                project: &c.project,
                environment: &c.environment,
            }
        ))),
        Some(g) if !g.eligible => Err(ApiError::Conflict(format!(
            "{held}: {}",
            Refusal::NotEligible {
                org: &c.org,
                project: &c.project,
                environment: &c.environment,
            }
        ))),
        Some(g) => Ok(Some(g.effective_protection())),
    }
}

/// The longest gate-reject reason accepted, in bytes (after trimming).
const GATE_REJECT_REASON_MAX_BYTES: usize = 1024;

/// A reject reason, trimmed and bounded (1..=1024 bytes), or a 400. A NUL
/// is refused too: Postgres cannot store it, so it would fail the write.
pub(crate) fn gate_reject_reason(reason: &str) -> Result<&str, ApiError> {
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > GATE_REJECT_REASON_MAX_BYTES {
        return Err(ApiError::BadRequest(format!(
            "reason is required: 1 to {GATE_REJECT_REASON_MAX_BYTES} bytes"
        )));
    }
    if reason.contains('\0') {
        return Err(ApiError::BadRequest(
            "reason contains a NUL character".into(),
        ));
    }
    Ok(reason)
}
