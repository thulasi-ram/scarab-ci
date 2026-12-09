//! A Project's move to another connection of its Org (git-bug ea2fa30): an
//! org admin asks for it (`POST /v1/orgs/{org}/diagnoses/moves`), the
//! server checks it on the forge through the new connection and records it
//! as an open `connection_move` Diagnosis, and the admin repairs that
//! Diagnosis with a passkey like any other. What the forge must confirm is
//! [`crate::base::forge::connection_move`]'s.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use utoipa::ToSchema;

use scarab_forge::RepoRef;
use scarab_project::repair::{ConnectionMove, Diagnosis, DiagnosisFacts, Noted, RepairHow};

use super::{
    conflict, diagnosis_of, org_admin, refusal, store_err, DiagnosisDetailDto, DiagnosisReviewDto,
    Repairing,
};
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::connection_move::{self as moves, MovePorts, MoveRefusal};
use crate::state::AppState;

/// `POST …/diagnoses/moves` body: the Project and the connection it is to
/// be bound through.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveRequest {
    /// The Project's repository owner (the Org's name on the forge).
    pub owner: String,
    pub name: String,
    /// A connection of the Org, on the same forge and account.
    pub to_connection_id: String,
}

impl crate::base::error::BodyRules for MoveRequest {}

/// What a move reads and writes, from the server's state; `None` when the
/// server keeps no forge registry.
pub(crate) fn ports(st: &AppState) -> Option<MovePorts<'_>> {
    Some(MovePorts {
        connections: st.connections.as_deref()?,
        github_apps: st.github_apps.as_deref(),
        forge: st.forge.as_ref(),
        adapters: st.forge_adapters.as_deref(),
        secrets: st.secrets.as_deref(),
        public_url: &st.public_url,
    })
}

fn refused(r: MoveRefusal) -> ApiError {
    match r.code {
        "not_found" => ApiError::NotFound,
        "connection_mismatch"
        | "ids_differ"
        | "owner_differs"
        | "not_reached"
        | "app_webhook_unconfirmed" => conflict("move_refused", r.message),
        code => conflict(code, r.message),
    }
}

/// Check a move of a Project to another connection of the org, and record
/// it for review. Through the new connection the forge must answer the
/// repository id the Project records, owned by the account both connections
/// serve; a GitHub App connection must be granted a token for that
/// repository id. Nothing moves until the Diagnosis this opens is repaired.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/diagnoses/moves",
    params(("org" = String, Path, description = "org")),
    request_body = MoveRequest,
    summary = "Check a Project's move to another connection, for review (admin)",
    responses(
        (status = 201, body = DiagnosisDetailDto),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "no such Project or connection in the org"),
        (status = 409, description = "JSON `{code, message}`: `move_refused` (the connections or the forge's answers do not allow the move), `repair_blocked` (the Project has an open Diagnosis of a repository created again), `forge_unread` (the forge could not be read) or `diagnosis_stale` (the Project changed while it was checked). Nothing was recorded")
    )
)]
pub(crate) async fn check_move(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<MoveRequest>,
) -> Result<(StatusCode, Json<DiagnosisDetailDto>), ApiError> {
    org_admin(&st, &headers, &org).await?;
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let ports = ports(&st).ok_or(ApiError::NotFound)?;
    let repo = RepoRef {
        owner: req.owner,
        name: req.name,
    };
    // Another Org's Diagnosis is not disclosed: its Project is not found.
    let recreated = store.open_for_repository(&repo).await.map_err(store_err)?;
    if let Some(open) = recreated.filter(|d| d.org == org) {
        return Err(conflict("repair_blocked", recreated_first(&repo, &open.id)));
    }
    let checked = moves::check(ports, &org, &repo, &req.to_connection_id)
        .await
        .map_err(refused)?;
    let facts = checked.facts;
    let now = st.clock.now().await.0;
    let id =
        match store
            .note(&DiagnosisFacts::ConnectionMove(facts.clone()), now)
            .await
            .map_err(store_err)?
        {
            Noted::Opened(id) | Noted::Seen(id) => id,
            Noted::NotHeld => return Err(conflict(
                "diagnosis_stale",
                "the Project or a connection changed while the move was checked; check it again"
                    .to_string(),
            )),
        };
    let d = diagnosis_of(store.as_ref(), &org, &id).await?;
    let notes = checked.notes;
    Ok((
        StatusCode::CREATED,
        Json(DiagnosisDetailDto {
            diagnosis: (&d).into(),
            review: Some(DiagnosisReviewDto {
                forge_answers_id: Some(facts.forge_repo_id),
                recorded_repository_now: None,
                blocked: None,
                notes,
            }),
        }),
    ))
}

fn recreated_first(repo: &RepoRef, id: &str) -> String {
    format!(
        "{}/{} has an open Diagnosis of a repository created again on the forge ({id}): repair \
         it or let it clear first, then check the move again",
        repo.owner, repo.name
    )
}

/// What the forge says now of the move `f`, for its review. Changes
/// nothing on the forge.
pub(super) async fn review(st: &AppState, org: &str, f: &ConnectionMove) -> DiagnosisReviewDto {
    let Some(ports) = ports(st) else {
        return DiagnosisReviewDto {
            forge_answers_id: None,
            recorded_repository_now: None,
            blocked: Some("this server keeps no forge registry".into()),
            notes: Vec::new(),
        };
    };
    let (on_forge, notes) = moves::review(ports, org, f).await;
    let blocked = match recreated_open(st, f).await {
        Some(id) => Some(recreated_first(&f.repo(), &id)),
        None => on_forge,
    };
    DiagnosisReviewDto {
        forge_answers_id: blocked.is_none().then_some(f.forge_repo_id),
        recorded_repository_now: None,
        blocked,
        notes,
    }
}

async fn recreated_open(st: &AppState, f: &ConnectionMove) -> Option<String> {
    let store = crate::api::forge::repo_identity::diagnoses(st)?;
    store
        .open_for_repository(&f.repo())
        .await
        .ok()
        .flatten()
        .map(|d| d.id)
}

/// The record's target: the Project and both connections.
pub(super) fn target(f: &ConnectionMove) -> String {
    format!(
        "{}/{} id {}: {} -> {}",
        f.owner, f.name, f.forge_repo_id, f.from_connection_id, f.to_connection_id
    )
}

/// Repair the move `f`: confirm it on the forge (for a Forgejo target, put
/// the new connection's webhook on the repository), apply it, then remove
/// the old webhook. What is left for a person.
pub(super) async fn repair(
    r: Repairing<'_>,
    f: &ConnectionMove,
) -> Result<(Diagnosis, Vec<String>), ApiError> {
    let ports = ports(r.st).ok_or(ApiError::NotFound)?;
    if let Some(id) = recreated_open(r.st, f).await {
        return Err(conflict("repair_blocked", recreated_first(&f.repo(), &id)));
    }
    let hook_ready = moves::confirm(ports, r.org, f).await.map_err(refused)?;
    let how = RepairHow {
        by: r.by.clone(),
        confirmed_on_forge: true,
        owner_unchecked: false,
        hook_ready,
    };
    let applied = r
        .store
        .apply(r.id, &how, &r.event, r.now)
        .await
        .map_err(store_err);
    let follow_up = moves::settle(ports, f, hook_ready, matches!(applied, Ok(Ok(_)))).await;
    let repaired = match applied {
        Ok(Ok(d)) => d,
        Ok(Err(refused_)) => return Err(refusal(refused_)),
        Err(e) => return Err(e),
    };
    tracing::info!(
        diagnosis = %r.id,
        org = %r.org,
        repo = %format!("{}/{}", f.owner, f.name),
        from = %f.from_connection_id,
        to = %f.to_connection_id,
        "repair: the Project is bound through another connection now"
    );
    Ok((repaired, follow_up))
}
