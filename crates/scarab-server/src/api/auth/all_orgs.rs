//! Who holds a role on all orgs (ADR-0111 §2): Reader or Admin in every org
//! the server has, one created later included. Only an install-wide owner
//! gives or takes one.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_identity::{
    Action, AllOrgsRole, IdentityStore, PrincipalKind, PrincipalRecord, RbacStore,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::auth::parse_role_name;
use crate::auth::{authenticate, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::state::AppState;
use crate::step_up::GuardCtx;

/// One person's role on all orgs.
#[derive(Debug, Serialize, ToSchema)]
pub struct AllOrgsRoleDto {
    /// The Principal's id.
    pub id: String,
    /// What people read and type (`github:alice`).
    pub handle: String,
    pub display_name: Option<String>,
    /// `viewer` | `admin`.
    pub role: String,
    /// The handle of the owner who gave it.
    pub granted_by: String,
    /// Unix ms.
    pub granted_at: i64,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PutAllOrgsRoleRequest {
    /// `viewer` | `admin`. An owner is named in the server's configuration.
    pub role: String,
}

/// The stores both changes need, or a 404 on a server without roles.
fn stores(st: &AppState) -> Result<(&dyn RbacStore, &dyn IdentityStore), ApiError> {
    match (st.rbac.as_deref(), st.identities.as_deref()) {
        (Some(rbac), Some(identities)) => Ok((rbac, identities)),
        _ => Err(ApiError::NotFound),
    }
}

/// The caller, who administers the install. An API token is scoped to one org,
/// and never does.
async fn install_owner(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
) -> Result<Caller, ApiError> {
    let caller = authenticate(st, headers, action).await?;
    if !caller.may_globally(Action::Administer) {
        return Err(ApiError::Denied(
            "only an install-wide owner, signed in, sees or changes who holds a role on all orgs"
                .into(),
        ));
    }
    Ok(caller)
}

/// The Principal `who` names, by id or handle; 404 for a name nobody holds.
async fn named(store: &dyn IdentityStore, who: &str) -> Result<PrincipalRecord, ApiError> {
    let unknown = || ApiError::NotFoundWith(format!("`{who}` is not a Scarab user"));
    let id = scarab_identity::resolve_principal(store, who)
        .await?
        .ok_or_else(unknown)?;
    store.principal(&id).await?.ok_or_else(unknown)
}

/// The people who hold a role on all orgs, by handle. Install-wide owner only.
#[utoipa::path(
    get,
    path = "/v1/all-orgs-roles",
    summary = "Who holds a role on all orgs",
    responses(
        (status = 200, body = [AllOrgsRoleDto]),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not an install-wide owner, or an API token"),
        (status = 404, description = "no role or identity store (authorization off)")
    )
)]
pub(crate) async fn list_all_orgs_roles(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AllOrgsRoleDto>>, ApiError> {
    install_owner(&st, &headers, Action::Read).await?;
    let (rbac, _) = stores(&st)?;
    let given = rbac.all_orgs_roles().await?;
    let people = st
        .people(
            given
                .iter()
                .flat_map(|g| [g.subject.as_str(), g.granted_by.as_str()]),
        )
        .await;
    let mut out: Vec<AllOrgsRoleDto> = given
        .into_iter()
        .map(|g| {
            let person = people.person(&g.subject);
            AllOrgsRoleDto {
                id: person.id,
                handle: person.handle,
                display_name: person.display_name,
                role: g.role.as_str().to_string(),
                granted_by: people.handle(&g.granted_by),
                granted_at: g.granted_at,
            }
        })
        .collect();
    out.sort_by(|a, b| a.handle.cmp(&b.handle).then_with(|| a.id.cmp(&b.id)));
    Ok(Json(out))
}

/// Give a person a role on all orgs, in place of the one they hold. They have
/// signed in once: whoever first signs in under a name that was only imported
/// would take the role with it. Install-wide owner only, each time with a
/// passkey.
#[utoipa::path(
    put,
    path = "/v1/all-orgs-roles/{id}",
    params(("id" = String, Path, description = "the person's id (a handle is accepted too)")),
    request_body = PutAllOrgsRoleRequest,
    summary = "Give a person a role on all orgs",
    responses(
        (status = 204, description = "given, or held already"),
        (status = 400, description = "a role other than `viewer` or `admin`, a service account, or a person who has not signed in"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "`step_up_required` (mode `action`); not an install-wide owner; or an API token"),
        (status = 404, description = "nobody holds that id or handle; or no role or identity store (authorization off)")
    )
)]
pub(crate) async fn put_all_orgs_role(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(who): Path<String>,
    StrictJson(body): StrictJson<PutAllOrgsRoleRequest>,
) -> Result<StatusCode, ApiError> {
    let caller = install_owner(&st, &headers, Action::Administer).await?;
    let (rbac, identities) = stores(&st)?;
    let role = parse_role_name(&body.role)?;
    if !AllOrgsRole::may_be(role) {
        return Err(ApiError::BadRequest(format!(
            "`{}` cannot be held on all orgs: want viewer or admin",
            role.as_str()
        )));
    }
    let person = named(identities, &who).await?;
    let handle = &person.handle;
    if person.kind != PrincipalKind::Person {
        return Err(ApiError::BadRequest(format!(
            "`{handle}` is a service account: it has a role in its own org only"
        )));
    }
    if person.claimed_at.is_none() {
        return Err(ApiError::BadRequest(format!(
            "`{handle}` has not signed in yet; they can hold a role on all orgs once they have"
        )));
    }
    let held = rbac.all_orgs_role_of(&person.id).await?;
    if held == Some(role) {
        guard.unchanged("they hold this role on all orgs already");
        return Ok(StatusCode::NO_CONTENT);
    }
    // With the id: a request that waited is replayed by the name it was sent
    // with, which can name another person by then.
    guard
        .require_noting(vec![format!(
            "{handle} ({}) becomes {} in every org, those created later included",
            person.id,
            role.as_str()
        )])
        .await?;
    rbac.grant_all_orgs_role(&AllOrgsRole {
        subject: person.id.clone(),
        role,
        granted_by: caller.principal.subject,
        granted_at: st.clock.now().await.0,
    })
    .await?;
    guard.note_completed("person", person.handle.into());
    guard.note_completed("person_id", person.id.into());
    guard.note_completed("old_role", held.map(|r| r.as_str()).into());
    guard.note_completed("new_role", role.as_str().into());
    Ok(StatusCode::NO_CONTENT)
}

/// Take a person's role on all orgs. The roles they were given in an org or a
/// repository stay. Install-wide owner only; no passkey, since it only takes
/// access away.
#[utoipa::path(
    delete,
    path = "/v1/all-orgs-roles/{id}",
    params(("id" = String, Path, description = "the person's id (a handle is accepted too)")),
    summary = "Take a person's role on all orgs",
    responses(
        (status = 204, description = "taken"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not an install-wide owner, or an API token"),
        (status = 404, description = "nobody holds that id or handle, or they hold no role on all orgs; or no role or identity store (authorization off)")
    )
)]
pub(crate) async fn delete_all_orgs_role(
    State(st): State<AppState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(who): Path<String>,
) -> Result<StatusCode, ApiError> {
    install_owner(&st, &headers, Action::Administer).await?;
    let (rbac, identities) = stores(&st)?;
    let person = named(identities, &who).await?;
    let held = rbac.all_orgs_role_of(&person.id).await?;
    if !rbac.revoke_all_orgs_role(&person.id).await? {
        return Err(ApiError::NotFoundWith(format!(
            "`{}` holds no role on all orgs",
            person.handle
        )));
    }
    guard.note_completed("person", person.handle.into());
    guard.note_completed("person_id", person.id.into());
    guard.note_completed("old_role", held.map(|r| r.as_str()).into());
    Ok(StatusCode::NO_CONTENT)
}
