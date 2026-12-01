//! What a gate release must meet: the Environment rules at release time, and
//! the refusal of a Step whose library was yanked.
//!
//! The public gate handlers and the Plugin gate routes both call these, so
//! they sit below both.

use crate::base::error::ApiError;
use crate::govern::libraries;
use crate::govern::refusal::Refusal;
use scarab_engine::{DbError, RunId, StepId};

/// The governing Environment's effective rules for releasing a Deploy Run's
/// gate, resolved NOW (ADR-0071 §2-3) — shared by every path that releases a
/// gate by request (`approve_gate`, `release_gate_external`) so neither can
/// drift into "no rules, release".
///
/// Fail-closed: a gate is the last point before the deploy proceeds, so an
/// Environment that no longer exists, or no longer admits this Project, holds
/// it with a 409 whose message starts with `held`. `Ok(None)` = a plain gate
/// (no deploy context) or a hand-built state with no governance store, which
/// releases as it always did.
///
/// Timer gates release inside the engine with no request to hold; the engine
/// asks [`Executor::gate_refusal`](scarab_engine::ports::Executor::gate_refusal)
/// first, and `SecretInjectingExecutor` answers it with the same Environment
/// check, so the gate fails with the reason.
pub(crate) async fn gate_release_governance(
    governance: Option<&dyn scarab_project::EnvironmentGovernanceStore>,
    ctx: Option<&scarab_engine::DeployContext>,
    held: &str,
) -> Result<Option<scarab_project::EffectiveProtection>, ApiError> {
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

/// 409 when `step` of `run` was inlined from a library version yanked in
/// the run's org (ADR-0076 §6), naming the version and the reason after
/// `refused` (what does not happen: "the gate cannot release").
pub(crate) async fn refuse_yanked_step(
    db: &dyn scarab_engine::Db,
    libraries: Option<&dyn scarab_policy::library::LibraryStore>,
    run: &RunId,
    step: &StepId,
    refused: &str,
) -> Result<(), ApiError> {
    match libraries::stored_step_yank_refusal(db, libraries, run, &step.0).await {
        Ok(None) => Ok(()),
        Ok(Some(refusal)) => Err(ApiError::Conflict(format!("{refused}: {refusal}"))),
        Err(e) => Err(ApiError::Db(DbError::Other(e))),
    }
}
