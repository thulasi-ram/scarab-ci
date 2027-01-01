//! Removing a person from the whole install, and letting them back in
//! (ADR-0111 §3). Only an install-wide owner, in a browser, each time with a
//! passkey.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::Serialize;
use utoipa::ToSchema;

use scarab_db_postgres::{AccessHeld, NamedIn, Place};
use scarab_identity::security_event_kind as kind;
use scarab_identity::{Action, PrincipalRecord, SecurityEvent};

use crate::api::auth::all_orgs::{install_owner, named};
use crate::auth::roles::is_install_owner;
use crate::auth::Caller;
use crate::base::error::ApiError;
use crate::base::oauth::PersonAccess;
use crate::base::people::PersonDto;
use crate::state::AppState;
use crate::step_up::ops::{self, Op};
use crate::step_up::{self, GuardCtx};

const OWNER_ONLY: &str = "only an install-wide owner, signed in, removes or restores a person";

/// A role a person holds.
#[derive(Debug, Serialize, ToSchema)]
pub struct HeldRoleDto {
    pub org: String,
    /// Absent for a role in the org itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    pub role: String,
}

/// A list that names a person.
#[derive(Debug, Serialize, ToSchema)]
pub struct NamedInDto {
    pub org: String,
    /// `approver` | `group_member` | `maintainer` |
    /// `service_account_contact`.
    #[schema(value_type = String)]
    pub place: &'static str,
    /// The environment's, group's or service account's name.
    pub name: String,
    /// The repository whose own approver list it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Nobody else is on the list.
    pub only_one: bool,
    /// The entry stays on purpose: the last approver of an environment, which
    /// would need no approval without one, or whom a service account names to
    /// ask. `false` after a removal: it is still to be done.
    pub kept: bool,
}

impl From<NamedIn> for NamedInDto {
    fn from(n: NamedIn) -> Self {
        Self {
            org: n.org,
            place: n.place.as_str(),
            name: n.name,
            repository: n.project,
            only_one: n.only_one,
            kept: n.kept,
        }
    }
}

/// What a person has, and what removing them would end.
#[derive(Debug, Serialize, ToSchema)]
pub struct PersonAccessDto {
    pub person: PersonDto,
    /// When their access was removed (unix ms); absent while they have it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed_at: Option<i64>,
    /// Why they cannot be removed: they are on the owners list, or the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cannot_remove: Option<String>,
    pub sessions: i64,
    /// API tokens, those of agents included.
    pub tokens: i64,
    pub connected_apps: i64,
    pub passkeys: i64,
    /// Their role on all orgs, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all_orgs_role: Option<String>,
    pub roles: Vec<HeldRoleDto>,
    /// Orgs that will have no owner of their own.
    pub only_owner_of: Vec<String>,
    pub named_in: Vec<NamedInDto>,
}

/// What a removal ended.
#[derive(Debug, Serialize, ToSchema)]
pub struct AccessRemovedDto {
    pub sessions: u64,
    /// API tokens, those of connected apps included.
    pub tokens: u64,
    pub connected_apps: u64,
    /// Roles in orgs and repositories.
    pub roles: u64,
    pub passkeys: u64,
    /// `false`: a list may still name the person. They have no access all the
    /// same; sending the request again does the rest.
    pub finished: bool,
    /// The lists that still name the person, those `kept` on purpose included.
    /// Empty when they could not be read, and then `finished` is `false`.
    pub named_in: Vec<NamedInDto>,
}

/// A person whose access was removed.
#[derive(Debug, Serialize, ToSchema)]
pub struct RemovedPersonDto {
    pub person: PersonDto,
    /// Unix ms.
    pub removed_at: i64,
    pub removed_by: PersonDto,
    /// The lists that still name them, read now.
    pub named_in: Vec<NamedInDto>,
}

fn service(st: &AppState) -> Result<&Arc<PersonAccess>, ApiError> {
    st.person_access.as_ref().ok_or(ApiError::NotFound)
}

/// The caller, and whom `who` names.
async fn owner_and_person(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
    who: &str,
) -> Result<(Caller, PrincipalRecord), ApiError> {
    let caller = install_owner(st, headers, action, OWNER_ONLY).await?;
    let identities = st.identities.as_deref().ok_or(ApiError::NotFound)?;
    Ok((caller, named(identities, who).await?))
}

/// Why `caller` cannot remove `person`, if they cannot.
async fn refusal(
    st: &AppState,
    caller: &Caller,
    person: &PrincipalRecord,
) -> Result<Option<String>, ApiError> {
    if caller.principal.subject == person.id {
        return Ok(Some(
            "You cannot remove your own access. Ask another owner.".into(),
        ));
    }
    if is_install_owner(st, &person.id).await? {
        return Ok(Some(format!(
            "`{}` is on the owners list, which Scarab cannot change. Take them off \
             `scarab.oauth.owners` in the Helm values first, then remove them here.",
            person.handle
        )));
    }
    Ok(None)
}

/// The event of `caller`'s operation `op` on `person`, for the store to append
/// with the change.
async fn event(
    st: &AppState,
    caller: &Caller,
    (kind, op): (&str, &Op),
    person: &PrincipalRecord,
    guard: &GuardCtx,
) -> SecurityEvent {
    let now = st.clock.now().await.0;
    let mut event = step_up::caller_event(caller, kind, op, None, &person.id, now);
    event.confirmation_id = guard.confirmation_id();
    event.detail = serde_json::json!({ "person": person.handle, "person_id": person.id });
    event
}

/// What a person has, and what removing their access would end. Install-wide
/// owner only.
#[utoipa::path(
    get,
    path = "/v1/principals/{id}/access",
    params(("id" = String, Path, description = "the person's id (a handle is accepted too)")),
    summary = "What removing a person's access would end",
    responses(
        (status = 200, body = PersonAccessDto),
        (status = 400, description = "a service account, or a handle that names more than one person"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not an install-wide owner, or an API token"),
        (status = 404, description = "nobody holds that id or handle, or this server has no sign-in")
    )
)]
pub(crate) async fn person_access(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(who): Path<String>,
) -> Result<Json<PersonAccessDto>, ApiError> {
    let (caller, person) = owner_and_person(&st, &headers, Action::Read, &who).await?;
    let access = service(&st)?;
    let now = st.clock.now().await.0;
    let (held, named_in) = access.held(&person.id, now).await?;
    let AccessHeld {
        sessions,
        tokens,
        connected_apps,
        passkeys,
        all_orgs_role,
        roles,
        only_owner_of,
    } = held;
    let cannot_remove = refusal(&st, &caller, &person).await?;
    Ok(Json(PersonAccessDto {
        removed_at: person.removed_at,
        cannot_remove,
        sessions,
        tokens,
        connected_apps,
        passkeys,
        all_orgs_role,
        roles: roles
            .into_iter()
            .map(|(org, repository, role)| HeldRoleDto {
                org,
                repository,
                role,
            })
            .collect(),
        only_owner_of,
        named_in: named_in.into_iter().map(Into::into).collect(),
        person: PersonDto {
            id: person.id,
            handle: person.handle,
            display_name: person.display_name,
        },
    }))
}

/// Remove a person from the whole install: their sessions, API tokens,
/// connected apps, roles in every org and on all orgs, and passkeys end at
/// once, and they cannot sign in until an owner restores them. Then each org
/// takes them off its approver lists, groups and maintainers; the last approver
/// of an environment stays on the list, and their approval does not count.
/// Service accounts they made or answer for go on. The answer lists what still
/// names them: send the request again unless it is `finished`. Install-wide
/// owner only, each time with a passkey.
#[utoipa::path(
    delete,
    path = "/v1/principals/{id}/access",
    params(("id" = String, Path, description = "the person's id (a handle is accepted too)")),
    summary = "Remove a person's access everywhere",
    responses(
        (status = 200, description = "they have no access", body = AccessRemovedDto),
        (status = 400, description = "a service account, or a handle that names more than one person"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "`step_up_required` (mode `action`); not an install-wide owner; or an API token"),
        (status = 404, description = "nobody holds that id or handle, or this server has no sign-in"),
        (status = 409, description = "they are on the owners list (`scarab.oauth.owners`), or they are you"),
        (status = 503, description = "another change to the person went on for too long: nothing was changed, try again")
    )
)]
pub(crate) async fn remove_person(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(who): Path<String>,
) -> Result<Json<AccessRemovedDto>, ApiError> {
    let (caller, person) = owner_and_person(&st, &headers, Action::Administer, &who).await?;
    let access = service(&st)?;
    if let Some(why) = refusal(&st, &caller, &person).await? {
        return Err(ApiError::Conflict(why));
    }
    // With the id: a request that waited is replayed by the name it was sent
    // with, which can name another person by then.
    guard
        .require_noting(vec![format!(
            "{} ({}) loses all access to every org and cannot sign in",
            person.handle, person.id
        )])
        .await?;
    let asked = event(
        &st,
        &caller,
        (kind::PERSON_REMOVED, &ops::PERSON_REMOVE),
        &person,
        &guard,
    )
    .await;
    let done = access.remove(&person.id, &asked).await?;
    let finished = done
        .named_in
        .as_ref()
        .is_some_and(|named| named.iter().all(|n| n.kept));
    if !finished {
        tracing::warn!(person = %person.id, "a person's access was removed and some lists may still name them; removing them again finishes it");
    }
    Ok(Json(AccessRemovedDto {
        sessions: done.ended.sessions,
        tokens: done.ended.tokens,
        connected_apps: done.ended.connected_apps,
        roles: done.ended.roles + u64::from(done.ended.all_orgs_role.is_some()),
        passkeys: done.ended.passkeys,
        finished,
        named_in: done
            .named_in
            .unwrap_or_default()
            .into_iter()
            .map(Into::into)
            .collect(),
    }))
}

/// Let a removed person sign in again. They hold no role, token or passkey
/// until somebody gives them a role. Install-wide owner only, with a passkey.
#[utoipa::path(
    post,
    path = "/v1/principals/{id}/access/restore",
    params(("id" = String, Path, description = "the person's id (a handle is accepted too)")),
    summary = "Let a removed person sign in again",
    responses(
        (status = 204, description = "restored"),
        (status = 400, description = "a service account, or a handle that names more than one person"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "`step_up_required` (mode `action`); not an install-wide owner; or an API token"),
        (status = 404, description = "nobody holds that id or handle, or this server has no sign-in"),
        (status = 409, description = "their access is not removed"),
        (status = 503, description = "another change to the person went on for too long: nothing was changed, try again")
    )
)]
pub(crate) async fn restore_person(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(who): Path<String>,
) -> Result<StatusCode, ApiError> {
    let (caller, person) = owner_and_person(&st, &headers, Action::Administer, &who).await?;
    let access = service(&st)?;
    let not_removed = || ApiError::Conflict(format!("`{}` was not removed", person.handle));
    if person.removed_at.is_none() {
        return Err(not_removed());
    }
    guard
        .require_noting(vec![format!(
            "{} ({}) can sign in again, with no role",
            person.handle, person.id
        )])
        .await?;
    let asked = event(
        &st,
        &caller,
        (kind::PERSON_RESTORED, &ops::PERSON_RESTORE),
        &person,
        &guard,
    )
    .await;
    if !access.restore(&person.id, &asked).await? {
        return Err(not_removed());
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The people whose access was removed, the latest first, each with the lists
/// that still name them. Install-wide owner only.
#[utoipa::path(
    get,
    path = "/v1/removed-people",
    summary = "People whose access was removed",
    responses(
        (status = 200, body = [RemovedPersonDto]),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not an install-wide owner, or an API token"),
        (status = 404, description = "this server has no sign-in")
    )
)]
pub(crate) async fn removed_people(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<RemovedPersonDto>>, ApiError> {
    install_owner(&st, &headers, Action::Read, OWNER_ONLY).await?;
    let (removed, mut named_in) = service(&st)?.removed().await?;
    let people = st
        .people(
            removed
                .iter()
                .flat_map(|r| [r.id.as_str(), r.removed_by.as_str()]),
        )
        .await;
    // A contact is no unfinished work and no reason to look.
    named_in.retain(|n| n.place != Place::Contact);
    Ok(Json(
        removed
            .into_iter()
            .map(|r| {
                let (theirs, rest) = named_in.drain(..).partition(|n| n.principal == r.id);
                named_in = rest;
                let theirs: Vec<NamedIn> = theirs;
                RemovedPersonDto {
                    person: people.person(&r.id),
                    removed_at: r.removed_at,
                    removed_by: people.person(&r.removed_by),
                    named_in: theirs.into_iter().map(Into::into).collect(),
                }
            })
            .collect(),
    ))
}
