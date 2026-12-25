//! An org's Diagnoses and their Repairs (git-bug 38f1443):
//! `GET /v1/orgs/{org}/diagnoses`, `GET /v1/orgs/{org}/diagnoses/{id}`,
//! `POST /v1/orgs/{org}/diagnoses/{id}/repair`, and
//! `POST /v1/orgs/{org}/diagnoses/moves`, which checks a Project's move to
//! another connection and records it as a Diagnosis (git-bug ea2fa30).
//! [`bulk_moves`] checks and repairs the moves of many Projects at once.
//!
//! Only an org admin reads or repairs them. A Repair asks for a passkey each
//! time (`diagnosis.repair`), and its body names the facts the admin saw
//! (`expect`): the server applies the Diagnosis's own stored facts, and
//! only when they are the ones confirmed. Before it applies them it reads
//! the forge again, as each kind's module says ([`recreated`],
//! [`connection_move`]). The change and its record in the
//! OrgSecurityEventLog (`repair.applied`) are one transaction.

/// The moves of many Projects from one connection to another.
pub(crate) mod bulk_moves;
/// A Project's move to another connection of its Org.
pub(crate) mod connection_move;
/// A repository created again on the forge.
mod recreated;

pub use bulk_moves::{
    CheckMovesRequest, CheckMovesResultDto, CheckedMoveDto, CheckedMoveOutcome, ConfirmedMove,
    MoveOutcome, MovedProjectDto, RepairMovesRequest, RepairMovesResultDto,
};
pub use connection_move::MoveRequest;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_identity::{security_event_kind as kind, Action};
use scarab_project::repair::{
    ClearedBecause, Diagnosis, DiagnosisFacts, DiagnosisState, DiagnosisStore, RepairRefused,
};

use crate::auth::authorize_scoped_caller;
use crate::base::error::{ApiError, StrictJson};
use crate::state::AppState;
use crate::step_up::ops::{Op, DIAGNOSIS_REPAIR};
use crate::step_up::GuardCtx;

/// How many closed Diagnoses a list shows.
const CLOSED_SHOWN: u32 = 50;

/// What a Diagnosis saw, by kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DiagnosisFactsDto {
    /// A repository deleted on the forge and created again under a
    /// Project's name.
    RepositoryRecreated {
        /// The connection the Project is bound through.
        connection_id: String,
        owner: String,
        name: String,
        /// The forge id the Project records.
        recorded_id: u64,
        /// The forge id the name answers now.
        new_id: u64,
        /// The id of the account that owns the new repository, when the
        /// forge reported it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_owner_id: Option<u64>,
        /// That account's login, when the forge reported it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_owner_login: Option<String>,
        /// When the new repository was created (RFC 3339), when the forge
        /// reported it. Neither GitHub nor Forgejo reports who created it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        new_created_at: Option<String>,
    },
    /// A Project's move to another connection of its Org, on the same forge
    /// and account, checked on the forge through the new connection.
    ConnectionMove {
        owner: String,
        name: String,
        /// The connection the Project is bound through now.
        from_connection_id: String,
        /// The connection it moves to.
        to_connection_id: String,
        /// The forge id the Project records; through the new connection the
        /// forge answered the same.
        forge_repo_id: u64,
        /// The account both connections serve, and that owns the repository.
        account_id: u64,
        /// That account's login, when the forge reported it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account_login: Option<String>,
        /// The GitHub installation the new connection uses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_installation_id: Option<u64>,
        /// The registered GitHub App the new connection uses.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_github_app_id: Option<u64>,
    },
}

impl From<&DiagnosisFacts> for DiagnosisFactsDto {
    fn from(f: &DiagnosisFacts) -> Self {
        match f {
            DiagnosisFacts::RepositoryRecreated(f) => Self::RepositoryRecreated {
                connection_id: f.connection_id.clone(),
                owner: f.owner.clone(),
                name: f.name.clone(),
                recorded_id: f.recorded_id,
                new_id: f.new_id,
                new_owner_id: f.new_owner_id,
                new_owner_login: f.new_owner_login.clone(),
                new_created_at: f.new_created_at.clone(),
            },
            DiagnosisFacts::ConnectionMove(f) => Self::ConnectionMove {
                owner: f.owner.clone(),
                name: f.name.clone(),
                from_connection_id: f.from_connection_id.clone(),
                to_connection_id: f.to_connection_id.clone(),
                forge_repo_id: f.forge_repo_id,
                account_id: f.account_id,
                account_login: f.account_login.clone(),
                to_installation_id: f.to_installation_id,
                to_github_app_id: f.to_github_app_id,
            },
        }
    }
}

/// One Diagnosis.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DiagnosisDto {
    pub id: String,
    pub org: String,
    /// One plain line saying what was found.
    pub summary: String,
    /// `open`, `repaired` or `cleared`.
    pub state: String,
    /// Why it was cleared: `condition_gone`, `superseded`,
    /// `project_disabled`, `project_moved`, `repository_gone` or `expired`
    /// (a move nobody applied within a day).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleared_because: Option<String>,
    /// Who repaired it: a Principal id, or `operator:repair`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repaired_by: Option<String>,
    /// The Diagnosis that replaced it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Unix ms.
    pub opened_at: i64,
    /// Unix ms: when the problem was last seen.
    pub last_seen_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<i64>,
    pub facts: DiagnosisFactsDto,
}

impl From<&Diagnosis> for DiagnosisDto {
    fn from(d: &Diagnosis) -> Self {
        Self {
            id: d.id.clone(),
            org: d.org.clone(),
            summary: d.facts.summary(),
            state: d.state.to_string(),
            cleared_because: d.cleared_because.map(|c| c.to_string()),
            repaired_by: d.repaired_by.clone(),
            superseded_by: d.superseded_by.clone(),
            opened_at: d.opened_at,
            last_seen_at: d.last_seen_at,
            closed_at: d.closed_at,
            facts: (&d.facts).into(),
        }
    }
}

/// An org's Diagnoses: every open one, then the latest closed ones.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DiagnosisListDto {
    pub open: Vec<DiagnosisDto>,
    pub closed: Vec<DiagnosisDto>,
}

/// What the forge says now of an open Diagnosis, read for its review.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DiagnosisReviewDto {
    /// The id the forge answers for the name now; absent when it could not
    /// be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_answers_id: Option<u64>,
    /// The name the repository the Project records has now, when it still
    /// exists under another name: it was renamed, not deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_repository_now: Option<String>,
    /// Why the Repair would be refused now; absent when it would be
    /// applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    /// What to know beside what the Repair changes, one line each (for a
    /// move: what stays with the old connection, configuration to edit).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// One Diagnosis, with what the forge says of it now when it is open.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DiagnosisDetailDto {
    pub diagnosis: DiagnosisDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<DiagnosisReviewDto>,
}

/// `POST …/repair` body: the facts the admin confirms, as the Diagnosis
/// showed them.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RepairRequest {
    pub expect: DiagnosisFactsDto,
}

impl crate::base::error::BodyRules for RepairRequest {}

/// What a Repair did.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RepairResultDto {
    pub diagnosis: DiagnosisDto,
    /// What is left for a person to do, one line each (a webhook that could
    /// not be registered or removed, configuration to edit).
    pub follow_up: Vec<String>,
}

/// The caller, when it may administer `org`.
async fn org_admin(
    st: &AppState,
    headers: &HeaderMap,
    org: &str,
) -> Result<crate::auth::Caller, ApiError> {
    let scope = scarab_identity::Scope::Org(org.to_string());
    authorize_scoped_caller(st, headers, Action::Administer, Some(&scope)).await
}

fn store_err(e: scarab_project::repair::RepairError) -> ApiError {
    ApiError::Db(scarab_engine::DbError::Other(e.to_string()))
}

/// The Diagnosis `id` of `org`; 404 for another org's.
async fn diagnosis_of(
    store: &dyn DiagnosisStore,
    org: &str,
    id: &str,
) -> Result<Diagnosis, ApiError> {
    store
        .get(id)
        .await
        .map_err(store_err)?
        .filter(|d| d.org == org)
        .ok_or(ApiError::NotFound)
}

/// List an org's Diagnoses.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/diagnoses",
    params(("org" = String, Path, description = "org")),
    summary = "List an org's Diagnoses (admin)",
    responses(
        (status = 200, body = DiagnosisListDto),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "this server keeps no Diagnoses")
    )
)]
pub(crate) async fn list_diagnoses(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<DiagnosisListDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let all = store
        .list(Some(&org), CLOSED_SHOWN)
        .await
        .map_err(store_err)?;
    let (open, closed): (Vec<_>, Vec<_>) =
        all.iter().partition(|d| d.state == DiagnosisState::Open);
    Ok(Json(DiagnosisListDto {
        open: open.into_iter().map(DiagnosisDto::from).collect(),
        closed: closed.into_iter().map(DiagnosisDto::from).collect(),
    }))
}

/// One of an org's Diagnoses. An open one is read against the forge: the
/// id the name answers now, the name the recorded repository has now, and
/// whether the Repair would be refused.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/diagnoses/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the Diagnosis's id")
    ),
    summary = "Read one of an org's Diagnoses, with what the forge says now (admin)",
    responses(
        (status = 200, body = DiagnosisDetailDto),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "no such Diagnosis in the org")
    )
)]
pub(crate) async fn get_diagnosis(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<DiagnosisDetailDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let d = diagnosis_of(store.as_ref(), &org, &id).await?;
    let review = if d.state == DiagnosisState::Open {
        Some(match &d.facts {
            DiagnosisFacts::RepositoryRecreated(f) => recreated::review(&st, f).await,
            DiagnosisFacts::ConnectionMove(f) => connection_move::review(&st, &org, f).await,
        })
    } else {
        None
    };
    Ok(Json(DiagnosisDetailDto {
        diagnosis: (&d).into(),
        review,
    }))
}

/// Repair a Diagnosis. For a repository created again on the forge, the
/// new repository becomes the Project; for a move, the Project is bound
/// through the new connection. Either way its secrets, Environment
/// overlays, privilege grants, role bindings, library trust and Run history
/// stay with the Project. Events refused before are not replayed. For a
/// Forgejo connection, the webhook is put on the repository.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/diagnoses/{id}/repair",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the Diagnosis's id")
    ),
    request_body = RepairRequest,
    summary = "Repair a Diagnosis (admin; a passkey each time)",
    responses(
        (status = 200, body = RepairResultDto),
        (status = 400, description = "`expect` is not the Diagnosis's facts (plain text); nothing changed"),
        (status = 403, description = "not an admin of the org, or `step_up_required`"),
        (status = 404, description = "no such Diagnosis in the org"),
        (status = 409, description = "JSON `{code, message}`: `diagnosis_closed` (repaired or cleared already), `diagnosis_stale` (the forge or the Project no longer matches its facts; it was closed or replaced), `repair_blocked` (the Repair would hand the Project to the wrong repository or account, or a move waits for a Diagnosis of a repository created again); for a move, `connection_mismatch` (the connections are not of one forge and one known account, or the target's GitHub App is another Org's or not registered), `app_webhook_unconfirmed` (GitHub has not confirmed the target App's webhook), `ids_differ` (through the new connection the forge answers another repository id), `owner_differs` (another account owns the repository), `not_reached` (the new connection does not reach the repository: GitHub refused its installation a token for the repository's id), `hook_failed` (the new connection's webhook could not be put on the repository) or `forge_unread` (the forge or the registry could not be read, or the forge is limiting requests). Nothing changed")
    )
)]
pub(crate) async fn repair_diagnosis(
    State(st): State<AppState>,
    guard: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(req): StrictJson<RepairRequest>,
) -> Result<Json<RepairResultDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let d = diagnosis_of(store.as_ref(), &org, &id).await?;
    if d.state != DiagnosisState::Open {
        return Err(closed(&d));
    }
    if req.expect != DiagnosisFactsDto::from(&d.facts) {
        return Err(ApiError::BadRequest(
            "`expect` is not this Diagnosis's facts: reload it and confirm what it shows".into(),
        ));
    }
    let now = st.clock.now().await.0;
    let target = match &d.facts {
        DiagnosisFacts::RepositoryRecreated(f) => recreated::target(f),
        DiagnosisFacts::ConnectionMove(f) => connection_move::target(f),
    };
    let confirmation = guard.and_then(|Extension(g)| g.confirmation_id());
    let event = repair_event(&caller, &DIAGNOSIS_REPAIR, &org, target, confirmation, now);
    let r = Repairing {
        st: &st,
        store: store.as_ref(),
        id: &id,
        org: &org,
        by: caller.principal.subject.clone(),
        event,
        now,
    };
    let (repaired, follow_up) = match &d.facts {
        DiagnosisFacts::RepositoryRecreated(f) => recreated::repair(r, f).await?,
        DiagnosisFacts::ConnectionMove(f) => connection_move::repair(r, f).await?,
    };
    Ok(Json(RepairResultDto {
        diagnosis: (&repaired).into(),
        follow_up,
    }))
}

/// The record of a Repair of `target` that `caller` applies under operation
/// `op`, confirmed by `confirmation`.
fn repair_event(
    caller: &crate::auth::Caller,
    op: &Op,
    org: &str,
    target: String,
    confirmation: Option<String>,
    now: i64,
) -> scarab_identity::SecurityEvent {
    let mut event = crate::step_up::event(
        kind::REPAIR_APPLIED,
        &caller.principal.subject,
        caller.event_label(),
        Some(org.to_string()),
        now,
    );
    event.op = Some(op.id.to_string());
    event.target = Some(target);
    event.confirmation_id = confirmation;
    event.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    event
}

/// A Repair past the checks every kind shares: the caller is an admin of
/// the org, the Diagnosis is open and `expect` is its facts.
struct Repairing<'a> {
    st: &'a AppState,
    store: &'a dyn DiagnosisStore,
    id: &'a str,
    org: &'a str,
    by: String,
    /// The record, its target set.
    event: scarab_identity::SecurityEvent,
    now: i64,
}

fn conflict(code: &'static str, message: String) -> ApiError {
    ApiError::Coded {
        status: StatusCode::CONFLICT,
        code,
        message,
    }
}

fn closed(d: &Diagnosis) -> ApiError {
    let how = match (d.state, d.cleared_because) {
        (DiagnosisState::Repaired, _) => "it was repaired already".to_string(),
        (_, Some(ClearedBecause::Superseded)) => format!(
            "it was replaced by Diagnosis {}",
            d.superseded_by.as_deref().unwrap_or("(unknown)")
        ),
        (_, Some(why)) => format!("it was closed ({why})"),
        _ => "it is closed".to_string(),
    };
    conflict(
        "diagnosis_closed",
        format!("Diagnosis {} cannot be repaired: {how}", d.id),
    )
}

fn refusal(refused: RepairRefused) -> ApiError {
    match refused {
        RepairRefused::NotFound => ApiError::NotFound,
        RepairRefused::NotOpen(d) => closed(&d),
        RepairRefused::NoLongerHolds(why) => conflict(
            "diagnosis_stale",
            format!(
                "the Project no longer matches the Diagnosis ({why}); it was closed and \
                 nothing was changed"
            ),
        ),
        RepairRefused::Blocked(why) => conflict("repair_blocked", why),
    }
}
