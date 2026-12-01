//! What a gate release must meet: the reject reason, the Environment rules
//! at release time, and the refusal of a Step whose library was yanked. Also
//! the refusal sentences admission and a gate release both use.
//!
//! The public gate handlers and the Plugin gate routes both call these, so
//! they sit below both.

use scarab_engine::{DbError, RunId, StepId};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::base::error::ApiError;
use crate::govern::{libraries, org_environments};

pub(crate) fn event_field_message(messages: &[String]) -> String {
    format!(
        "this Run reads a trigger value it cannot use: {}",
        messages.join("; ")
    )
}

pub(crate) fn forge_token_message(messages: &[String]) -> String {
    format!(
        "this Run asks for a forge credential it may not have: {}",
        messages.join("; ")
    )
}

pub(crate) fn sandbox_message(messages: &[String]) -> String {
    format!(
        "this Run asks for a sandbox it may not have: {}",
        messages.join("; ")
    )
}

pub(crate) fn library_yanked_message(messages: &[String]) -> String {
    format!("this Run uses a yanked library: {}", messages.join("; "))
}

pub(crate) fn policy_denied_message(decision_id: &str, messages: &[String]) -> String {
    format!(
        "a run.create Policy refused this Run (decision {decision_id}): {}",
        messages.join("; ")
    )
}

pub(crate) fn unknown_environment_message(org: &str, project: &str, environment: &str) -> String {
    format!(
        "environment `{environment}` does not exist in org `{org}`: an org admin must create \
         it and make `{project}` eligible for `{environment}` (ADR-0071)"
    )
}

pub(crate) fn not_eligible_message(org: &str, project: &str, environment: &str) -> String {
    format!(
        "project `{project}` may not deploy to environment `{environment}` in org `{org}`: an \
         org admin must make `{project}` eligible for `{environment}` (ADR-0071)"
    )
}

/// `POST /v1/runs/{id}/gates/{step}/reject` body: why the gate is failed.
#[derive(Debug, Deserialize, ToSchema)]
pub struct RejectGateRequest {
    /// The human reason, journalled on the gate's verdict and its Attempt.
    /// Required: 1 to 1024 bytes once trimmed.
    pub reason: String,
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
        .await
        .map_err(org_environments::org_environment_api_error)?;
    match governance {
        None => Err(ApiError::Conflict(format!(
            "{held}: {}",
            unknown_environment_message(&c.org, &c.project, &c.environment)
        ))),
        Some(g) if !g.eligible => Err(ApiError::Conflict(format!(
            "{held}: {}",
            not_eligible_message(&c.org, &c.project, &c.environment)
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
