//! Whether a gate may release by request now: the governing Environment's
//! rules at release time, and the yank of a library version its Step was
//! inlined from. Also the reason a gate failed by request must give.
//!
//! The public gate handlers and the Plugin gate routes all release and fail
//! gates by request, so this sits below both.

use scarab_engine::{Db, DbError, DeployContext, RunId, StepId};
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
