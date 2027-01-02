//! Deleting the files of one ended Run before their retention ends (ADR 0113): the
//! request, which closes them at once, its record, and the Runs that still need
//! something of it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_db_postgres::file_deletions::{FileDeletionRequested, NeededOutputs, NewFileDeletion};
use scarab_engine::ports::RetentionPeriods;
use scarab_engine::{FileDeletionProgress, FileDeletionState, RunFileDeletion, RunFileKind, RunId};
use scarab_identity::security_event_kind as kind;
use scarab_identity::{Action, Scope};

use crate::api::secrets::secret_match::holds_a_secret_of;
use crate::auth::{authenticate, authorize_caller, AuthVia, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::PersonDto;
use crate::base::run_facts::{run_scope, run_status_name};
use crate::base::text::is_invisible;
use crate::depot::workspaced::{PACK_RECLAIM_STALE_SECS, PACK_RECLAIM_SWEEP_SECS};
use crate::state::run_file_deletions::RunFileDeletions;
use crate::state::AppState;
use crate::step_up::ops;
use crate::step_up::{self, GuardCtx};

/// The longest reason, in characters.
const MAX_REASON_CHARS: usize = 200;

/// Which files of a Run to delete, and why.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FileDeletionRequest {
    /// What its steps and services printed.
    #[serde(default)]
    pub logs: bool,
    /// A file published as an artifact is in the step's stored output too: this alone
    /// leaves it there.
    #[serde(default)]
    pub artifacts: bool,
    /// The stored outputs of its steps, with the files uploaded for the run and the
    /// secrets typed for it. An output that another run needs any file of is kept
    /// whole until that run's own outputs are old enough; no later run comes to need it.
    /// The caches with what this run saved go too: the next run that wants one starts
    /// without it.
    #[serde(default)]
    pub outputs: bool,
    /// Why, in 1 to 200 characters. It is kept for good and shown to everybody who
    /// can read the run: do not paste what leaked.
    pub reason: String,
}

/// How far the deletion of one kind of file is.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileDeletionKindDto {
    /// `logs` | `artifacts` | `outputs` | `uploaded_files` | `secret_inputs`.
    #[schema(value_type = String)]
    pub kind: &'static str,
    /// `waiting`: nobody can read them through Scarab, and their bytes are still
    /// stored. `deleting`. `finished`: a listing of the bucket showed that none is
    /// left.
    #[schema(value_type = String)]
    pub state: &'static str,
    /// Says what an unfinished kind waits for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Objects of this kind that were found in the bucket, each counted once; of
    /// secret inputs, the values. All of them are deleted when the kind is `finished`.
    pub objects: u64,
    /// Their size.
    pub bytes: u64,
    /// How many of the stored outputs, or of the uploaded files, are kept because
    /// another run needs them.
    pub kept: u64,
    /// Up to 5 runs that need them, those that the caller may read.
    pub needed_by: Vec<NeedingRunDto>,
    /// Unix ms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
}

/// A request to delete files of a run.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileDeletionDto {
    pub id: String,
    pub requested_by: PersonDto,
    /// Unix ms.
    pub requested_at: i64,
    pub reason: String,
    /// How the run had ended when its files were deleted.
    pub run_status: String,
    /// When (unix ms).
    pub run_ended_at: i64,
    /// Somebody had approved a gate of the run: what was deleted can be what they
    /// approved.
    pub approved_gate: bool,
    /// The run was marked as one that deploys.
    pub deploy_run: bool,
    /// Artifacts that a server stored after the deletion was finished. A look an hour
    /// later found and deleted them.
    pub late_artifacts: u64,
    /// The attempts whose files are deleted, by step. Until it is finished that is every
    /// attempt of the run.
    pub attempts: BTreeMap<String, BTreeSet<String>>,
    /// Logs of shared services are deleted up to this version of the run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_version: Option<i64>,
    pub kinds: Vec<FileDeletionKindDto>,
    /// When every kind was deleted (unix ms). Until then the run cannot be rerun,
    /// retried or pinned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
}

/// A run that needs a stored output.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NeedingRunDto {
    pub id: String,
    pub repository: String,
    /// Its number in its repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
}

/// What deleting a run's files would leave, and what stands against it.
#[derive(Debug, Serialize, ToSchema)]
pub struct FileDeletionPreviewDto {
    /// Why the files cannot be deleted now, if they cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Why the stored outputs cannot be asked for, if they cannot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs_refused: Option<String>,
    /// How many stored outputs another run needs. Each stays whole. Absent when it
    /// cannot be told now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs_needed: Option<u64>,
    /// How many of the files uploaded for the run another run needs. Absent when it
    /// cannot be told now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploaded_files_needed: Option<u64>,
    /// Up to 5 of those runs.
    pub needed_by: Vec<NeedingRunDto>,
    /// There are, or may be, more of them than `needed_by` names.
    pub needed_by_more: bool,
    /// About when a deletion of the outputs would be finished (unix ms). Until then
    /// the run cannot be rerun, retried or pinned. With `needed_by_more` it is the
    /// latest, unless one of those runs is pinned. Absent when a run that needs one has
    /// not ended or is pinned: nobody can tell then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs_finished_about: Option<i64>,
    /// How many stored outputs have files that an earlier run had stored. Those files
    /// stay in that run, and can be read there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outputs_from_others: Option<u64>,
    /// How many caches have what this run saved. They go with the outputs.
    pub caches: u64,
    /// How many files were uploaded for the run. After a deletion of the outputs a run
    /// with one cannot be rerun at all.
    pub uploaded_files: u64,
    /// How many secrets were typed for the run. After a deletion of the outputs a step
    /// that needs one cannot be rerun.
    pub secret_inputs: u64,
    /// How the run ended.
    pub run_status: String,
    /// Somebody approved a gate of the run.
    pub approved_gate: bool,
    /// The run is marked as one that deploys.
    pub deploy_run: bool,
}

fn service(st: &AppState) -> Result<&Arc<RunFileDeletions>, ApiError> {
    st.run_file_deletions.as_ref().ok_or(ApiError::NotFound)
}

/// What the answer says of a kind whose bytes are still there. `outputs_refused`: why
/// this server deletes no stored output now, which it may have done at the request.
fn note(k: &FileDeletionProgress, outputs_refused: bool) -> Option<String> {
    let outputs = matches!(k.kind, RunFileKind::Outputs | RunFileKind::UploadedFiles);
    let what = if k.state == FileDeletionState::Finished {
        return None;
    } else if outputs && outputs_refused {
        "nobody can read them; their bytes stay until this server deletes stored outputs \
         again (`SCARAB_DEPOT_EXPIRY`)"
    } else if k.kept > 0 {
        "nobody can read them; those that another run needs are kept until it no longer does, \
         and then deleted"
    } else if outputs {
        "nobody can read them; their bytes go 2 to 3 days after the run ended"
    } else if k.state == FileDeletionState::Deleting {
        return None;
    } else {
        match k.kind {
            RunFileKind::Logs => {
                "nobody can read them; their bytes go once every step has ended and its forge \
                 tokens are revoked"
            }
            _ => "nobody can read them; their bytes go within minutes",
        }
    };
    Some(what.into())
}

/// `deletions` as the API shows them to `caller`, the latest first.
async fn shown(
    st: &AppState,
    caller: &Caller,
    deletions: Vec<RunFileDeletion>,
) -> Result<Vec<FileDeletionDto>, ApiError> {
    let people = st
        .people(deletions.iter().map(|d| d.requested_by.as_str()))
        .await;
    let kinds = || deletions.iter().flat_map(|d| &d.kinds);
    let needing: HashSet<&RunId> = kinds().flat_map(|k| &k.needed_by).collect();
    let mut readable: HashMap<&RunId, NeedingRunDto> = HashMap::new();
    for run in needing {
        let scope = run_scope(st.db.as_ref(), run).await;
        let may = authorize_caller(st, caller, Action::Read, scope.as_ref()).await;
        if let (Ok(_), Some(Scope::Project { name, .. })) = (may, scope) {
            readable.insert(
                run,
                NeedingRunDto {
                    id: run.0.clone(),
                    repository: name,
                    number: st.db.run_number(run).await?,
                },
            );
        }
    }
    let service = st.run_file_deletions.as_ref();
    let outputs_refused = service.is_some_and(|s| s.outputs_refused.is_some());
    let dtos = deletions.iter().rev().map(|d| FileDeletionDto {
        id: d.id.clone(),
        requested_by: people.person(&d.requested_by),
        requested_at: d.requested_at.0,
        reason: d.reason.clone(),
        run_status: run_status_name(d.run_status).into(),
        run_ended_at: d.run_ended_at.0,
        approved_gate: d.approved_gate,
        deploy_run: d.deploy_run,
        late_artifacts: d.late_objects,
        attempts: d.attempts.clone(),
        last_version: d.last_take,
        kinds: d
            .kinds
            .iter()
            .map(|k| FileDeletionKindDto {
                kind: k.kind.as_str(),
                state: k.state.as_str(),
                note: note(k, outputs_refused),
                objects: k.objects,
                bytes: k.bytes,
                kept: k.kept,
                needed_by: k
                    .needed_by
                    .iter()
                    .filter_map(|run| readable.get(run).cloned())
                    .collect(),
                finished_at: k.finished_at.map(|t| t.0),
            })
            .collect(),
        finished_at: d.finished_at.map(|t| t.0),
    });
    Ok(dtos.collect())
}

/// The caller, and the org and repository of `run`. 403 for a caller who may not read
/// it, as its other reads answer.
async fn reader(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
    run: &RunId,
) -> Result<(Caller, String, String), ApiError> {
    let caller = authenticate(st, headers, action).await?;
    let scope = run_scope(st.db.as_ref(), run).await;
    authorize_caller(st, &caller, Action::Read, scope.as_ref()).await?;
    let Some(Scope::Project { org, name }) = scope else {
        return Err(ApiError::NotFound);
    };
    Ok((caller, org, name))
}

/// Refuse a caller who is no admin of `org` itself. Admin on the Run's repository is
/// not enough: another Run of the org can need what goes.
async fn require_admin(st: &AppState, caller: &Caller, org: &str) -> Result<(), ApiError> {
    let scope = rbac_scope(org, None);
    if caller.may_globally(Action::Administer) || caller.may(st, Action::Administer, &scope).await?
    {
        return Ok(());
    }
    Err(ApiError::Denied(format!(
        "only an admin of {org} deletes the files of a run; admin on the repository is not enough"
    )))
}

/// Why nobody can delete files on this server, if nobody can.
fn switched_off(st: &AppState, service: &RunFileDeletions) -> Option<String> {
    if !service.enabled {
        return Some(
            "deleting a run's files early is off on this server \
             (`SCARAB_RUN_FILE_DELETION`, `retention.runFileDeletion` in the Helm values)"
                .into(),
        );
    }
    if !st.step_up.is_enforced() {
        return Some(
            "deleting a run's files needs a passkey, and this server asks for none \
             (`SCARAB_STEP_UP`)"
                .into(),
        );
    }
    None
}

fn conflict(why: FileDeletionRequested) -> ApiError {
    match why {
        FileDeletionRequested::Accepted | FileDeletionRequested::NoSuchRun => ApiError::NotFound,
        FileDeletionRequested::RunGoesOn => {
            ApiError::Conflict("the run has not ended; cancel it first".into())
        }
        FileDeletionRequested::Pinned => ApiError::Conflict(
            "somebody pinned the run's snapshots to keep its files; remove the pin first".into(),
        ),
        FileDeletionRequested::AlreadyDeleting => ApiError::Conflict(
            "a deletion of this run's files is not finished; GET this path shows it".into(),
        ),
    }
}

/// What stands against a deletion of `run`'s files now. The request looks again with
/// the Run's row locked.
async fn standing_against(
    st: &AppState,
    run: &RunId,
) -> Result<Option<FileDeletionRequested>, ApiError> {
    let Some(facts) = st.db.run_snapshot_retention(run).await? else {
        return Ok(Some(FileDeletionRequested::NoSuchRun));
    };
    let deletions = st.db.run_file_deletions(run).await?;
    Ok(if !facts.terminal {
        Some(FileDeletionRequested::RunGoesOn)
    } else if deletions.iter().any(|d| d.finished_at.is_none()) {
        Some(FileDeletionRequested::AlreadyDeleting)
    } else if facts.pinned_at.is_some() {
        Some(FileDeletionRequested::Pinned)
    } else {
        None
    })
}

/// The reason as it is kept.
fn reason_of(reason: &str) -> Result<&str, ApiError> {
    let reason = reason.trim();
    let chars = reason.chars().count();
    if !(1..=MAX_REASON_CHARS).contains(&chars) {
        return Err(ApiError::BadRequest(format!(
            "`reason` has 1 to {MAX_REASON_CHARS} characters; this one has {chars}"
        )));
    }
    if reason.contains(|c: char| c.is_control() || is_invisible(c)) {
        return Err(ApiError::BadRequest(
            "`reason` is one line, without control or invisible characters".into(),
        ));
    }
    Ok(reason)
}

/// What the person confirms, a line for each thing that happens. `needed` is about the
/// outputs, when they are to go.
fn to_confirm(
    kinds: &[RunFileKind],
    needed: Option<&NeededOutputs>,
    number: Option<i64>,
    org: &str,
    project: &str,
) -> Vec<String> {
    let run = number.map_or_else(String::new, |n| format!(" #{n}"));
    let what: Vec<&str> = kinds
        .iter()
        .map(|k| match k {
            RunFileKind::Logs => "logs",
            RunFileKind::Artifacts => "artifacts",
            RunFileKind::Outputs => "stored outputs",
            RunFileKind::UploadedFiles => "uploaded files",
            RunFileKind::SecretInputs => "secret inputs",
        })
        .collect();
    let mut lines = vec![
        format!(
            "deletes the {} of run{run} in {org}/{project}",
            what.join(", ")
        ),
        "nobody can read them through Scarab from now on, and this cannot be undone".into(),
    ];
    if let Some(needed) = needed.filter(|n| n.any()) {
        let runs: Vec<String> = needed
            .runs
            .iter()
            .map(|run| {
                let number = run.number.map(|n| format!("#{n}"));
                let of = if run.project == project {
                    String::new()
                } else {
                    format!(" of {}", run.project)
                };
                format!("{}{of}", number.unwrap_or_else(|| run.id.0.clone()))
            })
            .collect();
        let named = match (runs.is_empty(), needed.more) {
            (true, _) => "other runs".to_string(),
            (false, false) => format!("run {}", runs.join(", ")),
            (false, true) => format!("run {} and others", runs.join(", ")),
        };
        lines.push(format!(
            "keeps {} of them for now, because {named} still needs them",
            needed.outputs + needed.files
        ));
    }
    lines
}

/// The hour that the Depot waits after the request, the two scans of the reclaimer that
/// see an object no row names, and the hour between two listings.
const LAST_SCANS_SECS: i64 = 4 * PACK_RECLAIM_SWEEP_SECS as i64;

/// How long after the end of a Run the bytes of outputs that nobody needs can be there.
const OUTPUTS_GO_WITHIN_MS: i64 = (PACK_RECLAIM_STALE_SECS + LAST_SCANS_SECS) * 1000;

/// About when a deletion of the outputs of a Run that ended at `ended_at` is finished,
/// when each Run keeps its own for `periods`. No Run comes to need one after the request,
/// so those that do now decide. Where there are more than were read, the longest period
/// from now on is the latest. `None`: nobody can tell.
fn outputs_finished_about(
    needed: &NeededOutputs,
    periods: &RetentionPeriods,
    ended_at: i64,
    now: i64,
) -> Option<i64> {
    let own = |(profile, at): &(Option<String>, i64)| at + periods.of(profile.as_deref());
    let free = needed.ended.as_ref()?.iter().map(own).fold(now, i64::max);
    let free = match needed.more {
        true => free.max(now + periods.longest()),
        false => free,
    };
    Some((free + LAST_SCANS_SECS * 1000).max(ended_at + OUTPUTS_GO_WITHIN_MS))
}

/// Delete files of a run that has ended, before their retention ends. From this answer
/// on nobody can read or download them through Scarab; their bytes go after. The run,
/// its steps, results and events stay, and so does the record of this request. Until the
/// deletion is finished the run cannot be rerun, retried or pinned.
///
/// With `outputs` go the stored outputs of the steps, the files uploaded for the run and
/// the secrets typed for it. An output that another run needs any file of is kept whole,
/// and nobody can read it in this run; it goes when that run's own outputs are old
/// enough, and no later run comes to need it. The other outputs go 2 to 3 days after the
/// run ended. What stays: results and parameters, backups and old versions of the bucket,
/// files that an earlier run had stored, a download that has begun, and what other runs
/// made of the files.
///
/// Admin of the run's org, in a browser, each time with a passkey.
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/file-deletions",
    params(("id" = String, Path, description = "run id")),
    request_body = FileDeletionRequest,
    summary = "Delete a run's files before their retention ends",
    responses(
        (status = 202, description = "nobody can read the files any more; their bytes go in the background", body = FileDeletionDto),
        (status = 400, description = "nothing to delete is named, or the reason is empty, too long or holds the value of a secret of the org"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "`step_up_required` (mode `action`); `browser_session_required`; the caller may not read the run, or is not an admin of the org; the server asks for no passkeys; or `SCARAB_RUN_FILE_DELETION` is off"),
        (status = 404, description = "no such run"),
        (status = 409, description = "the run has not ended, is pinned, or has an unfinished deletion; or `outputs` is asked for on a server that deletes none (`SCARAB_DEPOT_EXPIRY`). Nothing was deleted"),
        (status = 503, description = "the deletion could not be recorded, so nothing was deleted; try again")
    )
)]
pub(crate) async fn delete_run_files(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(id): Path<String>,
    StrictJson(body): StrictJson<FileDeletionRequest>,
) -> Result<(StatusCode, Json<FileDeletionDto>), ApiError> {
    let run = RunId(id);
    let (caller, org, project) = reader(&st, &headers, Action::Administer, &run).await?;
    if caller.grant.is_some() || caller.via == Some(AuthVia::Bearer) {
        return Err(ApiError::Coded {
            status: StatusCode::FORBIDDEN,
            code: "browser_session_required",
            message: "A run's files can be deleted only by a person in a signed-in browser, never \
                      with an API token or a session presented as Bearer."
                .into(),
        });
    }
    require_admin(&st, &caller, &org).await?;
    let service = service(&st)?;
    if let Some(why) = switched_off(&st, service) {
        return Err(ApiError::Denied(why));
    }
    if let Some(why) = service.outputs_refused.filter(|_| body.outputs) {
        return Err(ApiError::Conflict(why.into()));
    }
    let mut kinds = Vec::new();
    if body.logs {
        kinds.push(RunFileKind::Logs);
    }
    if body.artifacts {
        kinds.push(RunFileKind::Artifacts);
    }
    if body.outputs {
        kinds.push(RunFileKind::Outputs);
        // No word of a kind that the Run has nothing of: both are fixed at its start.
        let facts = service.db.file_deletion_facts(&run).await?;
        let facts = facts.ok_or(ApiError::NotFound)?;
        if facts.uploaded_files > 0 {
            kinds.push(RunFileKind::UploadedFiles);
        }
        if facts.secret_inputs > 0 {
            kinds.push(RunFileKind::SecretInputs);
        }
    }
    if kinds.is_empty() {
        return Err(ApiError::BadRequest(
            "name what to delete: `logs`, `artifacts` or `outputs`".into(),
        ));
    }
    let reason = reason_of(&body.reason)?;
    if let Some(why) = standing_against(&st, &run).await? {
        return Err(conflict(why));
    }
    let number = st.db.run_number(&run).await?;
    let needed = match body.outputs {
        false => None,
        true => Some(outputs_needed(service, &run, &org).await.ok_or_else(|| {
            ApiError::Unavailable(
                "this server cannot tell now which runs need the stored outputs, so nothing was \
                 deleted; try again later, or ask without `outputs`"
                    .into(),
            )
        })?),
    };
    let lines = to_confirm(&kinds, needed.as_ref(), number, &org, &project);
    guard.require_for_this_change(lines).await?;
    // After the passkey, so that nobody can try out values without one for each.
    if holds_a_secret_of(&st, &org, reason).await? {
        return Err(ApiError::BadRequest(
            "the reason holds the value of a secret of the org. It is kept for good and shown to \
             everybody who can read the run: say what leaked without the value"
                .into(),
        ));
    }
    let now = st.clock.now().await.0;
    let mut event = step_up::caller_event(
        &caller,
        kind::RUN_FILES_DELETION_REQUESTED,
        &ops::RUN_FILES_DELETE,
        Some(org.clone()),
        &run.0,
        now,
    );
    event.confirmation_id = guard.confirmation_id();
    let deletion = uuid::Uuid::new_v4().simple().to_string();
    event.detail = serde_json::json!({
        "deletion": deletion,
        "repository": project,
        "kinds": kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
        "reason": reason,
    });
    let asked = NewFileDeletion {
        id: &deletion,
        run: &run,
        kinds: &kinds,
        reason,
        event: &event,
    };
    match service.db.request_file_deletion(&asked).await {
        Ok(FileDeletionRequested::Accepted) => {}
        Ok(why) => return Err(conflict(why)),
        Err(e) => {
            tracing::error!(run = %run.0, error = %e, "a deletion of a run's files could not be recorded");
            return Err(ApiError::Unavailable(
                "the deletion could not be recorded, so nothing was deleted; try again".into(),
            ));
        }
    }
    let mut all = st.db.run_file_deletions(&run).await?;
    all.retain(|d| d.id == deletion);
    let accepted = shown(&st, &caller, all)
        .await?
        .pop()
        .ok_or(ApiError::NotFound)?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
}

/// Which Runs need stored outputs of `run`. `None`: it cannot be told now.
async fn outputs_needed(
    service: &RunFileDeletions,
    run: &RunId,
    org: &str,
) -> Option<NeededOutputs> {
    let needed = service.db.outputs_needed(run, org);
    needed.await.unwrap_or_else(|e| {
        tracing::warn!(run = %run.0, error = %e, "could not read which runs need a run's outputs");
        None
    })
}

/// The requests to delete files of a run before their retention ends, the latest
/// first: who asked, why, and how far each is. Read at the run's repository.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/file-deletions",
    params(("id" = String, Path, description = "run id")),
    summary = "Who deleted files of a run, and why",
    responses(
        (status = 200, body = [FileDeletionDto]),
        (status = 401, description = "not signed in"),
        (status = 403, description = "the caller may not read the run"),
        (status = 404, description = "no such run")
    )
)]
pub(crate) async fn list_file_deletions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<FileDeletionDto>>, ApiError> {
    let run = RunId(id);
    let (caller, ..) = reader(&st, &headers, Action::Read, &run).await?;
    let deletions = st.db.run_file_deletions(&run).await?;
    Ok(Json(shown(&st, &caller, deletions).await?))
}

/// What to know before the files of a run are deleted: whether they can be, which other
/// runs need its stored outputs, and until about when the run cannot be rerun. An output
/// that another run needs any file of stays whole. Admin of the run's org.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/file-deletions/preview",
    params(("id" = String, Path, description = "run id")),
    summary = "Which runs still need files of a run",
    responses(
        (status = 200, body = FileDeletionPreviewDto),
        (status = 401, description = "not signed in"),
        (status = 403, description = "the caller may not read the run, or is not an admin of the org"),
        (status = 404, description = "no such run")
    )
)]
pub(crate) async fn preview_file_deletion(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<FileDeletionPreviewDto>, ApiError> {
    let run = RunId(id);
    let (caller, org, _) = reader(&st, &headers, Action::Read, &run).await?;
    require_admin(&st, &caller, &org).await?;
    let service = service(&st)?;
    let refused = match switched_off(&st, service) {
        Some(why) => Some(why),
        None => match standing_against(&st, &run).await?.map(conflict) {
            Some(ApiError::Conflict(why)) => Some(why),
            Some(other) => return Err(other),
            None => None,
        },
    };
    let facts = service.db.file_deletion_facts(&run).await?;
    let facts = facts.ok_or(ApiError::NotFound)?;
    let needed = outputs_needed(service, &run, &org).await;
    let now = st.clock.now().await.0;
    let about = |n: &NeededOutputs| {
        outputs_finished_about(n, &service.outputs_kept, facts.updated_at.0, now)
    };
    let outputs_from_others = needed.as_ref().map(|n| n.from_others);
    Ok(Json(FileDeletionPreviewDto {
        refused,
        outputs_refused: service.outputs_refused.map(String::from),
        outputs_needed: needed.as_ref().map(|n| n.outputs),
        uploaded_files_needed: needed.as_ref().map(|n| n.files),
        needed_by_more: needed.as_ref().is_none_or(|n| n.more),
        outputs_finished_about: needed.as_ref().and_then(about),
        needed_by: needed
            .map(|n| n.runs)
            .unwrap_or_default()
            .into_iter()
            .map(|run| NeedingRunDto {
                id: run.id.0,
                repository: run.project,
                number: run.number,
            })
            .collect(),
        outputs_from_others,
        caches: facts.caches,
        uploaded_files: facts.uploaded_files,
        secret_inputs: facts.secret_inputs,
        run_status: run_status_name(facts.status).into(),
        approved_gate: facts.approved_gate,
        deploy_run: facts.deploy_run,
    }))
}
