//! Deleting the files of one ended Run before their retention ends (ADR 0113): the request, which closes them at once, its record, and the Runs
//! that still need something of it.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_db_postgres::file_deletions::{FileDeletionRequested, NewFileDeletion};
use scarab_db_postgres::PostgresDb;
use scarab_engine::{FileDeletionProgress, FileDeletionState, RunFileDeletion, RunFileKind, RunId};
use scarab_identity::security_event_kind as kind;
use scarab_identity::{Action, Scope};

use crate::api::secrets::secret_match::holds_a_secret_of;
use crate::auth::{authenticate, AuthVia, Caller};
use crate::base::config::DepotExpiry;
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::PersonDto;
use crate::base::run_facts::run_scope;
use crate::state::AppState;
use crate::step_up::ops;
use crate::step_up::{self, GuardCtx};

/// The longest reason, in characters.
const MAX_REASON_CHARS: usize = 200;

/// What deleting a Run's files needs of the server.
pub struct RunFileDeletions {
    pub db: Arc<PostgresDb>,
    /// `SCARAB_RUN_FILE_DELETION`.
    pub enabled: bool,
    /// What happens to stored outputs past their retention: only `on` can delete
    /// one.
    pub depot_expiry: DepotExpiry,
}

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
    /// secrets typed for it.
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
    /// Says what a `waiting` kind waits for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Objects removed from the bucket until now.
    pub objects: u64,
    /// Their size.
    pub bytes: u64,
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
    pub kinds: Vec<FileDeletionKindDto>,
    /// When every kind was deleted (unix ms). Until then the run cannot be rerun,
    /// retried or pinned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
}

/// A run that needs a stored output.
#[derive(Debug, Serialize, ToSchema)]
pub struct NeedingRunDto {
    pub id: String,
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
    /// Up to 5 of those runs.
    pub needed_by: Vec<NeedingRunDto>,
    /// There are, or may be, more of them than `needed_by` names.
    pub needed_by_more: bool,
}

fn service(st: &AppState) -> Result<&Arc<RunFileDeletions>, ApiError> {
    st.run_file_deletions.as_ref().ok_or(ApiError::NotFound)
}

/// What the answer says of a kind whose bytes are still there.
fn note(k: &FileDeletionProgress) -> Option<String> {
    if k.state != FileDeletionState::Waiting {
        return None;
    }
    Some(
        match k.kind {
            RunFileKind::Logs => {
                "nobody can read them; their bytes go once every step has ended and its forge \
                 tokens are revoked"
            }
            RunFileKind::Artifacts => "nobody can read them; their bytes go within minutes",
            RunFileKind::Outputs | RunFileKind::UploadedFiles | RunFileKind::SecretInputs => {
                "nobody can read them; their bytes are not deleted yet"
            }
        }
        .into(),
    )
}

/// `deletions` as the API shows them, the latest first.
async fn shown(st: &AppState, deletions: Vec<RunFileDeletion>) -> Vec<FileDeletionDto> {
    let people = st
        .people(deletions.iter().map(|d| d.requested_by.as_str()))
        .await;
    deletions
        .into_iter()
        .rev()
        .map(|d| FileDeletionDto {
            requested_by: people.person(&d.requested_by),
            requested_at: d.requested_at.0,
            kinds: d
                .kinds
                .iter()
                .map(|k| FileDeletionKindDto {
                    kind: k.kind.as_str(),
                    state: k.state.as_str(),
                    note: note(k),
                    objects: k.objects,
                    bytes: k.bytes,
                    finished_at: k.finished_at.map(|t| t.0),
                })
                .collect(),
            finished_at: d.finished_at.map(|t| t.0),
            id: d.id,
            reason: d.reason,
        })
        .collect()
}

/// The caller, and the org and repository of `run`. 404 for a Run that does not
/// exist or that the caller may not read, so this says nothing about it.
async fn reader(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
    run: &RunId,
) -> Result<(Caller, String, String), ApiError> {
    let caller = authenticate(st, headers, action).await?;
    let Some(scope) = run_scope(st.db.as_ref(), run).await else {
        return Err(ApiError::NotFound);
    };
    if !caller.may_globally(Action::Read) && !caller.may(st, Action::Read, &scope).await? {
        return Err(ApiError::NotFound);
    }
    let Scope::Project { org, name } = scope else {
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

/// Why stored outputs cannot be deleted on this server, if they cannot.
fn outputs_refused(service: &RunFileDeletions) -> Option<String> {
    let mode = service.depot_expiry;
    (mode != DepotExpiry::On).then(|| {
        format!(
            "this server deletes no stored outputs: `SCARAB_DEPOT_EXPIRY` \
             (`retention.depotExpiry` in the Helm values) is `{}`. Nothing was deleted; ask again \
             without `outputs`, or have an operator set it to `on`",
            mode.as_str()
        )
    })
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
    if reason.contains(char::is_control) {
        return Err(ApiError::BadRequest(
            "`reason` is one line, without control characters".into(),
        ));
    }
    Ok(reason)
}

/// What the person confirms, a line for each thing that happens.
fn to_confirm(kinds: &[RunFileKind], number: Option<i64>, org: &str, project: &str) -> Vec<String> {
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
    vec![
        format!(
            "deletes the {} of run{run} in {org}/{project}",
            what.join(", ")
        ),
        "nobody can read them through Scarab from now on, and this cannot be undone".into(),
    ]
}

/// Delete files of a run that has ended, before their retention ends. From this answer
/// on nobody can read or download them through Scarab; their bytes go after. The run,
/// its steps, results and events stay, and so does the record of this request. Until the
/// deletion is finished the run cannot be rerun, retried or pinned.
///
/// The bytes of stored outputs, uploaded files and secret inputs are blocked and not
/// deleted yet: nobody can read them, and a deletion that asks for them is not finished.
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
        (status = 403, description = "`step_up_required` (mode `action`); `browser_session_required`; not an admin of the org; the server asks for no passkeys; or `SCARAB_RUN_FILE_DELETION` is off"),
        (status = 404, description = "no such run, or you cannot read it"),
        (status = 409, description = "the run has not ended, is pinned, or has an unfinished deletion; or `outputs` is asked for and the server deletes no stored outputs. Nothing was deleted"),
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
    let mut kinds = Vec::new();
    if body.logs {
        kinds.push(RunFileKind::Logs);
    }
    if body.artifacts {
        kinds.push(RunFileKind::Artifacts);
    }
    if body.outputs {
        kinds.extend([
            RunFileKind::Outputs,
            RunFileKind::UploadedFiles,
            RunFileKind::SecretInputs,
        ]);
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
    if let Some(why) = outputs_refused(service).filter(|_| body.outputs) {
        return Err(ApiError::Conflict(why));
    }
    let number = st.db.run_number(&run).await?;
    guard
        .require_for_this_change(to_confirm(&kinds, number, &org, &project))
        .await?;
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
    let accepted = shown(&st, all).await.pop().ok_or(ApiError::NotFound)?;
    Ok((StatusCode::ACCEPTED, Json(accepted)))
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
        (status = 404, description = "no such run, or you cannot read it")
    )
)]
pub(crate) async fn list_file_deletions(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<FileDeletionDto>>, ApiError> {
    let run = RunId(id);
    reader(&st, &headers, Action::Read, &run).await?;
    let deletions = st.db.run_file_deletions(&run).await?;
    Ok(Json(shown(&st, deletions).await))
}

/// What to know before the files of a run are deleted: whether they can be, and which
/// other runs need its stored outputs. An output that another run needs any file of
/// stays whole. Admin of the run's org.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/file-deletions/preview",
    params(("id" = String, Path, description = "run id")),
    summary = "Which runs still need files of a run",
    responses(
        (status = 200, body = FileDeletionPreviewDto),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "no such run, or you cannot read it")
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
    let needed = service
        .db
        .outputs_needed(&run, &org)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(run = %run.0, error = %e, "could not read which runs need a run's outputs");
            None
        });
    let (outputs_needed, runs, more) = match needed {
        Some(n) => (Some(n.outputs), n.runs, n.more),
        None => (None, Vec::new(), true),
    };
    Ok(Json(FileDeletionPreviewDto {
        refused,
        outputs_refused: outputs_refused(service),
        outputs_needed,
        needed_by: runs
            .into_iter()
            .map(|(id, number)| NeedingRunDto { id: id.0, number })
            .collect(),
        needed_by_more: more,
    }))
}
