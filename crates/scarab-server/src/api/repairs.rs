//! An org's Diagnoses and their Repairs (git-bug 38f1443):
//! `GET /v1/orgs/{org}/diagnoses`, `GET /v1/orgs/{org}/diagnoses/{id}` and
//! `POST /v1/orgs/{org}/diagnoses/{id}/repair`.
//!
//! Only an org admin reads or repairs them. A Repair asks for a passkey each
//! time (`diagnosis.repair`), and its body names the facts the admin saw
//! (`expect`): the server applies the Diagnosis's own stored facts, and
//! only when they are the ones confirmed. Before it applies them it reads
//! the forge again: the name must still answer the new id, the repository
//! the Project recorded must not exist under another name, and the new
//! repository's owner must be the connection's account when both are
//! known. The change and its record in the OrgSecurityEventLog
//! (`repair.applied`) are one transaction.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_forge::{ForgeError, RepoRef};
use scarab_identity::{security_event_kind as kind, Action};
use scarab_project::repair::{
    ClearedBecause, Diagnosis, DiagnosisFacts, DiagnosisState, DiagnosisStore, Noted, Observation,
    RepairHow, RepairRefused, RepositoryRecreated,
};

use crate::auth::authorize_scoped_caller;
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::connections_config::connection_adapter;
use crate::state::AppState;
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
    /// `project_disabled`, `project_moved` or `repository_gone`.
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
    /// not be registered on the new repository).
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
        let DiagnosisFacts::RepositoryRecreated(f) = &d.facts;
        let live = live_check(&st, f).await;
        Some(DiagnosisReviewDto {
            forge_answers_id: live.answer.as_ref().ok().map(|a| a.id),
            recorded_repository_now: live
                .renamed_to
                .as_ref()
                .map(|r| format!("{}/{}", r.owner, r.name)),
            blocked: live.refusal(f).map(|(_, why)| why),
        })
    } else {
        None
    };
    Ok(Json(DiagnosisDetailDto {
        diagnosis: (&d).into(),
        review,
    }))
}

/// What the forge says now of a recreated repository's Diagnosis.
struct LiveCheck {
    /// The forge's answer for the name.
    answer: Result<scarab_forge::RepoIdentityRead, ForgeError>,
    /// The name the recorded repository has now, when it still exists.
    renamed_to: Option<RepoRef>,
    /// The recorded repository's lookup failed for another reason than
    /// "no such id" or "this adapter cannot look".
    rename_unread: Option<ForgeError>,
}

impl LiveCheck {
    /// Why a Repair would be refused now, with its code; `None` when the
    /// forge confirms the facts.
    fn refusal(&self, f: &RepositoryRecreated) -> Option<(&'static str, String)> {
        let label = format!("{}/{}", f.owner, f.name);
        match &self.answer {
            Err(ForgeError::NotFound(_)) => {
                return Some((
                    "diagnosis_stale",
                    format!("the forge has no repository {label} any more; nothing was changed"),
                ))
            }
            Err(e) => {
                return Some((
                    "forge_unread",
                    format!("the forge could not say which repository {label} is: {e}"),
                ))
            }
            Ok(a) if a.id == f.recorded_id => {
                return Some((
                    "diagnosis_stale",
                    format!(
                        "the forge answers id {} for {label} again, the one the Project records: \
                         there is nothing to repair",
                        a.id
                    ),
                ))
            }
            Ok(a) if a.id != f.new_id => {
                return Some((
                    "diagnosis_stale",
                    format!(
                        "the forge answers id {} for {label} now, not {}: the repository was \
                         created again once more; review the new Diagnosis",
                        a.id, f.new_id
                    ),
                ))
            }
            Ok(a) if owner_changed(f, a.owner_id) => {
                return Some((
                    "diagnosis_stale",
                    format!(
                        "the new {label} has another owner on the forge since it was \
                         diagnosed; review the new Diagnosis"
                    ),
                ))
            }
            Ok(_) => {}
        }
        if let Some(now) = &self.renamed_to {
            return Some((
                "repair_blocked",
                format!(
                    "repository id {} is not deleted: it is {}/{} on the forge now, renamed \
                     away from {label}. The new {label} is another repository. Rename it back on \
                     the forge, or enable {}/{} as its own Project; disable {label} if it should \
                     not run",
                    f.recorded_id, now.owner, now.name, now.owner, now.name
                ),
            ));
        }
        if let Some(e) = &self.rename_unread {
            return Some((
                "forge_unread",
                format!(
                    "the forge could not say whether repository id {} still exists under another \
                     name: {e}",
                    f.recorded_id
                ),
            ));
        }
        None
    }
}

/// Read the forge for `f`: the name's answer, and what became of the
/// recorded repository.
async fn live_check(st: &AppState, f: &RepositoryRecreated) -> LiveCheck {
    let repo = f.repo();
    let conn = match st.connections.as_ref() {
        Some(c) => c.get_connection(&f.connection_id).await.ok().flatten(),
        None => None,
    };
    let Some(conn) = conn else {
        let e = ForgeError::Api(format!("connection `{}` is gone", f.connection_id));
        return LiveCheck {
            answer: Err(e),
            renamed_to: None,
            rename_unread: None,
        };
    };
    let forge =
        match connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await {
            Ok(forge) => forge,
            Err(_) => {
                return LiveCheck {
                    answer: Err(ForgeError::Api(format!(
                        "no forge adapter for connection `{}`",
                        conn.id
                    ))),
                    renamed_to: None,
                    rename_unread: None,
                }
            }
        };
    let answer = forge.repository_identity(&repo).await;
    let (renamed_to, rename_unread) = match forge.repository_named_by_id(&repo, f.recorded_id).await
    {
        Ok(now) if now != repo => (Some(now), None),
        Ok(_) | Err(ForgeError::NotFound(_)) | Err(ForgeError::Unsupported(_)) => (None, None),
        Err(e) => (None, Some(e)),
    };
    LiveCheck {
        answer,
        renamed_to,
        rename_unread,
    }
}

/// Repair a Diagnosis: for a repository created again on the forge, make
/// the new repository the Project. Its secrets, Environment overlays,
/// privilege grants, role bindings, library trust and Run history stay with
/// the Project and apply to the new repository. Events refused before are
/// not replayed. For a Forgejo connection, the webhook is registered on the
/// new repository.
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
        (status = 409, description = "JSON `{code, message}`: `diagnosis_closed` (repaired or cleared already), `diagnosis_stale` (the forge or the Project no longer matches its facts; it was closed or replaced), `repair_blocked` (the Repair would hand the Project to the wrong repository or account) or `forge_unread` (the forge could not be read). Nothing changed")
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
    let DiagnosisFacts::RepositoryRecreated(f) = &d.facts;
    let live = live_check(&st, f).await;
    let now = st.clock.now().await.0;
    if let Some((code, message)) = live.refusal(f) {
        settle_stale(store.as_ref(), f, &live, now).await;
        return Err(conflict(code, message));
    }
    let owner_unchecked = owner_check(&st, &id, f).await?;
    let mut ev = crate::step_up::event(
        kind::REPAIR_APPLIED,
        &caller.principal.subject,
        caller.event_label(),
        Some(org.clone()),
        now,
    );
    ev.op = Some(crate::step_up::ops::DIAGNOSIS_REPAIR.id.to_string());
    ev.target = Some(format!(
        "{}/{} id {} -> {}",
        f.owner, f.name, f.recorded_id, f.new_id
    ));
    ev.confirmation_id = guard.and_then(|Extension(g)| g.confirmation_id());
    ev.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    let how = RepairHow {
        by: caller.principal.subject.clone(),
        confirmed_on_forge: true,
        owner_unchecked,
    };
    let repaired = match store.apply(&id, &how, &ev, now).await.map_err(store_err)? {
        Ok(d) => d,
        Err(refused) => return Err(refusal(refused)),
    };
    tracing::info!(
        diagnosis = %id,
        org = %org,
        repo = %format!("{}/{}", f.owner, f.name),
        recorded = f.recorded_id,
        new = f.new_id,
        "repair: the new repository is the Project now"
    );
    let mut follow_up = Vec::new();
    if let Some(line) = register_new_hook(&st, f).await {
        follow_up.push(line);
    }
    Ok(Json(RepairResultDto {
        diagnosis: (&repaired).into(),
        follow_up,
    }))
}

/// After a live check refused the Repair, bring the Diagnosis in line with
/// what the forge said: close it, or open the one that replaces it.
/// Whether the forge names another owner for the diagnosed new repository
/// than the Diagnosis recorded (both known).
fn owner_changed(f: &RepositoryRecreated, now: Option<u64>) -> bool {
    now.is_some() && f.new_owner_id.is_some() && now != f.new_owner_id
}

async fn settle_stale(
    store: &dyn DiagnosisStore,
    f: &RepositoryRecreated,
    live: &LiveCheck,
    at: i64,
) {
    let repo = f.repo();
    let result = match &live.answer {
        Err(ForgeError::NotFound(_)) => store
            .observe(&Observation::RepositoryGone { repo }, at)
            .await
            .map(|_| ()),
        Ok(a) if a.id == f.recorded_id => store
            .observe(&Observation::RepositoryId { repo, id: a.id }, at)
            .await
            .map(|_| ()),
        // Created again once more, or the same new repository under
        // another owner: the new facts replace the Diagnosis.
        Ok(a) if a.id != f.new_id || owner_changed(f, a.owner_id) => {
            let facts = DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
                new_id: a.id,
                new_owner_id: a.owner_id,
                new_owner_login: a.owner_login.clone(),
                new_created_at: a.created_at.clone(),
                ..f.clone()
            });
            store.note(&facts, at).await.map(|n| {
                if let Noted::Opened(id) = n {
                    tracing::warn!(diagnosis = %id, "the repository changed on the forge since it was diagnosed; a new Diagnosis replaces the old one");
                }
            })
        }
        _ => Ok(()),
    };
    if let Err(e) = result {
        tracing::warn!(error = %e, "the Diagnosis could not be brought up to date");
    }
}

/// Whether the Repair must go ahead without comparing the new repository's
/// owner with the connection's account (red team B1). A Forgejo
/// connection whose account is unknown tries to record it first. When the
/// owner still cannot be compared and the connection has other
/// repositories an admin's read ties to its account, the Repair is
/// refused: the new id would otherwise stand beside them unchecked. The
/// refusal names what helps: a re-sync records a Forgejo account, GitHub
/// reports its own with a delivery, and an owner the forge did not report
/// leaves only the operator's `--owner-unchecked`. Otherwise it goes ahead,
/// and the store marks the new id unproven.
async fn owner_check(st: &AppState, id: &str, f: &RepositoryRecreated) -> Result<bool, ApiError> {
    let Some(connections) = st.connections.as_deref() else {
        return Ok(true);
    };
    let Some(mut conn) = connections
        .get_connection(&f.connection_id)
        .await
        .map_err(|e| ApiError::Db(scarab_engine::DbError::Other(e.to_string())))?
    else {
        return Ok(true);
    };
    if conn.kind == scarab_forge::ForgeKind::Forgejo && conn.account_id.is_none() {
        if let Ok(adapter) =
            connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await
        {
            if let Ok(Some(id)) = crate::base::oauth::forge_account::record_forgejo_account(
                connections,
                adapter.as_ref(),
                &conn,
                crate::base::oauth::forge_account::AccountProof::OwnsABoundRepository,
            )
            .await
            {
                conn.account_id = Some(id);
            }
        }
    }
    if f.new_owner_id.is_some() && conn.account_id.is_some() {
        return Ok(false);
    }
    let others = connections
        .admin_read_repo_ids(&conn.id, 50)
        .await
        .map_err(|e| ApiError::Db(scarab_engine::DbError::Other(e.to_string())))?
        .into_iter()
        .filter(|(r, _)| r.owner != f.owner || r.name != f.name)
        .count();
    if others > 0 {
        let operator = format!(
            "an operator can apply it with `scarab-server admin repair apply {id} \
             --owner-unchecked`"
        );
        let why = match (f.new_owner_id, conn.kind) {
            (None, _) => format!(
                "the forge did not report who owns the new {}/{}, so it cannot be compared with \
                 the account connection `{}` serves, and reading again will not change that; \
                 {operator}",
                f.owner, f.name, conn.id
            ),
            (Some(_), scarab_forge::ForgeKind::Forgejo) => format!(
                "the account connection `{}` serves is not known, so the owner of the new {}/{} \
                 cannot be compared with it. Re-sync the connection so its account is \
                 recorded, then repair again",
                conn.id, f.owner, f.name
            ),
            (Some(_), _) => format!(
                "the account connection `{}` serves is not known yet (GitHub reports it with the \
                 installation's next delivery), so the owner of the new {}/{} cannot be \
                 compared with it. Repair again once it is recorded, or {operator}",
                conn.id, f.owner, f.name
            ),
        };
        return Err(conflict(
            "repair_blocked",
            format!("{why}; nothing was changed"),
        ));
    }
    Ok(true)
}

/// Register the webhook on the new repository, for a Forgejo connection.
/// The line to show when it failed.
async fn register_new_hook(st: &AppState, f: &RepositoryRecreated) -> Option<String> {
    let conn = st
        .connections
        .as_ref()?
        .get_connection(&f.connection_id)
        .await
        .ok()
        .flatten()?;
    if conn.kind != scarab_forge::ForgeKind::Forgejo {
        return None;
    }
    match crate::api::forge::hooks::try_register_webhook(st, &conn, &f.repo(), Vec::new()).await {
        Ok(()) => None,
        Err(e) => Some(format!(
            "The webhook could not be registered on the new {}/{}: {e}. Press Register webhook \
             on its Settings tab (for a connection declared in configuration, the server's next \
             start registers it)",
            f.owner, f.name
        )),
    }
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
