//! The moves of many Projects from one connection of an Org to another
//! (git-bug cab52ae), in two requests:
//!
//! - `POST /v1/orgs/{org}/diagnoses/bulk-moves` checks each Project bound
//!   through the one connection as a single move is checked, and records
//!   each that passes as an open `connection_move` Diagnosis. A Project that
//!   is refused is reported and stops no other. A request checks a page of
//!   Projects; the client asks for the next one.
//! - `POST /v1/orgs/{org}/diagnoses/bulk-moves/repair` repairs a set of
//!   those Diagnoses with one passkey (`diagnosis.moves.repair`). Its body
//!   names both connections, what the new one is, and every Project with its
//!   repository id and Diagnosis, and the passkey confirms that body: a
//!   Project bound since, or one whose facts changed since, is not in it.
//!   Each Project then goes through the single Repair
//!   ([`connection_move::apply`]), with its checks, its transaction and its
//!   record, and moves or does not on its own.
//!
//! Neither request asks the forge about more than [`AT_ONCE`] repositories
//! at a time, nor starts on another one after [`START_WITHIN`], so each
//! answers within the minute a proxy commonly allows. When the forge limits
//! the server's requests, both stop, and say of each Project left that it
//! was not checked or not moved.

use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use utoipa::ToSchema;

use scarab_forge::RepoRef;
use scarab_identity::SecurityEvent;
use scarab_project::repair::{ConnectionMove, DiagnosisFacts, DiagnosisState, DiagnosisStore};

use super::connection_move::{self, Among, Checking, MoveError, RecordedMove};
use super::{
    closed, conflict, diagnosis_of, org_admin, repair_event, store_err, DiagnosisDto, Repairing,
};
use crate::base::error::{ApiError, BodyRules, StrictJson};
use crate::base::forge::connection_move as moves;
use crate::state::AppState;
use crate::step_up::ops::{DIAGNOSIS_MOVES_CHECK, DIAGNOSIS_MOVES_REPAIR};
use crate::step_up::GuardCtx;

/// How many Projects one request checks.
const CHECKED_PER_REQUEST: usize = 20;

/// How many Projects one request, and so one passkey, moves.
const MOVED_PER_REQUEST: usize = 100;

/// How many repositories the forge is asked about at once.
const AT_ONCE: usize = 5;

/// No Project is started on this long after the request began.
const START_WITHIN: Duration = Duration::from_secs(30);

/// The forge's answer about a Project already started on is waited for
/// until this long after the request began.
const ANSWER_WITHIN: Duration = Duration::from_secs(45);

/// `POST …/diagnoses/bulk-moves` body: the connections to move Projects
/// from and to.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckMovesRequest {
    /// A connection of the Org: the Projects bound through it are checked.
    pub from_connection_id: String,
    /// Another connection of the Org, on the same forge and account.
    pub to_connection_id: String,
    /// Check only the Projects whose name sorts after this one: the last
    /// answer's `resume_after`.
    #[serde(default)]
    pub after: Option<String>,
}

impl BodyRules for CheckMovesRequest {
    fn refusal(&self) -> Option<String> {
        same_connection(&self.from_connection_id, &self.to_connection_id)
    }
}

fn same_connection(from: &str, to: &str) -> Option<String> {
    (from == to)
        .then(|| "`from_connection_id` and `to_connection_id` name one connection".to_string())
}

/// What the check of one Project found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckedMoveOutcome {
    /// The move is recorded as an open Diagnosis.
    Ready,
    /// The Project cannot move; `code` and `message` say why.
    Refused,
    /// The forge or the registry was not read, so nothing is known.
    NotChecked,
}

/// One Project of a check.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CheckedMoveDto {
    pub owner: String,
    pub name: String,
    pub outcome: CheckedMoveOutcome,
    /// The open move, when it is `ready`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnosis: Option<DiagnosisDto>,
    /// Why it is not `ready`: a code of the single move's check, `not_found`
    /// (the Org has no such Project any more) or `store_failed` (the
    /// database failed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// What a check of the Projects of a connection found.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CheckMovesResultDto {
    /// How many Projects of the Org are bound through the connection.
    pub total: u64,
    /// The Projects of this answer, by name.
    pub results: Vec<CheckedMoveDto>,
    /// Ask again with this as `after` for the Projects not checked yet.
    /// Absent when none is left, or, beside `stopped`, to start again from
    /// the first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_after: Option<String>,
    /// Why the check stopped before the last Project: the forge is limiting
    /// requests or does not answer. Every Project after that is in `results`
    /// as `not_checked`. Wait before you ask again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// What to know of the moves beside what they change, one line each.
    pub notes: Vec<String>,
    /// How many Projects one Repair, and so one passkey, moves at most.
    pub moved_per_request: u64,
}

/// One Project of a Repair, as the check showed it.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedMove {
    /// The open Diagnosis of its move.
    pub diagnosis_id: String,
    pub owner: String,
    pub name: String,
    /// The repository id the Project records.
    pub forge_repo_id: u64,
}

/// `POST …/diagnoses/bulk-moves/repair` body: every fact the admin confirms.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RepairMovesRequest {
    /// The connection the Projects are bound through now.
    pub from_connection_id: String,
    /// The connection they move to.
    pub to_connection_id: String,
    /// The account both connections serve.
    pub account_id: u64,
    /// The GitHub installation the new connection uses.
    #[serde(default)]
    pub to_installation_id: Option<u64>,
    /// The registered GitHub App the new connection uses.
    #[serde(default)]
    pub to_github_app_id: Option<u64>,
    /// The Projects to move, at most 100. No other Project moves.
    pub projects: Vec<ConfirmedMove>,
}

impl BodyRules for RepairMovesRequest {
    fn refusal(&self) -> Option<String> {
        if let Some(why) = same_connection(&self.from_connection_id, &self.to_connection_id) {
            return Some(why);
        }
        if self.projects.is_empty() {
            return Some("`projects` is empty: name the Projects to move".to_string());
        }
        if self.projects.len() > MOVED_PER_REQUEST {
            return Some(format!(
                "`projects` names {} Projects; one request moves at most {MOVED_PER_REQUEST}",
                self.projects.len()
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        let twice = self
            .projects
            .iter()
            .find(|p| !seen.insert(p.diagnosis_id.as_str()))?;
        Some(format!("`projects` names `{}` twice", twice.diagnosis_id))
    }
}

impl RepairMovesRequest {
    /// The move of `p` that this request confirms. The account's login is
    /// not confirmed: the account is its id.
    fn confirmed(&self, p: &ConfirmedMove) -> ConnectionMove {
        ConnectionMove {
            owner: p.owner.clone(),
            name: p.name.clone(),
            from_connection_id: self.from_connection_id.clone(),
            to_connection_id: self.to_connection_id.clone(),
            forge_repo_id: p.forge_repo_id,
            account_id: self.account_id,
            account_login: None,
            to_installation_id: self.to_installation_id,
            to_github_app_id: self.to_github_app_id,
        }
    }
}

/// How the Repair of one Project ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MoveOutcome {
    /// It is bound through the new connection now.
    Moved,
    /// It did not move; `code` and `message` say why.
    Refused,
    /// It did not move: the Repair was not started, or the forge was not
    /// read. Its Diagnosis is still open.
    NotApplied,
    /// The database failed, so whether it moved is not known: its Diagnosis
    /// says (`repaired` when it did).
    Unknown,
}

/// One Project of a Repair, and how it ended.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct MovedProjectDto {
    pub diagnosis_id: String,
    pub owner: String,
    pub name: String,
    pub outcome: MoveOutcome,
    /// Why it did not move: a code of the single Repair, `not_found` (the Org
    /// has no such Diagnosis), `not_confirmed` (its Diagnosis has other facts
    /// than the ones confirmed) or `store_failed` (the database failed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// What is left for a person to do for this Project, one line each (a
    /// webhook that could not be removed).
    pub follow_up: Vec<String>,
}

/// What a Repair of several moves did. Some Projects may have moved and
/// others not.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RepairMovesResultDto {
    /// Every Project of the request, in its order.
    pub results: Vec<MovedProjectDto>,
    /// Why the Repair stopped before the last Project. Every Project after
    /// that is `not_applied`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// What to know of the moved Projects, one line each.
    pub notes: Vec<String>,
}

/// Check the moves of an org's Projects from one connection to another,
/// and record each that can move for review. Each Project is checked as
/// `POST /v1/orgs/{org}/diagnoses/moves` checks one, and one that is refused
/// stops no other. A request checks 20 Projects at most: ask again with
/// `resume_after` for the rest. An org has one check at a time. Nothing moves
/// until the Diagnoses this opens are repaired.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/diagnoses/bulk-moves",
    params(("org" = String, Path, description = "org")),
    request_body = CheckMovesRequest,
    summary = "Check the moves of a connection's Projects to another connection, for review (admin)",
    responses(
        (status = 200, body = CheckMovesResultDto, description = "what was found of each Project; some may be refused or not checked"),
        (status = 400, description = "both ids name one connection (plain text)"),
        (status = 403, description = "not an admin of the org"),
        (status = 404, description = "no such connection in the org"),
        (status = 409, description = "JSON `{code, message}`: no Project can move between these connections: `connection_mismatch`, `app_webhook_unconfirmed` or `forge_unread` (see the single Repair's answer); or `check_running`: another check of the org's Projects has not ended, ask again when it has. Nothing was recorded")
    )
)]
pub(crate) async fn check_moves(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<CheckMovesRequest>,
) -> Result<Json<CheckMovesResultDto>, ApiError> {
    let began = Instant::now();
    let caller = org_admin(&st, &headers, &org).await?;
    if let Some(why) = req.refusal() {
        return Err(ApiError::BadRequest(why));
    }
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let ports = connection_move::ports(&st).ok_or(ApiError::NotFound)?;
    // Held until this request ends.
    let Some(_turn) = st.move_checks.try_begin(&org) else {
        let why = "another check of this org's Projects is running; try again when it has ended";
        return Err(conflict("check_running", why.to_string()));
    };
    let (from, to) = (&req.from_connection_id, &req.to_connection_id);
    let mut projects = moves::projects_to_move(ports, &org, from, to)
        .await
        .map_err(connection_move::refused)?;
    let total = projects.len() as u64;
    if let Some(after) = &req.after {
        projects.retain(|p| p.name > *after);
    }
    let diagnoses = store.list(Some(&org), 0).await.map_err(store_err)?;
    let checking = Checking {
        st: &st,
        store: store.as_ref(),
        ports,
        caller: &caller,
        op: &DIAGNOSIS_MOVES_CHECK,
        org: &org,
        to,
        among: Some(Among {
            from,
            by: began + ANSWER_WITHIN,
            diagnoses: &diagnoses,
        }),
    };
    let mut results: Vec<CheckedMoveDto> = Vec::new();
    let mut stopped = None;
    for round in projects[..projects.len().min(CHECKED_PER_REQUEST)].chunks(AT_ONCE) {
        let checks = round
            .iter()
            .map(|p| connection_move::check_and_record(checking, p.clone()));
        let checks = futures::future::join_all(checks).await;
        for (p, check) in round.iter().zip(checks) {
            if stopped.is_none() {
                stopped = check.as_ref().err().and_then(MoveError::stops);
            }
            results.push(checked(p, check));
        }
        if stopped.is_some() || began.elapsed() >= START_WITHIN {
            break;
        }
    }
    let resume_after = if stopped.is_some() {
        // From the first Project nothing is known of.
        let first = results
            .iter()
            .position(|r| r.outcome == CheckedMoveOutcome::NotChecked)
            .unwrap_or(results.len());
        match first {
            0 => req.after.clone(),
            n => Some(results[n - 1].name.clone()),
        }
    } else {
        (results.len() < projects.len())
            .then(|| results.last().map(|r| r.name.clone()))
            .flatten()
    };
    if stopped.is_some() {
        let left = &projects[results.len()..];
        results.extend(left.iter().map(|p| CheckedMoveDto {
            owner: p.owner.clone(),
            name: p.name.clone(),
            outcome: CheckedMoveOutcome::NotChecked,
            diagnosis: None,
            code: None,
            message: None,
        }));
    }
    Ok(Json(CheckMovesResultDto {
        total,
        results,
        resume_after,
        stopped,
        notes: moves::notes_for_several(ports, from, to, false).await,
        moved_per_request: MOVED_PER_REQUEST as u64,
    }))
}

/// The check of `p`, as the answer says it.
fn checked(p: &RepoRef, check: Result<RecordedMove, MoveError>) -> CheckedMoveDto {
    let (outcome, diagnosis, why) = match check {
        Ok(recorded) => (
            CheckedMoveOutcome::Ready,
            Some(DiagnosisDto::from(&recorded.diagnosis)),
            None,
        ),
        Err(e) => {
            let (code, message) = said(&e.error);
            let outcome = match code.as_str() {
                FORGE_UNREAD | STORE_FAILED => CheckedMoveOutcome::NotChecked,
                _ => CheckedMoveOutcome::Refused,
            };
            (outcome, None, Some((code, message)))
        }
    };
    let (code, message) = why.unzip();
    CheckedMoveDto {
        owner: p.owner.clone(),
        name: p.name.clone(),
        outcome,
        diagnosis,
        code,
        message,
    }
}

/// The code and message of `e`, as the single request answers it. A failed
/// store's error goes to the log.
fn said(e: &ApiError) -> (String, String) {
    match e {
        ApiError::Coded { code, message, .. } => (code.to_string(), message.clone()),
        ApiError::NotFound => (
            "not_found".to_string(),
            "the org has no such Project or Diagnosis".to_string(),
        ),
        ApiError::Db(e) => {
            tracing::error!(error = %e, "a move of several failed in the database");
            (
                STORE_FAILED.to_string(),
                "the database failed. An operator finds the error in the server's log".to_string(),
            )
        }
        _ => (
            STORE_FAILED.to_string(),
            "the request failed in the server".to_string(),
        ),
    }
}

/// The code of a Project the database failed on.
const STORE_FAILED: &str = "store_failed";

/// The code of a Project the forge or the registry was not read for.
const FORGE_UNREAD: &str = moves::RefusalCode::ForgeUnread.as_str();

impl MoveError {
    /// Why no other Project is started on after this one, when it is so.
    fn stops(&self) -> Option<String> {
        self.forge_busy.then(|| said(&self.error).1)
    }
}

/// Repair the moves of several Projects with one passkey, which confirms
/// this body: both connections and every Project with its repository id. No
/// other Project moves. Each is applied as
/// `POST /v1/orgs/{org}/diagnoses/{id}/repair` applies one, so each moves or
/// is refused on its own, and the answer says which. Safe to send again: a
/// Project moved before is refused as `diagnosis_closed`.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/diagnoses/bulk-moves/repair",
    params(("org" = String, Path, description = "org")),
    request_body = RepairMovesRequest,
    summary = "Move several Projects to another connection (admin; one passkey for the named Projects)",
    responses(
        (status = 200, body = RepairMovesResultDto, description = "how each Project ended; some may not have moved"),
        (status = 400, description = "no Project, more than 100, one named twice, or both ids name one connection (plain text); nothing changed"),
        (status = 403, description = "not an admin of the org, or `step_up_required`"),
        (status = 404, description = "this server keeps no Diagnoses or no connections")
    )
)]
pub(crate) async fn repair_moves(
    State(st): State<AppState>,
    guard: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(req): StrictJson<RepairMovesRequest>,
) -> Result<Json<RepairMovesResultDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    if let Some(why) = req.refusal() {
        return Err(ApiError::BadRequest(why));
    }
    let store = crate::api::forge::repo_identity::diagnoses(&st).ok_or(ApiError::NotFound)?;
    let guard = guard.map(|Extension(g)| g);
    let confirmation = guard.as_ref().and_then(|g| g.confirmation_id());
    let now = st.clock.now().await.0;
    // The records are made here: one made in the task below would not name
    // the step-up request it is replayed for.
    let planned = req
        .projects
        .iter()
        .map(|p| {
            let facts = req.confirmed(p);
            let target = connection_move::target(&facts);
            Planned {
                id: p.diagnosis_id.clone(),
                event: repair_event(
                    &caller,
                    &DIAGNOSIS_MOVES_REPAIR,
                    &org,
                    target,
                    confirmation.clone(),
                    now,
                ),
                facts,
            }
        })
        .collect();
    let set = ConfirmedSet {
        org,
        by: caller.principal.subject.clone(),
        from: req.from_connection_id,
        to: req.to_connection_id,
        planned,
    };
    // A task of its own: a client or proxy that hangs up stops no Repair
    // between a repository's webhook and its binding, and the server's
    // shutdown waits for it.
    let tasks = st.request_tasks.clone();
    let moves = async move { set.repair(&st, store.as_ref()).await };
    let done = tasks.finish("the moves", moves).await??;
    if let Some(guard) = &guard {
        for (key, outcome) in [
            ("moved", MoveOutcome::Moved),
            ("refused", MoveOutcome::Refused),
            ("not_applied", MoveOutcome::NotApplied),
            ("unknown", MoveOutcome::Unknown),
        ] {
            let n = done.results.iter().filter(|r| r.outcome == outcome).count();
            guard.note_completed(key, n.into());
        }
    }
    Ok(Json(done))
}

/// The moves one passkey confirmed.
struct ConfirmedSet {
    org: String,
    /// The Principal who confirmed them.
    by: String,
    from: String,
    to: String,
    planned: Vec<Planned>,
}

/// One of them.
struct Planned {
    /// Its Diagnosis.
    id: String,
    /// What was confirmed of it.
    facts: ConnectionMove,
    /// The record of its Repair.
    event: SecurityEvent,
}

impl ConfirmedSet {
    /// Repair each, [`AT_ONCE`] at a time, until the forge is busy or
    /// [`START_WITHIN`] has passed.
    async fn repair(
        &self,
        st: &AppState,
        store: &dyn DiagnosisStore,
    ) -> Result<RepairMovesResultDto, ApiError> {
        let ports = connection_move::ports(st).ok_or(ApiError::NotFound)?;
        let began = Instant::now();
        let mut results: Vec<MovedProjectDto> = Vec::with_capacity(self.planned.len());
        let mut stopped: Option<String> = None;
        for round in self.planned.chunks(AT_ONCE) {
            if stopped.is_none() && began.elapsed() >= START_WITHIN {
                stopped = Some(
                    "the time one request may take is up; confirm the Projects left again"
                        .to_string(),
                );
            }
            if stopped.is_some() {
                results.extend(round.iter().map(Planned::not_started));
                continue;
            }
            let repairs = round
                .iter()
                .map(|p| self.repair_one(st, store, ports, p, began + ANSWER_WITHIN));
            let repairs = futures::future::join_all(repairs).await;
            for (p, repair) in round.iter().zip(repairs) {
                if stopped.is_none() {
                    stopped = repair.as_ref().err().and_then(MoveError::stops);
                }
                results.push(p.ended(repair));
            }
        }
        let moved = results.iter().any(|r| r.outcome == MoveOutcome::Moved);
        let notes = match moved {
            true => moves::notes_for_several(ports, &self.from, &self.to, true).await,
            false => Vec::new(),
        };
        Ok(RepairMovesResultDto {
            results,
            stopped,
            notes,
        })
    }

    /// Repair `p` as the single Repair does, only when its Diagnosis is
    /// this Org's, open, and has the facts confirmed. What is left for a
    /// person.
    async fn repair_one(
        &self,
        st: &AppState,
        store: &dyn DiagnosisStore,
        ports: moves::MovePorts<'_>,
        p: &Planned,
        by: Instant,
    ) -> Result<Vec<String>, MoveError> {
        let d = diagnosis_of(store, &self.org, &p.id).await?;
        if d.state != DiagnosisState::Open {
            return Err(closed(&d).into());
        }
        let DiagnosisFacts::ConnectionMove(f) = &d.facts else {
            return Err(not_confirmed(&d.id).into());
        };
        let stored = ConnectionMove {
            account_login: None,
            ..f.clone()
        };
        if stored != p.facts {
            return Err(not_confirmed(&d.id).into());
        }
        let now = st.clock.now().await.0;
        let mut event = p.event.clone();
        event.at = now;
        let repairing = Repairing {
            st,
            store,
            id: &p.id,
            org: &self.org,
            by: self.by.clone(),
            event,
            now,
        };
        let (_, follow_up) = connection_move::apply(repairing, ports, f, Some(by)).await?;
        Ok(follow_up)
    }
}

fn not_confirmed(id: &str) -> ApiError {
    conflict(
        "not_confirmed",
        format!(
            "what was confirmed is not what Diagnosis {id} says; nothing was changed. Check the \
             moves again and confirm what they show"
        ),
    )
}

impl Planned {
    fn not_started(&self) -> MovedProjectDto {
        self.outcome(MoveOutcome::NotApplied, None, Vec::new())
    }

    fn ended(&self, repair: Result<Vec<String>, MoveError>) -> MovedProjectDto {
        match repair {
            Ok(follow_up) => self.outcome(MoveOutcome::Moved, None, follow_up),
            Err(e) => {
                let why = said(&e.error);
                let outcome = match why.0.as_str() {
                    FORGE_UNREAD => MoveOutcome::NotApplied,
                    STORE_FAILED => MoveOutcome::Unknown,
                    _ => MoveOutcome::Refused,
                };
                self.outcome(outcome, Some(why), Vec::new())
            }
        }
    }

    fn outcome(
        &self,
        outcome: MoveOutcome,
        why: Option<(String, String)>,
        follow_up: Vec<String>,
    ) -> MovedProjectDto {
        let (code, message) = why.unzip();
        MovedProjectDto {
            diagnosis_id: self.id.clone(),
            owner: self.facts.owner.clone(),
            name: self.facts.name.clone(),
            outcome,
            code,
            message,
            follow_up,
        }
    }
}
