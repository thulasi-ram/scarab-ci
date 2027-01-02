//! Changing a Run after it started: rerun and retry of a Step, the rerun
//! plan, pinning its Workspace Snapshots, and cancel.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_engine::{DbError, RearmKind, RearmRequest, RerunError, RunId, StepId};
use scarab_identity::Action;
use scarab_project::WritePrecondition;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::runs::read::{rerun_etag, snapshot_retention_dto, SnapshotRetentionDto};
use crate::auth::{authorize_scoped, authorize_scoped_caller};
use crate::base::error::ApiError;
use crate::base::people;
use crate::base::run_facts::run_scope;
use crate::base::write_headers::etag::write_precondition;
use crate::exec::retention;
use crate::state::AppState;

/// Refuse a body on a route that reads none (rerun, retry, cancel): options
/// a client sends are refused, not ignored (flow audit 0.14.0 L4). An empty
/// body and any JSON that reads as `{}` or `null` (`{ }`, `{\n}`) are taken,
/// as clients send them (pre-release review 0.14.0 A6). Called after the
/// caller is authorized, so a caller with no credential is 401 either way.
fn refuse_body(body: &axum::body::Bytes) -> Result<(), ApiError> {
    if body.trim_ascii().is_empty() {
        return Ok(());
    }
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Null) => Ok(()),
        Ok(serde_json::Value::Object(fields)) if fields.is_empty() => Ok(()),
        _ => Err(ApiError::BadRequest(
            "this route takes no body; send none".to_string(),
        )),
    }
}

/// Map a rerun/retry outcome to the API's error space (the success half rides
/// through untouched — the POST handlers return the **executed plan** as their
/// `202` body, git-bug 4afaa3e). `404` for an unknown step; `409` when the
/// request conflicts with the step's state (ADR-0056 amendment: rerunning a step
/// whose dependency has not succeeded, or retrying a non-failed step), or the
/// Run kept changing under every plan (git-bug 05a9dc5). `412` when the Run
/// was changed since the caller read it (git-bug 1fc77ae). Generic
/// so the error mapping is never forked per handler.
pub(crate) fn rerun_outcome<T>(res: Result<T, RerunError>) -> Result<T, ApiError> {
    match res {
        Ok(v) => Ok(v),
        Err(RerunError::StepNotFound(_)) => Err(ApiError::NotFound),
        Err(e @ RerunError::FileExpired { .. }) => Err(file_expired(e)),
        Err(e @ RerunError::SecretInputExpired { .. }) => Err(secret_expired(e)),
        Err(e @ RerunError::SecretInputByApp { .. }) => Err(ApiError::Denied(e.to_string())),
        Err(e @ RerunError::DependencyNotSatisfied { .. }) => {
            Err(ApiError::Conflict(e.to_string()))
        }
        Err(e @ RerunError::NotFailed { .. }) => Err(ApiError::Conflict(e.to_string())),
        Err(e @ RerunError::ChangedSinceRead) => Err(ApiError::PreconditionFailed(e.to_string())),
        Err(
            e @ (RerunError::CreationUnfinished
            | RerunError::Replaced(_)
            | RerunError::GuardedOff(_)
            | RerunError::BehindGuardedOff { .. }
            | RerunError::BehindSkippedByCondition { .. }
            | RerunError::AskAnywayNotManual(_)
            | RerunError::NotSkippedByCondition(_)
            | RerunError::ServicesTornDown { .. }
            | RerunError::Contended),
        ) => Err(ApiError::Conflict(e.to_string())),
        // Gate-approval-only variants (never produced by rerun/retry); mapped to
        // 409 for exhaustiveness.
        Err(
            e @ (RerunError::NotAManualGate(_)
            | RerunError::GateNotPending { .. }
            | RerunError::GateNotReached { .. }
            | RerunError::NotARejectableGate(_)
            | RerunError::StaleWait { .. }),
        ) => Err(ApiError::Conflict(e.to_string())),
        Err(RerunError::Db(e)) => Err(e.into()),
    }
}

/// The `code` of the 409 a Rerun, a Retry, ask anyway or the plan preview
/// answers when a file the Run took has expired
/// ([`RerunError::FileExpired`]): the client offers a new Run instead.
pub const RERUN_FILE_EXPIRED: &str = "file_expired";

/// The `code` of the 409 they answer when a Step that would run again names a
/// secret input whose value was deleted
/// ([`RerunError::SecretInputExpired`]).
pub const RERUN_SECRET_EXPIRED: &str = "secret_expired";

/// [`RerunError::SecretInputExpired`] as its coded 409.
fn secret_expired(e: RerunError) -> ApiError {
    ApiError::Coded {
        status: StatusCode::CONFLICT,
        code: RERUN_SECRET_EXPIRED,
        message: e.to_string(),
    }
}

/// [`RerunError::FileExpired`] as its coded 409.
fn file_expired(e: RerunError) -> ApiError {
    ApiError::Coded {
        status: StatusCode::CONFLICT,
        code: RERUN_FILE_EXPIRED,
        message: e.to_string(),
    }
}

/// The intervention counts a Rerun, a Retry or ask anyway accepts the Run
/// at, from its `If-Match`: a list of the tags `GET /v1/runs/{id}` answers
/// as `rerun_etag`. `None` for no header, and for `*`, which holds for any
/// Run there is. A weak tag (`W/"5"`) never matches. A value that is no
/// list of tags, or holds none this server could have given, is 400 rather
/// than no requirement: the request would go unguarded.
fn unchanged_since(headers: &HeaderMap) -> Result<Option<Vec<u64>>, ApiError> {
    let tags = match write_precondition(headers)? {
        WritePrecondition::Any => return Ok(None),
        WritePrecondition::Absent => {
            return Err(ApiError::BadRequest(
                "this route takes no `If-None-Match`".into(),
            ))
        }
        WritePrecondition::Matches(tags) => tags,
    };
    if tags.iter().any(|t| t == "*") {
        return Ok(None);
    }
    let malformed = || {
        ApiError::BadRequest(
            "`If-Match` takes the `rerun_etag` of the Run, quotes included".to_string(),
        )
    };
    let mut counts = Vec::new();
    let mut weak = false;
    for tag in &tags {
        let quoted = tag.strip_prefix("W/").unwrap_or(tag);
        let value = quoted
            .strip_prefix('"')
            .and_then(|t| t.strip_suffix('"'))
            .ok_or_else(malformed)?;
        weak |= tag.starts_with("W/");
        counts.extend(value.parse().ok().filter(|c| &rerun_etag(*c) == tag));
    }
    if counts.is_empty() && !weak {
        return Err(malformed());
    }
    Ok(Some(counts))
}

/// 409 while files of `run` are being deleted early: a new Attempt would borrow them
/// and keep them. The store refuses the change as well, for a deletion that is asked
/// for after this.
async fn refuse_while_files_go(st: &AppState, run: &RunId) -> Result<(), ApiError> {
    let deletions = st.db.run_file_deletions(run).await?;
    if deletions.iter().any(|d| d.finished_at.is_none()) {
        return Err(DbError::RunFilesBeingDeleted.into());
    }
    Ok(())
}

/// What the three POST handlers share. The refusals come in this order:
/// 401/403, 400 (a body, a malformed `If-Match`), 404, 409 for a Run whose
/// creation did not finish, 412, then the 409s of the plan.
async fn rearm_step(
    st: &AppState,
    headers: &HeaderMap,
    run: String,
    step: String,
    body: &axum::body::Bytes,
    kind: RearmKind,
) -> Result<(StatusCode, Json<RerunPlanResponse>), ApiError> {
    let run = RunId(run);
    let scope = run_scope(st.db.as_ref(), &run).await;
    // Bind the principal (ADR-0056): a rerun is a Take boundary and the
    // event it emits carries WHO pressed it — the same attribution pattern as
    // gate approval — and how the request arrived (ADR-0086 §6).
    let caller = authorize_scoped_caller(st, headers, Action::Write, scope.as_ref()).await?;
    refuse_body(body)?;
    let unchanged_since = unchanged_since(headers)?;
    refuse_while_files_go(st, &run).await?;
    let via = caller.delegation_trail();
    let oracle = snapshot_oracle(st);
    // The EXECUTED plan comes back as the body (git-bug 4afaa3e): the preview →
    // confirm window is a real TOCTOU (a snapshot can expire between the two),
    // and returning what actually happened lets the UI disclose a divergence
    // instead of silently showing a stale scope.
    let done = rerun_outcome(
        scarab_engine::rearm(
            &*st.db,
            &*st.clock,
            oracle.as_deref(),
            RearmRequest {
                run: &run,
                step: &StepId(step),
                kind,
                unchanged_since: unchanged_since.as_deref(),
                by: Some(&caller.principal.subject),
                via: via.as_ref(),
                by_app: caller.is_app(),
            },
        )
        .await,
    )
    .map_err(|e| match (e, scope) {
        // An app is told where the person it acts for can do it.
        (ApiError::Denied(why), Some(scarab_identity::Scope::Project { org, name })) => {
            let part = scarab_pipeline::url_path_segment;
            let (org, name) = (part(&org), part(&name));
            ApiError::Denied(format!(
                "{why}: {}/{org}/{name}/runs/{}",
                st.ui_url(),
                run.0
            ))
        }
        (e, _) => e,
    })?;
    let mut plan = plan_response(done.plan);
    plan.rerun_etag = Some(rerun_etag(done.rearm_seq));
    Ok((StatusCode::ACCEPTED, Json(plan)))
}

/// Rerun a step and the steps that depend on it
///
/// Rerun a step and its transitive descendants (smart invalidation) —
/// **forks a new Take**. The target and every step depending on it are
/// re-armed and re-run in dependency order; siblings and ancestors are left
/// as-is. Rejected `409` if the target's dependencies have not all succeeded (it
/// could not run).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/rerun",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("If-Match" = Option<String>, Header, description = "accept only while the Run's `rerun_etag` is this one: send it, and the same request sent again after a lost answer is not accepted twice")
    ),
    responses(
        (status = 202, description = "rerun accepted — the body is the EXECUTED plan", body = RerunPlanResponse),
        (status = 400, description = "a body was sent (the route takes none), or `If-Match` is not a `rerun_etag`"),
        (status = 404, description = "no such run or step"),
        (status = 412, description = "`If-Match` did not hold: the Run was changed since it was read (a Rerun, a Retry, a cancel or another intervention). Checked before every 409 but the one for a Run whose creation did not finish"),
        (status = 409, description = "target's dependencies have not succeeded, the run's creation failed, or the Run kept changing while rerunning (try again); or a file the Run took has expired: then the body is JSON `{code: \"file_expired\", message}`; or a step that would run again names a secret input whose value was deleted: `{code: \"secret_expired\", message}`; or files of the run are being deleted early: `{code: \"files_being_deleted\", message}`")
    )
)]
pub(crate) async fn rerun_step(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<RerunPlanResponse>), ApiError> {
    rearm_step(&st, &headers, id, step, &body, RearmKind::Rerun).await
}

/// Ask a person anyway on a gate skipped by its condition
///
/// **Ask anyway** on a gate that is Skipped by condition: re-arm it without
/// its `skip_when` for the reach this starts, so it waits for a person, with
/// its approvers, step-up and `gate.resolve` Policies (its `approve_when` is
/// not decided for that reach), and the Steps after it come back. Only a
/// `manual` gate asks a person, so only one can be asked anyway. It adds a
/// person and grants nothing, so it is authorized as a Rerun is: recorded
/// as a Rerun of the gate (a new Take) with who asked. In a Fork Run it
/// re-arms the Fork Run approval gate too, as any Rerun does.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/gates/{step}/ask-anyway",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "the gate step's key (preferred) or its authored step id, percent-encoded"),
        ("If-Match" = Option<String>, Header, description = "accept only while the Run's `rerun_etag` is this one: send it, and the same request sent again after a lost answer is not accepted twice")
    ),
    responses(
        (status = 202, description = "the gate is re-armed: the body is the EXECUTED plan", body = RerunPlanResponse),
        (status = 400, description = "a body was sent (the route takes none), or `If-Match` is not a `rerun_etag`"),
        (status = 404, description = "no such run or step"),
        (status = 412, description = "`If-Match` did not hold: the Run was changed since it was read (a Rerun, a Retry, a cancel or another intervention). Checked before every 409 but the one for a Run whose creation did not finish"),
        (status = 409, description = "the step is not a manual gate, the gate is not skipped by its `skip_when` now, the run's creation failed, or the Run kept changing (try again); or a file the Run took has expired: then the body is JSON `{code: \"file_expired\", message}`; or a step that would run again names a secret input whose value was deleted: `{code: \"secret_expired\", message}`; or files of the run are being deleted early: `{code: \"files_being_deleted\", message}`")
    )
)]
pub(crate) async fn ask_anyway(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<RerunPlanResponse>), ApiError> {
    rearm_step(&st, &headers, id, step, &body, RearmKind::AskAnyway).await
}

/// The ADR-0061 s5 snapshot-availability oracle, when this deployment has a
/// workspace CAS wired. `None` (the local executor, which snapshots nothing)
/// means no presence check and therefore no widening — the pre-0061 behaviour,
/// which is correct there because there are no snapshots to expire.
///
/// Answers over `widening_cas` when one is wired (git-bug 4afaa3e amendment F1:
/// the handle whose warm-leg errors propagate, so a Depot outage reaches
/// `CasSnapshots`' transient-error guard as an ERROR — assumed present — and is
/// never laundered into a definitive cold-leg NotFound, i.e. "expired").
fn snapshot_oracle(st: &AppState) -> Option<Box<dyn scarab_engine::WorkspaceSnapshots>> {
    st.widening_cas
        .clone()
        .or_else(|| st.workspace_cas.clone())
        .map(|cas| {
            Box::new(retention::CasSnapshots(cas)) as Box<dyn scarab_engine::WorkspaceSnapshots>
        })
}

/// Retry a failed step
///
/// Retry a **Failed** step — another Attempt **in the
/// current Take** (no fork). Re-arms the target and its dependent cascade;
/// rejected `409` if the step is not Failed (use rerun instead).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/retry",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded"),
        ("If-Match" = Option<String>, Header, description = "accept only while the Run's `rerun_etag` is this one: send it, and the same request sent again after a lost answer is not accepted twice")
    ),
    responses(
        (status = 202, description = "retry accepted — the body is the EXECUTED plan", body = RerunPlanResponse),
        (status = 400, description = "a body was sent (the route takes none), or `If-Match` is not a `rerun_etag`"),
        (status = 404, description = "no such run or step"),
        (status = 412, description = "`If-Match` did not hold: the Run was changed since it was read (a Rerun, a Retry, a cancel or another intervention). Checked before every 409 but the one for a Run whose creation did not finish"),
        (status = 409, description = "step is not failed, the run's creation failed, or the Run kept changing while retrying (try again); or a file the Run took has expired: then the body is JSON `{code: \"file_expired\", message}`; or a step that would run again names a secret input whose value was deleted: `{code: \"secret_expired\", message}`; or files of the run are being deleted early: `{code: \"files_being_deleted\", message}`")
    )
)]
pub(crate) async fn retry_step(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: axum::body::Bytes,
) -> Result<(StatusCode, Json<RerunPlanResponse>), ApiError> {
    rearm_step(&st, &headers, id, step, &body, RearmKind::Retry).await
}

/// `GET …/steps/{step}/rerun-plan` body: what a rerun/retry of this step would
/// actually execute — **before** the user confirms it (smart never means
/// mysterious).
///
/// A read-only dry run. The interesting case is a widened one: a Run reopened
/// after its Workspace Snapshots expired cannot rerun just the step you pointed
/// at, because the inputs that step consumes no longer exist — so the scope
/// expands upstream to regenerate them, in the limit back to `clone`. That is a
/// bigger action than the button implies, so it has to be visible first.
#[derive(Debug, Serialize, ToSchema)]
pub struct RerunPlanResponse {
    /// The step the plan is for.
    pub target: String,
    /// Every step that would re-execute, sorted — the invalidation set after any
    /// widening.
    pub invalidated: Vec<String>,
    /// The subset of `invalidated` present only because a Workspace Snapshot
    /// expired: upstream steps dragged in to regenerate data. Empty on an
    /// ordinary rerun.
    pub widened: Vec<String>,
    /// The steps the rerun effectively **starts from** (no dependency inside the
    /// set). `[target]` on an ordinary rerun; on a widened one this is the phrase
    /// the affordance says out loud — "this re-runs from *clone*".
    pub starts_from: Vec<String>,
    /// Each expired input that caused the widening: the consuming step, the step
    /// that produced the missing snapshot, and its CAS root.
    pub expired_inputs: Vec<ExpiredInputDto>,
    /// The same set as `invalidated`, **execution-ordered** and carrying each
    /// member's WHY (git-bug 4afaa3e) — computed by the engine, identically for
    /// this preview and for the plan a POST rerun/retry executes and returns.
    pub steps: Vec<PlannedStepDto>,
    /// The Run's `rerun_etag` after an accepted Rerun, Retry or ask anyway,
    /// to send with the next one. Absent on the preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rerun_etag: Option<String>,
}

/// Why a step is in a rerun plan (git-bug 4afaa3e).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanReasonDto {
    /// The step the human pointed at — always re-runs.
    Target,
    /// A transitive descendant of the target (ADR-0027 smart invalidation).
    Cascade,
    /// Dragged in upstream: its output Workspace Snapshot is gone (ADR-0061 s5).
    Regenerate,
    /// A descendant of a regenerate root the target's cascade did not contain.
    RegenerateCascade,
    /// A Rerun in a Run of fork code (ADR-0086 §9): the released Fork Run
    /// approval gate, which waits for a release again, or a Step between it
    /// and the target. A Retry leaves these out.
    ForkRunApproval,
}

/// One member of a rerun plan, with its WHY (git-bug 4afaa3e).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlannedStepDto {
    /// The step that re-runs (a gate re-arms and pauses instead of running).
    pub step: String,
    /// Why it is in the set.
    pub reason: PlanReasonDto,
    /// The in-set step this one is here because of: the cascade parent
    /// (minimum in-set need by id, deterministic) or, for `regenerate`, the
    /// consumer whose expired input dragged it in. Absent only on the target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub because_of: Option<String>,
    /// A gate: the rerun pauses for approval here — the plan never
    /// claims a gate will run.
    pub is_gate: bool,
}

/// The one `RerunPlan → RerunPlanResponse` mapping — shared by the GET preview
/// and both POST bodies, so a shape drift between them is unrepresentable.
fn plan_response(plan: scarab_engine::RerunPlan) -> RerunPlanResponse {
    RerunPlanResponse {
        target: plan.target.0,
        invalidated: plan.invalidated.into_iter().map(|s| s.0).collect(),
        widened: plan.widened.into_iter().map(|s| s.0).collect(),
        starts_from: plan.starts_from.into_iter().map(|s| s.0).collect(),
        expired_inputs: plan
            .expired
            .into_iter()
            .map(|e| ExpiredInputDto {
                consumer: e.consumer.0,
                produced_by: e.produced_by.0,
                root: e.root,
            })
            .collect(),
        steps: plan
            .steps
            .into_iter()
            .map(|s| PlannedStepDto {
                step: s.step.0,
                reason: match s.reason {
                    scarab_engine::PlanReason::Target => PlanReasonDto::Target,
                    scarab_engine::PlanReason::Cascade => PlanReasonDto::Cascade,
                    scarab_engine::PlanReason::Regenerate => PlanReasonDto::Regenerate,
                    scarab_engine::PlanReason::RegenerateCascade => {
                        PlanReasonDto::RegenerateCascade
                    }
                    scarab_engine::PlanReason::ForkRunApproval => PlanReasonDto::ForkRunApproval,
                },
                because_of: s.because_of.map(|b| b.0),
                is_gate: s.is_gate,
            })
            .collect(),
        rerun_etag: None,
    }
}

/// One expired Workspace Snapshot behind a widened rerun.
#[derive(Debug, Serialize, ToSchema)]
pub struct ExpiredInputDto {
    /// The step whose input workspace is incomplete.
    pub consumer: String,
    /// The upstream step that produced the missing snapshot.
    pub produced_by: String,
    /// The CAS merkle root the store no longer holds. Empty when the Run
    /// no longer records the root either: the snapshot was deleted with it.
    pub root: String,
}

/// Preview a rerun or retry of a step
///
/// Preview a rerun/retry of a step: the resolved scope, and whether expired
/// Workspace Snapshots widened it.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/steps/{step}/rerun-plan",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 200, body = RerunPlanResponse),
        (status = 404, description = "no such run or step"),
        (status = 409, description = "the step is guarded off by its `when:`, or skipped behind a guarded-off step: a Rerun of it is refused; or a file the Run took has expired: then the body is JSON `{code: \"file_expired\", message}`; or a step that would run again names a secret input whose value was deleted: `{code: \"secret_expired\", message}`; or files of the run are being deleted early: `{code: \"files_being_deleted\", message}`")
    )
)]
pub(crate) async fn rerun_plan(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
) -> Result<Json<RerunPlanResponse>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    // A preview mutates nothing, so Read is the right authority — the same
    // principal who can see the run can see what reruning it would cost.
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    refuse_while_files_go(&st, &run).await?;
    let oracle = snapshot_oracle(&st);
    let plan = scarab_engine::plan_rerun(&*st.db, oracle.as_deref(), &run, &StepId(step))
        .await
        .map_err(|e| match e {
            RerunError::StepNotFound(_) => ApiError::NotFound,
            RerunError::Db(e) => e.into(),
            e @ RerunError::FileExpired { .. } => file_expired(e),
            e @ RerunError::SecretInputExpired { .. } => secret_expired(e),
            other => ApiError::Conflict(other.to_string()),
        })?;
    Ok(Json(plan_response(plan)))
}

/// Keep a run's workspace snapshots past their retention
///
/// **Pin** this run's Workspace Snapshots: keep them past the cold
/// tier's retention TTL, so an investigation is not raced by the GC sweeper.
///
/// The pin acts on the cold tier's **time** bound only. It says nothing about the
/// warm workspace service, which is bounded by space and evicts least-recently-
/// used by design — a warm miss is slower, never wrong, so there is nothing there
/// to protect. Idempotent; recorded with who pinned it and when.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/snapshots-pin",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 200, body = SnapshotRetentionDto, description = "pinned"),
        (status = 404, description = "no such run"),
        (status = 409, description = "files of the run are being deleted early: `{code: \"files_being_deleted\", message}`")
    )
)]
pub(crate) async fn pin_run_snapshots(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SnapshotRetentionDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    refuse_while_files_go(&st, &run).await?;
    let via = caller.delegation_trail();
    if !scarab_engine::pin_run_snapshots(
        &*st.db,
        &*st.clock,
        &run,
        Some(caller.principal.subject),
        via,
    )
    .await?
    {
        return Err(ApiError::NotFound);
    }
    current_snapshot_retention(&st, &run).await
}

/// Return a run's workspace snapshots to their retention
///
/// Release the [pin](pin_run_snapshots), returning this run's Workspace Snapshots
/// to the ordinary retention window. Idempotent.
#[utoipa::path(
    delete,
    path = "/v1/runs/{id}/snapshots-pin",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 200, body = SnapshotRetentionDto, description = "pin released"),
        (status = 404, description = "no such run")
    )
)]
pub(crate) async fn unpin_run_snapshots(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<SnapshotRetentionDto>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    let via = caller.delegation_trail();
    if !scarab_engine::unpin_run_snapshots(
        &*st.db,
        &*st.clock,
        &run,
        Some(caller.principal.subject),
        via,
    )
    .await?
    {
        return Err(ApiError::NotFound);
    }
    current_snapshot_retention(&st, &run).await
}

/// Re-read and project one run's retention promise — what both pin endpoints
/// return, so a client never has to re-fetch the whole run to see the effect.
async fn current_snapshot_retention(
    st: &AppState,
    run: &RunId,
) -> Result<Json<SnapshotRetentionDto>, ApiError> {
    let r = st
        .db
        .run_snapshot_retention(run)
        .await?
        .ok_or(ApiError::NotFound)?;
    let dto = snapshot_retention_dto(&r, st.snapshot_retention_days, st.clock.now().await);
    Ok(Json(people::shown(st.identities.as_deref(), dto).await))
}

/// Cancel a run
///
/// Drive its non-terminal steps and the run to
/// `Cancelled` durably and enqueue the Pod-teardown intent the driver
/// executes (SIGTERM + grace via the backend). Idempotent — cancelling a
/// terminal run is a 409; an unknown run is a 404.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/cancel",
    params(("id" = String, Path, description = "run id")),
    responses(
        (status = 202, description = "cancellation recorded; Pods tear down asynchronously"),
        (status = 400, description = "a body was sent; the route takes none"),
        (status = 404, description = "no such run"),
        (status = 409, description = "run already terminal, or the Run kept changing while cancelling (try again)")
    )
)]
pub(crate) async fn cancel_run(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<StatusCode, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, scope.as_ref()).await?;
    refuse_body(&body)?;
    let via = caller.delegation_trail();
    let Some(status) = st.db.run_status(&run).await? else {
        return Err(ApiError::NotFound);
    };
    match scarab_engine::cancel_run_request(
        &*st.db,
        &*st.clock,
        &run,
        Some(caller.principal.subject),
        via,
    )
    .await
    {
        Ok(true) => Ok(StatusCode::ACCEPTED),
        // Known run, nothing to cancel: already terminal. The text is what
        // the Run page shows.
        Ok(false) => {
            let _ = status;
            Err(ApiError::Conflict(
                "the run has already ended; there is nothing to cancel".into(),
            ))
        }
        Err(e) => Err(cancel_error(&run, e)),
    }
}

/// The answer for a cancel of `run` that failed. The database's and the
/// cluster's text goes to the log.
fn cancel_error(run: &RunId, e: scarab_engine::SchedulerError) -> ApiError {
    use scarab_engine::SchedulerError;
    match e {
        SchedulerError::Db(e) => ApiError::Db(e),
        SchedulerError::Exec(e) | SchedulerError::Launch(e) => {
            tracing::error!(run = %run.0, error = %e, "a Run could not be cancelled");
            ApiError::Internal(
                "the Run could not be cancelled. An operator finds the error in the server's log"
                    .into(),
            )
        }
        e @ SchedulerError::Contended(_) => ApiError::Conflict(e.to_string()),
        e => ApiError::BadRequest(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Rerun or Retry that kept conflicting is a 409 the caller can try
    /// again, never a 500 (git-bug 05a9dc5).
    #[test]
    fn a_contended_rerun_is_a_conflict() {
        assert!(matches!(
            rerun_outcome::<()>(Err(RerunError::Contended)),
            Err(ApiError::Conflict(_))
        ));
    }

    /// Kills: a cancel that shows the database's or the cluster's error, as
    /// a 400 the caller cannot fix.
    #[test]
    fn a_failed_cancel_keeps_the_raw_error_from_the_caller() {
        use scarab_engine::{ExecError, SchedulerError};
        let run = RunId("r".into());
        let db = SchedulerError::Db(scarab_engine::DbError::Other("db.internal: reset".into()));
        assert!(matches!(cancel_error(&run, db), ApiError::Db(_)));
        let exec = SchedulerError::Exec(ExecError::Other("https://10.0.0.1: reset".into()));
        assert!(matches!(
            cancel_error(&run, exec),
            ApiError::Internal(m) if m.contains("could not be cancelled") && !m.contains("10.0.0.1")
        ));
        let contended = SchedulerError::Contended(run.clone());
        assert!(matches!(
            cancel_error(&run, contended),
            ApiError::Conflict(_)
        ));
    }
}
