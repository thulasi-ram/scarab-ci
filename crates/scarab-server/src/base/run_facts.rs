//! Facts read back from a stored Run: what triggered it, whether that was
//! fork code, whether it builds the repository's own code, and the wire
//! names of run and step statuses.

use scarab_engine::{Db, DbError, RunId, RunStatus, StepStatus};

/// The field of a Run's trigger record that says who asked for the Run, as
/// ids (ADR 0112). Only the count of approvals reads it.
pub(crate) const ASKED_BY: &str = "asked_by";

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
/// [`own_code_run`] reads the same chain but also refuses a comment
/// trigger ([`builds_repository_code`]).
pub async fn trigger_is_fork_code(
    db: &dyn Db,
    trigger: &serde_json::Value,
) -> Result<bool, DbError> {
    Ok(match trigger_chain_root(db, trigger).await? {
        Some(root) => root_trigger_is_fork_code(&root),
        None => true,
    })
}

/// A Run bound to no Environment that builds the repository's own code
/// ([`own_code_run`]): its tenant and the symbolic ref it runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OwnCodeRun {
    pub(crate) org: String,
    pub(crate) project: String,
    /// The ref as [`trigger_protection_ref`] gives it.
    pub(crate) git_ref: String,
}

/// Why a Run is not one [`own_code_run`] admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotOwnCode {
    /// The Run has no tenant.
    NoTenant,
    /// The Run recorded no trigger.
    NoTrigger,
    /// A comment started the Run: it names no code of its own.
    Comment,
    /// The Run names no branch or tag (or names `HEAD`).
    NoRef,
    /// The Run builds fork code, or may: a fork's pull request, a dispatch
    /// that recorded no fork flag, a follow-up of such a Run, or a chain
    /// that cannot be followed.
    ForkCode,
}

/// Whether a Step of Run `run`, bound to no Environment, may act as the
/// repository: the rules a cloud identity in a Run with no Environment uses
/// (ADR-0090). Fails closed: a Run with no tenant, no recorded
/// `trigger`, a comment trigger, a ref that is unknown or `HEAD`, or one that
/// is fork code or may be ([`builds_repository_code`]) is [`NotOwnCode`]. A
/// failed read of the tenant or of an upstream Run's trigger is an error.
pub(crate) async fn own_code_run(
    db: &dyn Db,
    run: &RunId,
    trigger: Option<&serde_json::Value>,
) -> Result<Result<OwnCodeRun, NotOwnCode>, String> {
    let Some((org, project)) = db
        .run_tenant(run)
        .await
        .map_err(|e| format!("reading the Run's tenant: {e}"))?
    else {
        return Ok(Err(NotOwnCode::NoTenant));
    };
    Ok(own_code(db, trigger).await?.map(|git_ref| OwnCodeRun {
        org,
        project,
        git_ref,
    }))
}

/// Whether a Run that `trigger` started may have a cloud identity usable
/// before approval (ADR 0107) with nobody having approved it: the rules a Run
/// with no Environment has ([`own_code_run`]), on a named ref, so not one
/// dispatched at a bare commit. Run creation, each launch and each refresh ask
/// here.
pub(crate) async fn may_skip_approval(
    db: &dyn Db,
    trigger: Option<&serde_json::Value>,
) -> Result<bool, String> {
    let own_code = own_code(db, trigger).await?;
    Ok(own_code.is_ok_and(|git_ref| git_ref.starts_with("refs/")))
}

/// The ref a Run runs on when its recorded `trigger` builds the repository's
/// own code ([`own_code_run`]), or why it does not.
async fn own_code(
    db: &dyn Db,
    trigger: Option<&serde_json::Value>,
) -> Result<Result<String, NotOwnCode>, String> {
    let Some(trigger) = trigger else {
        return Ok(Err(NotOwnCode::NoTrigger));
    };
    if trigger["kind"].as_str() == Some("comment") {
        return Ok(Err(NotOwnCode::Comment));
    }
    let Some(git_ref) = trigger_protection_ref(trigger) else {
        return Ok(Err(NotOwnCode::NoRef));
    };
    if !builds_repository_code(db, trigger)
        .await
        .map_err(|e| format!("reading the Run's upstream chain: {e}"))?
    {
        return Ok(Err(NotOwnCode::ForkCode));
    }
    Ok(Ok(git_ref))
}

/// The symbolic ref a recorded trigger runs on, as `Event::protection_ref`
/// gives it at Run creation: the branch or tag ref, `refs/pull/<n>/head` for
/// a pull request. `None` for a comment, an unknown kind, an empty ref,
/// `HEAD` (the ref a Run with no ref of its own falls back to) and
/// `refs/heads/HEAD` (a dispatch at `HEAD`, recorded as a branch name; it
/// names no branch).
fn trigger_protection_ref(trigger: &serde_json::Value) -> Option<String> {
    let field = |name: &str| trigger[name].as_str().filter(|v| !v.is_empty());
    let git_ref = match trigger["kind"].as_str()? {
        "push" | "tag" | "manual" | "api" | "cron" | "upstream" => field("ref")?.to_string(),
        "release" => format!("refs/tags/{}", field("tag")?),
        "pull_request" => format!("refs/pull/{}/head", trigger["number"].as_u64()?),
        _ => return None,
    };
    (git_ref != "HEAD" && git_ref != "refs/heads/HEAD").then_some(git_ref)
}

/// Whether a recorded trigger says its Run builds the repository's own code
/// (ADR-0086 §9). A push, tag, release or cron trigger does. A pull request,
/// manual or api trigger does only when its recorded `fork` is `false`; a
/// dispatch recorded before the flag was stored has none, so it counts as
/// fork code. A follow-up (`upstream`) builds its upstream Run's commit, so
/// the chain is followed to the Run that started it ([`trigger_chain_root`]).
/// Anything else does not, a comment trigger included: unlike
/// [`trigger_is_fork_code`], which counts a comment as the repository's own
/// code for follow-ups and the forge token, only a trigger that names the
/// code it builds counts.
pub(crate) async fn builds_repository_code(
    db: &dyn Db,
    trigger: &serde_json::Value,
) -> Result<bool, DbError> {
    Ok(match trigger_chain_root(db, trigger).await? {
        Some(root) => root["kind"].as_str() != Some("comment") && !root_trigger_is_fork_code(&root),
        None => false,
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
