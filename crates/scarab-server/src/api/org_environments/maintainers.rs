//! The maintainers of an Environment (ADR-0103): people an org admin lets
//! change its protection rules. Who they are, and an admin adding and
//! removing one. What a maintainer does with it is
//! [`super::maintainer_change`].

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::security_event_kind as kind;
use scarab_identity::{names_a_group, Action, Scope};
use scarab_project::{EnvironmentMaintainer, EnvironmentMaintainerStore, MaintainerGrant};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::governance::{governance_store, stored_environment};
use super::maintainer_change::environment_event;
use crate::auth::{authorize_scoped_caller, AuthState};
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::{rbac_scope, resolve_typed_subject};
use crate::base::people::{People, PersonDto};
use crate::govern::state::GovernState;
use crate::step_up::{ops, GuardCtx};

/// `POST /v1/orgs/{org}/environments/{env}/maintainers` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct GrantEnvironmentMaintainerRequest {
    /// The person's handle or id. They need a role on the org itself; one in
    /// a project alone is not enough.
    pub person: String,
}

/// A person who may change an Environment's protection rules.
#[derive(Debug, Serialize, ToSchema)]
pub struct EnvironmentMaintainerDto {
    pub person: PersonDto,
    /// The handle of the admin who made them a maintainer.
    pub granted_by: String,
    /// Unix ms.
    pub granted_at: i64,
}

fn dto(people: &People, m: &EnvironmentMaintainer) -> EnvironmentMaintainerDto {
    EnvironmentMaintainerDto {
        person: people.person(&m.principal),
        granted_by: people.handle(&m.granted_by),
        granted_at: m.granted_at,
    }
}

fn maintainer_store(st: &GovernState) -> Result<&dyn EnvironmentMaintainerStore, ApiError> {
    st.environment_maintainers
        .as_deref()
        .ok_or(ApiError::NotFound)
}

/// The people who may change an Environment's protection rules. Org admin.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/environments/{env}/maintainers",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    summary = "Who may change an Environment's protection rules",
    responses(
        (status = 200, body = [EnvironmentMaintainerDto]),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such Environment, or not configured")
    )
)]
pub(crate) async fn list_environment_maintainers(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
) -> Result<Json<Vec<EnvironmentMaintainerDto>>, ApiError> {
    let scope = rbac_scope(&org, None);
    authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    stored_environment(governance_store(&st)?, &org, &env).await?;
    let maintainers = maintainer_store(&st)?.maintainers(&org, &env).await?;
    let named = maintainers
        .iter()
        .flat_map(|m| [m.principal.as_str(), m.granted_by.as_str()]);
    let people = People::lookup(st.identities.as_deref(), named).await;
    Ok(Json(maintainers.iter().map(|m| dto(&people, m)).collect()))
}

/// Let a person change an Environment's protection rules, its approvers
/// included. They can then name themselves an approver, and remove the
/// others. Org admin, with a passkey confirmation that names the person.
/// Recorded in the org's security events (`environment_maintainer.granted`).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/environments/{env}/maintainers",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    request_body = GrantEnvironmentMaintainerRequest,
    summary = "Make a person a maintainer of an Environment (step-up)",
    responses(
        (status = 200, body = EnvironmentMaintainerDto),
        (status = 400, description = "a group, or someone who is not a Scarab user"),
        (status = 403, description = "not an org admin, or `step_up_required`"),
        (status = 404, description = "no such Environment, or not configured"),
        (status = 409, description = "the person has no role on the org itself, or the Helm chart owns the Environment")
    )
)]
pub(crate) async fn grant_environment_maintainer(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    StrictJson(body): StrictJson<GrantEnvironmentMaintainerRequest>,
) -> Result<Json<EnvironmentMaintainerDto>, ApiError> {
    let scope = rbac_scope(&org, None);
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = maintainer_store(&st)?;
    super::chart(&st).refuse_environment(&org, &env).await?;
    stored_environment(governance_store(&st)?, &org, &env).await?;
    if body.person.trim().is_empty() || names_a_group(&body.person) {
        return Err(ApiError::BadRequest(format!(
            "`{}` is not a person: only people can maintain an environment",
            body.person
        )));
    }
    let principal = resolve_typed_subject(st.identities.as_deref(), &body.person).await?;
    let by = caller.principal.subject.clone();
    let people = People::lookup(st.identities.as_deref(), [principal.as_str(), by.as_str()]).await;
    let handle = people.handle(&principal);
    let no_org_role = || {
        ApiError::Conflict(format!(
            "`{handle}` has no role on the org `{org}` itself, so they cannot maintain an \
             environment. Give them one on the Members page first; Viewer is enough"
        ))
    };
    // Said before the passkey; the store checks again as it writes. A role on
    // all orgs does not count: it can end with no word to this org.
    if let Some(rbac) = st.auth_ports().rbac {
        let role = rbac
            .given_role_of(&principal, &Scope::Org(org.clone()))
            .await
            .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
        if role.is_none() {
            return Err(no_org_role());
        }
    }
    guard
        .require(vec![format!(
            "`{handle}` can change who approves in environment `{env}` and its other \
             protection rules, and can name themselves an approver"
        )])
        .await?;
    let now = st.clock.now().await.0;
    let mut event = environment_event(
        &caller,
        kind::ENVIRONMENT_MAINTAINER_GRANTED,
        &ops::ENVIRONMENT_MAINTAINER_GRANT,
        (&org, &env),
        now,
        serde_json::json!({ "person": handle, "person_id": principal }),
    );
    event.confirmation_id = guard.confirmation_id();
    let maintainer = EnvironmentMaintainer {
        principal: principal.clone(),
        granted_by: by,
        granted_at: now,
    };
    match store
        .grant_maintainer(&org, &env, &maintainer, &event)
        .await?
    {
        MaintainerGrant::Granted => Ok(Json(dto(&people, &maintainer))),
        MaintainerGrant::NoOrgRole => Err(no_org_role()),
    }
}

/// Stop a person from changing an Environment's protection rules. The rules
/// they wrote stay. Org admin. Recorded in the org's security events
/// (`environment_maintainer.revoked`).
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/environments/{env}/maintainers/{principal}",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name"),
        ("principal" = String, Path, description = "the person's id")
    ),
    summary = "Remove a maintainer of an Environment",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "the person does not maintain it, or not configured")
    )
)]
pub(crate) async fn revoke_environment_maintainer(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, env, principal)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let scope = rbac_scope(&org, None);
    let caller = authorize_scoped_caller(&st, &headers, Action::Administer, Some(&scope)).await?;
    let store = maintainer_store(&st)?;
    let handle = People::lookup(st.identities.as_deref(), [principal.as_str()])
        .await
        .handle(&principal);
    let event = environment_event(
        &caller,
        kind::ENVIRONMENT_MAINTAINER_REVOKED,
        &ops::ENVIRONMENT_MAINTAINER_REVOKE,
        (&org, &env),
        st.clock.now().await.0,
        serde_json::json!({ "person": handle, "person_id": principal }),
    );
    if store
        .revoke_maintainer(&org, &env, &principal, &event)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

/// The handles of the people who maintain `org`'s `env`, for a page or a log
/// that says what became of them.
pub(super) async fn maintainer_handles(
    st: &GovernState,
    org: &str,
    env: &str,
) -> Result<Vec<String>, ApiError> {
    let Some(store) = st.environment_maintainers.as_deref() else {
        return Ok(Vec::new());
    };
    let ids: Vec<String> = store
        .maintainers(org, env)
        .await?
        .into_iter()
        .map(|m| m.principal)
        .collect();
    let people = People::lookup(st.identities.as_deref(), ids.iter().map(String::as_str)).await;
    Ok(people.handles(&ids))
}
