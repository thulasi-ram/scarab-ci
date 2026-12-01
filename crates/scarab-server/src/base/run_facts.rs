//! Facts read back from a stored Run: what triggered it, whether that was
//! fork code, and the wire names of run and step statuses.

use scarab_engine::{Db, DbError, RunId, RunStatus, StepStatus};

/// The trigger context (`event`) a Run was created from, and its actor, as
/// [`persist_run_from_ir`] recorded them on the Run's event log. Reads only
/// that record ([`JournalStore::run_trigger_record`]), not the whole log: a launch
/// reads it for every Step.
///
/// [`JournalStore::run_trigger_record`]: scarab_engine::stores::JournalStore::run_trigger_record
pub(crate) async fn run_trigger(
    db: &dyn Db,
    run: &RunId,
) -> Result<Option<(serde_json::Value, Option<String>)>, DbError> {
    Ok(db.run_trigger_record(run).await?.and_then(|v| {
        let event = &v["trigger"]["event"];
        event
            .is_object()
            .then(|| (event.clone(), v["actor"].as_str().map(str::to_string)))
    }))
}

/// The trigger a recorded trigger's chain starts from: the trigger itself,
/// or for a follow-up (`upstream`, which builds its upstream Run's commit)
/// the trigger of the Run that started the chain, at most 16 links away.
/// `None` when a link names no upstream Run, an upstream Run recorded no
/// trigger, or the chain is longer (a cycle). Each link is one
/// [`run_trigger`] read.
pub(crate) async fn trigger_chain_root(
    db: &dyn Db,
    trigger: &serde_json::Value,
) -> Result<Option<serde_json::Value>, DbError> {
    let mut trigger = trigger.clone();
    // A chain is a few Runs long; the bound stops a corrupt cycle.
    for _ in 0..16 {
        if trigger["kind"].as_str() != Some("upstream") {
            return Ok(Some(trigger));
        }
        let Some(upstream) = trigger["run"].as_str().filter(|r| !r.is_empty()) else {
            return Ok(None);
        };
        match run_trigger(db, &RunId(upstream.to_string())).await? {
            Some((upstream, _actor)) => trigger = upstream,
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// Whether the trigger a chain starts from ([`trigger_chain_root`]) is fork
/// code (ADR-0086 §9): a pull request, manual or api trigger unless its
/// recorded `fork` is exactly `false`; never a push, tag, release, cron or
/// comment trigger; any other kind always.
pub(crate) fn root_trigger_is_fork_code(root: &serde_json::Value) -> bool {
    match root["kind"].as_str() {
        Some("push" | "tag" | "release" | "cron" | "comment") => false,
        Some("pull_request" | "manual" | "api") => root["fork"].as_bool() != Some(false),
        _ => true,
    }
}

/// Whether a Run's recorded trigger (its [`run_trigger`] event) says it
/// builds fork code (ADR-0086 §9), failing closed:
/// - a pull request, manual or api trigger is fork code unless its recorded
///   `fork` is exactly `false`; a dispatch recorded before the flag was
///   stored has none, so it counts as fork code;
/// - a follow-up (`upstream`) builds its upstream Run's commit, so the chain
///   is followed to the Run that started it, at most 16 links; a link with no
///   upstream Run id, an upstream Run with no recorded trigger, or a longer
///   chain (a cycle) is fork code;
/// - a push, tag, release, cron or comment trigger is not;
/// - any other kind is fork code.
///
/// The step OIDC token reads the same chain but also refuses a comment
/// trigger (`secret_executor::builds_repository_code`).
pub async fn trigger_is_fork_code(
    db: &dyn Db,
    trigger: &serde_json::Value,
) -> Result<bool, DbError> {
    Ok(match trigger_chain_root(db, trigger).await? {
        Some(root) => root_trigger_is_fork_code(&root),
        None => true,
    })
}

pub(crate) fn run_status_name(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::Suspended => "suspended",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::DeadLettered => "dead_lettered",
    }
}

pub(crate) fn step_status_name(s: StepStatus) -> &'static str {
    match s {
        StepStatus::Pending => "pending",
        StepStatus::Ready => "ready",
        StepStatus::Running => "running",
        StepStatus::Succeeded => "succeeded",
        StepStatus::Failed => "failed",
        StepStatus::Skipped => "skipped",
        StepStatus::Cancelled => "cancelled",
    }
}

/// The tenant scope of a run (ADR-0049), if it was stamped at creation.
pub(crate) async fn run_scope(db: &dyn Db, run: &RunId) -> Option<scarab_identity::Scope> {
    db.run_tenant(run)
        .await
        .ok()
        .flatten()
        .map(|(org, name)| scarab_identity::Scope::Project { org, name })
}
