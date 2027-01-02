//! An org's member groups (ADR-0098): named sets of people an Environment's
//! approvers may name. A group gives nobody a role.
//!
//! Anyone who may read the org reads its groups; its admins change them. An
//! admin who adds a person confirms it with a passkey, named by handle and
//! by the group's name, also while no Environment names the group: another
//! admin may name it at the same moment.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::security_event_kind as kind;
use scarab_identity::{
    group_name, names_a_group, Action, ApproverKind, GroupUse, MemberGroup, MemberGroupError,
    MemberGroupId, MemberGroupKind, MemberGroupStore, NamedApproverEntry, SecurityEvent,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::{authorize_scoped, authorize_scoped_caller, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::{rbac_scope, refuse_reserved_org, resolve_typed_subject};
use crate::base::people::{People, PersonDto};
use crate::govern::state::GovernState;
use crate::step_up::ops::{self, Op};
use crate::step_up::GuardCtx;

impl From<MemberGroupError> for ApiError {
    fn from(e: MemberGroupError) -> Self {
        match e {
            MemberGroupError::NotFound => ApiError::NotFound,
            e @ (MemberGroupError::NameTaken(_)
            | MemberGroupError::InUse(_)
            | MemberGroupError::ApproverWaits(_)) => ApiError::Conflict(e.to_string()),
            e @ (MemberGroupError::TooManyMembers | MemberGroupError::UnknownPerson(_)) => {
                ApiError::BadRequest(e.to_string())
            }
            MemberGroupError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
    }
}

/// `POST /v1/orgs/{org}/groups` and `PUT …/groups/{id}` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MemberGroupNameRequest {
    /// 1 to 64 characters, unique in the org ignoring case, without `:`, `~`
    /// or a backtick.
    pub name: String,
}

/// `POST /v1/orgs/{org}/groups/{id}/members` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddGroupMembersRequest {
    /// The handle or the id of each person to add: all are added, or none.
    pub members: Vec<String>,
}

/// One person in a group.
#[derive(Debug, Serialize, ToSchema)]
pub struct GroupMemberDto {
    pub person: PersonDto,
    /// The handle of the admin who added them.
    pub added_by: String,
    /// Unix ms.
    pub added_at: i64,
    /// They left the org after they were added, so their approval does not
    /// count through this group until they are added again.
    pub left_org: bool,
}

/// An Environment, or a Project's overlay in it, whose approvers name a group.
#[derive(Debug, Serialize, ToSchema)]
pub struct GroupUseDto {
    pub environment: String,
    /// The Project whose overlay names it; absent for the Environment's own
    /// rules.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl From<GroupUse> for GroupUseDto {
    fn from(u: GroupUse) -> Self {
        Self {
            environment: u.environment,
            project: u.project,
        }
    }
}

/// A member group of an org.
#[derive(Debug, Serialize, ToSchema)]
pub struct MemberGroupDto {
    /// What an Environment's `approvers` names it by.
    pub id: String,
    pub name: String,
    /// The handle of the admin who created it.
    pub created_by: String,
    /// Unix ms.
    pub created_at: i64,
    pub members: Vec<GroupMemberDto>,
    /// Where it is an approver. While this is not empty the group cannot be
    /// deleted.
    pub used_by: Vec<GroupUseDto>,
}

/// The store the groups are kept in, or a 404 on a server without one.
fn group_store(st: &GovernState) -> Result<&dyn MemberGroupStore, ApiError> {
    st.member_groups.as_deref().ok_or(ApiError::NotFound)
}

/// The caller, who administers `org`.
pub(crate) async fn org_admin(
    st: &GovernState,
    headers: &HeaderMap,
    org: &str,
) -> Result<Caller, ApiError> {
    let scope = rbac_scope(org, None);
    let caller = authorize_scoped_caller(st, headers, Action::Administer, Some(&scope)).await?;
    refuse_reserved_org(org, "have groups")?;
    Ok(caller)
}

/// Where the group `id` is an approver, out of every group's `uses`.
pub(super) fn used_by(uses: &mut HashMap<String, Vec<GroupUse>>, id: &str) -> Vec<GroupUseDto> {
    let of_group = uses.remove(id).unwrap_or_default();
    of_group.into_iter().map(Into::into).collect()
}

/// The ids of the people `typed` names, each once. 400 for an entry that
/// names no Scarab user, and when there is none.
async fn named_people(st: &GovernState, typed: &[String]) -> Result<Vec<String>, ApiError> {
    let mut named: Vec<String> = Vec::with_capacity(typed.len());
    for typed in typed {
        if typed.trim().is_empty() || names_a_group(typed) {
            return Err(ApiError::BadRequest(format!(
                "`{typed}` is not a person: a group holds people only"
            )));
        }
        let person = resolve_typed_subject(st.identities.as_deref(), typed).await?;
        if !named.contains(&person) {
            named.push(person);
        }
    }
    if named.is_empty() {
        return Err(ApiError::BadRequest("`members` names nobody".into()));
    }
    Ok(named)
}

/// `groups` of `org` as the API shows them.
async fn shown(
    st: &GovernState,
    org: &str,
    groups: Vec<MemberGroup>,
) -> Result<Vec<MemberGroupDto>, ApiError> {
    let mut uses = group_store(st)?.group_uses(org).await?;
    let members: Vec<String> = groups
        .iter()
        .flat_map(|g| g.members.iter().map(|m| m.principal.clone()))
        .collect();
    let left = match st.security_events.as_deref() {
        Some(log) => log
            .last_left(org, &members)
            .await
            .map_err(crate::step_up::store_err)?,
        None => Default::default(),
    };
    let mut named: Vec<&str> = Vec::new();
    for g in &groups {
        named.push(&g.created_by);
        for m in &g.members {
            named.extend([m.principal.as_str(), m.added_by.as_str()]);
        }
    }
    let people = People::lookup(st.identities.as_deref(), named).await;
    Ok(groups
        .into_iter()
        .map(|g| MemberGroupDto {
            used_by: used_by(&mut uses, &g.id),
            created_by: people.handle(&g.created_by),
            created_at: g.created_at,
            members: g
                .members
                .iter()
                .map(|m| GroupMemberDto {
                    person: people.person(&m.principal),
                    added_by: people.handle(&m.added_by),
                    added_at: m.added_at,
                    left_org: left.get(&m.principal).is_some_and(|at| *at >= m.added_at),
                })
                .collect(),
            id: g.id,
            name: g.name,
        })
        .collect())
}

/// `org`'s group `id`, or a 404.
async fn stored_group(st: &GovernState, org: &str, id: &str) -> Result<MemberGroup, ApiError> {
    group_store(st)?
        .groups_by_id(org, &[id.to_string()])
        .await?
        .pop()
        .ok_or(ApiError::NotFound)
}

/// `org`'s group `id` as the API shows it now.
async fn answer(st: &GovernState, org: &str, id: &str) -> Result<Json<MemberGroupDto>, ApiError> {
    let group = stored_group(st, org, id).await?;
    let mut shown = shown(st, org, vec![group]).await?;
    shown.pop().map(Json).ok_or(ApiError::NotFound)
}

/// What a group gets by taking `name`, as the sentences an admin confirms:
/// one per Environment where the Helm chart names an approver that waits for
/// a group of that name.
async fn approves_by_name(
    st: &GovernState,
    org: &str,
    kind: ApproverKind,
    name: &str,
) -> Result<Vec<String>, ApiError> {
    let named = NamedApproverEntry {
        kind,
        name: name.to_string(),
    };
    let waiting = match &st.chart_items {
        Some(store) => store.waiting_for(org, &named).await?,
        None => Vec::new(),
    };
    Ok(waiting
        .into_iter()
        .map(|environment| {
            format!(
                "the people in `{name}` can approve for environment `{environment}`: the Helm \
                 chart names a group of that name as an approver"
            )
        })
        .collect())
}

/// Ask for a passkey when a group that takes `name` becomes an approver the
/// Helm chart names, and answer whether one was asked for. The store refuses
/// the write when the chart came to name it since.
pub(super) async fn confirm_approver_name(
    st: &GovernState,
    guard: &GuardCtx,
    org: &str,
    kind: ApproverKind,
    name: &str,
) -> Result<bool, ApiError> {
    let approves = approves_by_name(st, org, kind, name).await?;
    if approves.is_empty() {
        guard.exempt("no approver of the Helm chart waits for a group of that name");
        return Ok(false);
    }
    guard.require(approves).await?;
    Ok(true)
}

/// The security event of `caller`'s change `kind` to the group `name` (`id`).
pub(crate) fn change_event(
    caller: &Caller,
    kind: &str,
    op: &Op,
    (org, id, name): (&str, &str, &str),
    now: i64,
    mut detail: serde_json::Value,
) -> SecurityEvent {
    let who = &caller.principal.subject;
    let label = caller.event_label();
    let mut event = crate::step_up::event(kind, who, label, Some(org.to_string()), now);
    event.op = Some(op.id.to_string());
    event.target = Some(name.to_string());
    event.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    detail["group"] = id.into();
    event.detail = detail;
    event
}

/// The groups of an org, by name, each with its members and where it is an
/// approver.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/groups",
    params(("org" = String, Path, description = "org")),
    summary = "An org's member groups",
    responses(
        (status = 200, body = [MemberGroupDto]),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "groups cannot be stored on this server")
    )
)]
pub(crate) async fn list_groups(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<MemberGroupDto>>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let groups = group_store(&st)?.groups(&org).await?;
    Ok(Json(shown(&st, &org, groups).await?))
}

/// Create a group with no members. Org admin. Recorded in the org's security
/// events (`member_group.created`).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/groups",
    params(("org" = String, Path, description = "org")),
    request_body = MemberGroupNameRequest,
    summary = "Create a member group",
    responses(
        (status = 201, body = MemberGroupDto),
        (status = 400, description = "a name that is empty, too long or has a character it may not have, or a reserved org"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "groups cannot be stored on this server"),
        (status = 409, description = "the org has a group of that name")
    )
)]
pub(crate) async fn create_group(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<MemberGroupNameRequest>,
) -> Result<(StatusCode, Json<MemberGroupDto>), ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let store = group_store(&st)?;
    let mut random = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut random);
    let now = st.clock.now().await.0;
    let group = MemberGroup {
        id: MemberGroupId::from_random_bytes(MemberGroupKind::Scarab, random)
            .as_str()
            .to_string(),
        name: group_name(&body.name).map_err(ApiError::BadRequest)?,
        org,
        created_by: caller.principal.subject.clone(),
        created_at: now,
        members: Vec::new(),
    };
    let event = change_event(
        &caller,
        kind::MEMBER_GROUP_CREATED,
        &ops::MEMBER_GROUP_CREATE,
        (&group.org, &group.id, &group.name),
        now,
        serde_json::json!({}),
    );
    store.create_group(&group, &event).await?;
    let created = answer(&st, &group.org, &group.id).await?;
    Ok((StatusCode::CREATED, created))
}

/// Rename a group. Environments name it by id, so nothing else changes,
/// unless the Helm chart names an approver group that was not found: a group
/// renamed to that name becomes the approver, which takes a passkey
/// confirmation. Org admin. Recorded in the org's security events
/// (`member_group.renamed`).
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/groups/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the group's id")
    ),
    request_body = MemberGroupNameRequest,
    summary = "Rename a member group",
    responses(
        (status = 200, body = MemberGroupDto),
        (status = 400, description = "a name that is empty, too long or has a character it may not have"),
        (status = 403, description = "not an org admin, or `step_up_required`"),
        (status = 404, description = "no such group in the org"),
        (status = 409, description = "the org has another group of that name")
    )
)]
pub(crate) async fn rename_group(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(body): StrictJson<MemberGroupNameRequest>,
) -> Result<Json<MemberGroupDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let name = group_name(&body.name).map_err(ApiError::BadRequest)?;
    let old = stored_group(&st, &org, &id).await?.name;
    if name == old {
        guard.unchanged("the group has that name");
    } else {
        let confirmed =
            confirm_approver_name(&st, &guard, &org, ApproverKind::Group, &name).await?;
        let event = change_event(
            &caller,
            kind::MEMBER_GROUP_RENAMED,
            &ops::MEMBER_GROUP_RENAME,
            (&org, &id, &name),
            st.clock.now().await.0,
            serde_json::json!({ "old": old, "new": name }),
        );
        group_store(&st)?
            .rename_group(&org, &id, &name, confirmed, &event)
            .await?;
    }
    answer(&st, &org, &id).await
}

/// Delete a group. Refused while an Environment or a Project's overlay names
/// it. Org admin. Recorded in the org's security events
/// (`member_group.deleted`).
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/groups/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the group's id")
    ),
    summary = "Delete a member group",
    responses(
        (status = 204, description = "deleted"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such group in the org"),
        (status = 409, description = "the group is an approver; the message names each Environment")
    )
)]
pub(crate) async fn delete_group(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let group = stored_group(&st, &org, &id).await?;
    let event = change_event(
        &caller,
        kind::MEMBER_GROUP_DELETED,
        &ops::MEMBER_GROUP_DELETE,
        (&org, &id, &group.name),
        st.clock.now().await.0,
        serde_json::json!({ "members": group.members.len() }),
    );
    group_store(&st)?.delete_group(&org, &id, &event).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Add people to a group, all or none. Someone already in it counts from now:
/// that is how a person who left the org and came back counts again. Org
/// admin, with a passkey confirmation that names the people and the group.
/// Recorded in the org's security events (`member_group.member_added`).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/groups/{id}/members",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the group's id")
    ),
    request_body = AddGroupMembersRequest,
    summary = "Add people to a member group (step-up)",
    responses(
        (status = 200, body = MemberGroupDto),
        (status = 400, description = "no one named, someone who is not a Scarab user, or more than 500 members"),
        (status = 403, description = "not an org admin, or `step_up_required`"),
        (status = 404, description = "no such group in the org")
    )
)]
pub(crate) async fn add_group_members(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
    StrictJson(body): StrictJson<AddGroupMembersRequest>,
) -> Result<Json<MemberGroupDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let group = stored_group(&st, &org, &id).await?;
    let added = named_people(&st, &body.members).await?;
    caller
        .refuse_naming_itself(
            &st,
            &rbac_scope(&org, None),
            added
                .iter()
                .filter(|id| !group.members.iter().any(|m| m.principal == **id))
                .map(String::as_str),
        )
        .await?;
    let people = People::lookup(st.identities.as_deref(), added.iter().map(String::as_str)).await;
    let handles = people.handles(&added);
    guard
        .require(
            handles
                .iter()
                .map(|h| format!("adds `{h}` to the group `{}`", group.name))
                .collect(),
        )
        .await?;
    let now = st.clock.now().await.0;
    let event = change_event(
        &caller,
        kind::MEMBER_GROUP_MEMBER_ADDED,
        &ops::MEMBER_GROUP_MEMBER_ADD,
        (&org, &id, &group.name),
        now,
        serde_json::json!({ "members": handles, "member_ids": added }),
    );
    group_store(&st)?
        .add_group_members(&org, &id, &added, &caller.principal.subject, now, &event)
        .await?;
    answer(&st, &org, &id).await
}

/// Take a person out of a group, also as its last member: gates that need
/// the group then wait until someone is added. Org admin. Recorded in the
/// org's security events (`member_group.member_removed`).
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/groups/{id}/members/{principal}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the group's id"),
        ("principal" = String, Path, description = "the person's id")
    ),
    summary = "Remove a person from a member group",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such group in the org, or the person is not in it")
    )
)]
pub(crate) async fn remove_group_member(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, id, principal)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let group = stored_group(&st, &org, &id).await?;
    let handle = People::lookup(st.identities.as_deref(), [principal.as_str()])
        .await
        .handle(&principal);
    let event = change_event(
        &caller,
        kind::MEMBER_GROUP_MEMBER_REMOVED,
        &ops::MEMBER_GROUP_MEMBER_REMOVE,
        (&org, &id, &group.name),
        st.clock.now().await.0,
        serde_json::json!({ "member": handle, "member_id": principal }),
    );
    let removed = group_store(&st)?
        .remove_group_member(&org, &id, &principal, &event)
        .await?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}
