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
use scarab_identity::security_event_kind as kind;
use scarab_project::repair::{
    ConnectionMove, Diagnosis, DiagnosisFacts, DiagnosisState, Noted, RepairHow,
};

use super::{
    conflict, diagnosis_of, org_admin, refusal, store_err, DiagnosisDetailDto, DiagnosisReviewDto,
    Repairing,
};
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::connection_move::{self as moves, MovePorts, MoveRefusal, RefusalCode};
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
        adapters: st.forge_adapters.as_deref(),
        secrets: st.secrets.as_deref(),
        public_url: &st.public_url,
    })
}

fn refused(r: MoveRefusal) -> ApiError {
    match r.code {
        RefusalCode::NotFound => ApiError::NotFound,
        code => conflict(code.as_str(), r.message),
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
        (status = 201, body = DiagnosisDetailDto, description = "a new open move"),
        (status = 200, body = DiagnosisDetailDto, description = "the same move was open already; it is the one shown"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "no such Project or connection in the org"),
        (status = 409, description = "JSON `{code, message}`: `connection_mismatch`, `app_webhook_unconfirmed`, `ids_differ`, `owner_differs`, `not_reached` or `forge_unread` (see the Repair's answer), `repair_blocked` (the Project has an open Diagnosis of a repository created again) or `diagnosis_stale` (the Project changed while it was checked). Nothing was recorded")
    )
)]
pub(crate) async fn check_move(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<MoveRequest>,
) -> Result<(StatusCode, Json<DiagnosisDetailDto>), ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let ports = ports(&st).ok_or(ApiError::NotFound)?;
    let repo = RepoRef {
        owner: req.owner,
        name: req.name,
    };
    // Another Org's Diagnosis is not disclosed: its Project is not found.
    let recreated = store.open_recreated_for(&repo).await.map_err(store_err)?;
    if let Some(open) = recreated.filter(|d| d.org == org) {
        return Err(conflict("repair_blocked", recreated_first(&repo, &open.id)));
    }
    let checked = moves::check(ports, &org, &repo, &req.to_connection_id)
        .await
        .map_err(refused)?;
    let facts = checked.facts;
    // The move of this Project open before, which a move to another
    // connection replaces: named in the record.
    let open_before = store
        .list(Some(&org), 0)
        .await
        .map_err(store_err)?
        .into_iter()
        .find(|d| {
            d.state == DiagnosisState::Open
                && matches!(&d.facts, DiagnosisFacts::ConnectionMove(m)
                    if m.owner == facts.owner && m.name == facts.name)
        })
        .map(|d| d.id);
    let now = st.clock.now().await.0;
    let (id, status) =
        match store
            .note(&DiagnosisFacts::ConnectionMove(facts.clone()), now)
            .await
            .map_err(store_err)?
        {
            Noted::Opened(id) => (id, StatusCode::CREATED),
            Noted::Seen(id) => (id, StatusCode::OK),
            Noted::NotHeld => return Err(conflict(
                "diagnosis_stale",
                "the Project or a connection changed while the move was checked; check it again"
                    .to_string(),
            )),
        };
    if let Some(log) = st.security_events.as_deref() {
        let mut ev = crate::step_up::event(
            kind::MOVE_REQUESTED,
            &caller.principal.subject,
            caller.event_label(),
            Some(org.clone()),
            now,
        );
        ev.op = Some(crate::step_up::ops::DIAGNOSIS_MOVE_CHECK.id.to_string());
        ev.target = Some(target(&facts));
        ev.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
        ev.detail = serde_json::json!({
            "diagnosis": id,
            "opened": status == StatusCode::CREATED,
            "replaced": open_before.filter(|before| *before != id),
        });
        // The Diagnosis is stored; this record is best effort.
        if let Err(e) = log.append(&ev).await {
            tracing::error!(error = %e, org, "diagnosis.move_requested could not be recorded");
        }
    }
    let d = diagnosis_of(store.as_ref(), &org, &id).await?;
    Ok((
        status,
        Json(DiagnosisDetailDto {
            diagnosis: (&d).into(),
            review: Some(DiagnosisReviewDto {
                forge_answers_id: Some(facts.forge_repo_id),
                recorded_repository_now: None,
                blocked: None,
                notes: checked.notes,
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
        .open_recreated_for(&f.repo())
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
/// the old webhook. What is left for a person. A Repair refused here is
/// recorded (`repair.refused`), with what was done to the webhook.
pub(super) async fn repair(
    mut r: Repairing<'_>,
    f: &ConnectionMove,
) -> Result<(Diagnosis, Vec<String>), ApiError> {
    let ports = ports(r.st).ok_or(ApiError::NotFound)?;
    r.event.detail = moves::config_detail(ports.connections, f).await;
    if let Some(id) = recreated_open(r.st, f).await {
        let err = conflict("repair_blocked", recreated_first(&f.repo(), &id));
        record_refused(&r, &err, &moves::Settled::default()).await;
        return Err(err);
    }
    let hook_ready = match moves::confirm(ports, r.org, f).await {
        Ok(ready) => ready,
        Err(refusal) => {
            // A move no longer bound as checked is closed now, as the hourly
            // check would, so the answer's "it was closed" holds.
            if refusal.code == moves::RefusalCode::DiagnosisStale {
                crate::api::forge::repo_identity::sweep_diagnoses(r.st).await;
            }
            let err = refused(refusal);
            record_refused(&r, &err, &moves::Settled::default()).await;
            return Err(err);
        }
    };
    let how = RepairHow {
        by: r.by.clone(),
        confirmed_on_forge: true,
        owner_unchecked: false,
        hook_ready,
    };
    let applied = r.store.apply(r.id, &how, &r.event, r.now).await;
    let settled = moves::settle(ports, f, hook_ready, matches!(applied, Ok(Ok(_)))).await;
    let err = match applied {
        Ok(Ok(repaired)) => {
            tracing::info!(
                diagnosis = %r.id,
                org = %r.org,
                repo = %format!("{}/{}", f.owner, f.name),
                from = %f.from_connection_id,
                to = %f.to_connection_id,
                "repair: the Project is bound through another connection now"
            );
            return Ok((repaired, settled.follow_up));
        }
        Ok(Err(refused_)) => refusal(refused_),
        Err(e) => store_err(e),
    };
    record_refused(&r, &err, &settled).await;
    Err(err)
}

/// Record a refused Repair of a move: its reason, and what was done to the
/// webhook put for it.
async fn record_refused(r: &Repairing<'_>, err: &ApiError, settled: &moves::Settled) {
    let Some(log) = r.st.security_events.as_deref() else {
        return;
    };
    let mut ev = r.event.clone();
    ev.kind = kind::REPAIR_REFUSED.to_string();
    ev.detail = serde_json::json!({
        "diagnosis": r.id,
        "reason": match err {
            ApiError::Coded { code, message, .. } => format!("{code}: {message}"),
            ApiError::NotFound => "not_found: the Diagnosis or its Project is gone".to_string(),
            _ => "the Diagnosis store failed".to_string(),
        },
        "hook_put": settled.hook_withdrawn.is_some(),
        "hook_withdrawn": settled.hook_withdrawn,
        "follow_up": settled.follow_up,
    });
    if let Err(e) = log.append(&ev).await {
        tracing::error!(error = %e, diagnosis = %r.id, "repair.refused could not be recorded");
    }
}
