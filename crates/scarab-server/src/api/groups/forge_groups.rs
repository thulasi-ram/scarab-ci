//! The forge teams an org's Environments may name as approvers (ADR-0098):
//! listing an account's teams, naming one, and the copies Scarab keeps of
//! who is in each. The forge decides who that is; nothing here changes a
//! team.
//!
//! Only teams of the forge account the org's own connection serves can be
//! named, checked by the account's immutable id.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_identity::security_event_kind::FORGE_GROUP_ADDED;
use scarab_identity::{Action, ApproverKind, ForgeGroup};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::groups::member_groups::{
    change_event, confirm_approver_name, org_admin, used_by, GroupUseDto,
};
use crate::auth::authorize_scoped;
use crate::base::approvers::forge_teams::{problem, ForgeTeams};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::{People, PersonDto};
use crate::govern::state::GovernState;
use crate::step_up::ops;
use crate::step_up::GuardCtx;

/// A team the org's connection can see on the forge.
#[derive(Debug, Serialize, ToSchema)]
pub struct ForgeTeamDto {
    /// The connection it was seen through.
    pub connection: String,
    /// The forge's id of the team.
    pub team_id: u64,
    /// `acme/platform`, as the forge names it now.
    pub name: String,
    /// The id approvers name it by, when it was named before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// `POST /v1/orgs/{org}/forge-groups` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AddForgeGroupRequest {
    /// The org's connection to the forge.
    pub connection: String,
    pub team_id: u64,
}

/// One account in a team, as last read.
#[derive(Debug, Serialize, ToSchema)]
pub struct ForgeGroupMemberDto {
    pub login: String,
    /// Who signed in to Scarab with the account. Absent for someone who never
    /// did: their approval counts once they sign in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person: Option<PersonDto>,
}

/// A forge team approvers may name, with Scarab's copy of who is in it.
#[derive(Debug, Serialize, ToSchema)]
pub struct ForgeGroupDto {
    /// What an Environment's `approvers` names it by.
    pub id: String,
    /// `acme/platform`, as the forge named it when it was last added.
    pub name: String,
    pub members: Vec<ForgeGroupMemberDto>,
    /// When Scarab last read the members (unix ms).
    pub read_at: i64,
    /// Why the last read failed, and what that means.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// The handle of the admin who added it.
    pub created_by: String,
    /// Unix ms.
    pub created_at: i64,
    /// Where it is an approver.
    pub used_by: Vec<GroupUseDto>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ForgeTeamsQuery {
    connection: Option<String>,
}

fn forge_teams(st: &GovernState) -> Result<&ForgeTeams, ApiError> {
    st.forge_teams.as_deref().ok_or(ApiError::NotFound)
}

/// `groups` of `org` as the API shows them.
async fn shown(
    st: &GovernState,
    org: &str,
    groups: Vec<ForgeGroup>,
) -> Result<Vec<ForgeGroupDto>, ApiError> {
    let now = forge_teams(st)?.now().await;
    let mut uses = match st.member_groups.as_deref() {
        Some(store) => store.group_uses(org).await?,
        None => Default::default(),
    };
    let named: Vec<&str> = groups
        .iter()
        .flat_map(|g| g.people().chain([g.created_by.as_str()]))
        .collect();
    let people = People::lookup(st.identities.as_deref(), named).await;
    Ok(groups
        .into_iter()
        .map(|g| ForgeGroupDto {
            problem: problem(&g, now),
            used_by: used_by(&mut uses, &g.id),
            created_by: people.handle(&g.created_by),
            created_at: g.created_at,
            read_at: g.read_at,
            members: g
                .members
                .into_iter()
                .map(|m| ForgeGroupMemberDto {
                    person: m.person.as_deref().map(|p| people.person(p)),
                    login: m.login,
                })
                .collect(),
            id: g.id,
            name: g.path,
        })
        .collect())
}

/// The forge teams approvers may name, by name, each with the members as last
/// read. The forge is not asked.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/forge-groups",
    params(("org" = String, Path, description = "org")),
    summary = "An org's forge groups",
    responses(
        (status = 200, body = [ForgeGroupDto]),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "groups cannot be stored on this server")
    )
)]
pub(crate) async fn list_forge_groups(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<ForgeGroupDto>>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let groups = forge_teams(&st)?.all(&org).await?;
    Ok(Json(shown(&st, &org, groups).await?))
}

/// The teams of the org's forge account, asked of the forge now. A team the
/// connection cannot see is not listed. Org admin.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/forge-teams",
    params(
        ("org" = String, Path, description = "org"),
        ("connection" = Option<String>, Query, description = "only the teams this connection of the org sees")
    ),
    summary = "The teams on an org's forge",
    responses(
        (status = 200, body = [ForgeTeamDto]),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such connection in the org, or groups cannot be stored on this server"),
        (status = 409, description = "the org has no connection whose teams can be named, or the forge did not list them; the message says why"),
        (status = 429, description = "you had Scarab ask the forge about teams too often")
    )
)]
pub(crate) async fn list_forge_teams(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<ForgeTeamsQuery>,
) -> Result<Json<Vec<ForgeTeamDto>>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let teams = forge_teams(&st)?;
    let named = teams.all(&org).await?;
    let mut out = Vec::new();
    for (c, account) in teams.connections_of(&org, q.connection.as_deref()).await? {
        for t in teams.teams(&caller.principal.subject, &c, account).await? {
            let forge_url = c.base_url.trim_end_matches('/');
            let group = named
                .iter()
                .find(|g| g.team_id == t.id && g.account_id == account && g.forge_url == forge_url);
            out.push(ForgeTeamDto {
                connection: c.id.clone(),
                team_id: t.id,
                name: t.path,
                group: group.map(|g| g.id.clone()),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Json(out))
}

/// Let approvers name a team of the org's forge account. The forge is asked
/// who is in it now, and the answer is the first copy. A team added before
/// keeps its id and takes the name and the members it has now. Org admin.
/// A team the Helm chart names as an approver, not found until now, becomes
/// that approver, which takes a passkey confirmation.
/// Recorded in the org's security events (`forge_group.added`).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/forge-groups",
    params(("org" = String, Path, description = "org")),
    request_body = AddForgeGroupRequest,
    summary = "Let approvers name a forge team",
    responses(
        (status = 200, body = ForgeGroupDto, description = "the team was added before"),
        (status = 201, body = ForgeGroupDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such connection in the org, no such team in the account it serves, or groups cannot be stored on this server"),
        (status = 409, description = "the connection's teams cannot be named, or the team cannot be read or has more than 500 members; the message says why"),
        (status = 429, description = "you had Scarab ask the forge about teams too often")
    )
)]
pub(crate) async fn add_forge_group(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<AddForgeGroupRequest>,
) -> Result<(StatusCode, Json<ForgeGroupDto>), ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let who = &caller.principal.subject;
    let teams = forge_teams(&st)?;
    let (connection, account) = teams
        .connections_of(&org, Some(&body.connection))
        .await?
        .pop()
        .ok_or(ApiError::NotFound)?;
    // Found in the account's own list, never by its id alone: a token may be
    // able to read the teams of other accounts too.
    let team = teams
        .teams(who, &connection, account)
        .await?
        .into_iter()
        .find(|t| t.id == body.team_id)
        .ok_or(ApiError::NotFound)?;
    let confirmed =
        confirm_approver_name(&st, &guard, &org, ApproverKind::ForgeGroup, &team.path).await?;
    let read = teams.read_new(who, &connection, account, team).await?;
    let logins: Vec<&str> = read.members.iter().map(|m| m.login.as_str()).collect();
    let event = change_event(
        &caller,
        FORGE_GROUP_ADDED,
        &ops::FORGE_GROUP_ADD,
        (&org, &read.id, &read.path),
        read.created_at,
        serde_json::json!({ "members": logins }),
    );
    let id = teams.keep(&read, confirmed, &event).await?;
    let status = if id == read.id {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    let kept = teams.copies(&org, &[id]).await?;
    let added = shown(&st, &org, kept).await?.pop();
    Ok((status, Json(added.ok_or(ApiError::NotFound)?)))
}
