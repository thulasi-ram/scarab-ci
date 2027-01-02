//! What an org's forge account gave: how many people hold a role because a
//! forge import said so, and whether anything still checks who of them is
//! there (git-bug 22a5941). The Remove connection dialog counts from it, and
//! the Members page warns from it.

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_forge::{GivenRoles, OrgGivenRoles};
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::orgs::canonical_org_of;
use crate::state::AppState;

/// Why nobody checks the people a role from the forge names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum UncheckedReason {
    /// No connection serves the org.
    NoConnection,
    /// The roles came through a login provider whose forge none of the org's
    /// connections is on, or that is not configured any more.
    OtherForge,
    /// A connection serves the org, and the forge did not answer the last
    /// check: its app was uninstalled or suspended, its key or token does not
    /// work, or the forge is down.
    NoAnswer,
}

/// People who keep a role from the forge although nobody checks any more
/// whether they are still in the org's forge account.
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct UncheckedRolesDto {
    pub people: usize,
    pub reason: UncheckedReason,
    /// Since when, in milliseconds. Absent when it is not known.
    pub since: Option<i64>,
}

/// `GET /v1/orgs/{org}/forge-roles` body.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgForgeRolesDto {
    /// How many people would lose a role if the org's last connection were
    /// removed or given to another org.
    pub people: usize,
    /// Whether the caller is one of them.
    pub including_you: bool,
    /// How many admins would keep the role the forge gave them, because nobody
    /// was made an admin of the org by hand.
    pub admins_kept: usize,
    /// The org's connection when it has exactly one: the one whose removal
    /// ends these roles.
    pub only_connection: Option<String>,
    /// Absent while somebody checks.
    pub unchecked: Option<UncheckedRolesDto>,
}

/// The roles the forge gave in an org, and whether anything checks them.
/// Administer, as the bindings it counts are.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/forge-roles",
    summary = "Count the roles the forge gave in an org",
    params(("org" = String, Path, description = "org")),
    responses(
        (status = 200, body = OrgForgeRolesDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no connection registry wired")
    )
)]
pub(crate) async fn org_forge_roles(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<OrgForgeRolesDto>, ApiError> {
    let org = canonical_org_of(st.connections.as_deref(), &org).await?;
    let scope = scarab_identity::Scope::Org(org.clone());
    let caller = authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let roles = connections
        .given_roles(&org)
        .await
        .map_err(ApiError::from)?;
    let serving: Vec<_> = connections
        .list_connections()
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .filter(|c| c.org.as_deref() == Some(org.as_str()))
        .collect();
    let forges: BTreeSet<&str> = serving
        .iter()
        .map(|c| c.base_url.trim_end_matches('/'))
        .collect();
    let asked: Vec<&str> = st
        .oauth_providers
        .iter()
        .filter(|p| p.forge_url().is_some_and(|u| forges.contains(u)))
        .map(|p| p.provider_id())
        .collect();
    Ok(Json(OrgForgeRolesDto {
        people: people(roles.given.iter().filter(|g| !g.stays)),
        including_you: (roles.given.iter()).any(|g| !g.stays && g.person == caller.subject),
        admins_kept: people(roles.given.iter().filter(|g| g.stays)),
        only_connection: match serving.as_slice() {
            [only] => Some(only.id.clone()),
            _ => None,
        },
        unchecked: unchecked(&roles, !serving.is_empty(), &asked),
    }))
}

fn people<'a>(given: impl Iterator<Item = &'a GivenRoles>) -> usize {
    given
        .map(|g| g.person.as_str())
        .collect::<BTreeSet<_>>()
        .len()
}

/// Whether nobody checks some of `roles`, in an org that is `served` by a
/// connection or not. `asked` are the login providers whose forge one of its
/// connections is on: only an account of one of those can be looked up there.
fn unchecked(roles: &OrgGivenRoles, served: bool, asked: &[&str]) -> Option<UncheckedRolesDto> {
    let of = |reason, since, people| {
        (people > 0).then_some(UncheckedRolesDto {
            people,
            reason,
            since,
        })
    };
    let everybody = people(roles.given.iter());
    if !served {
        return of(
            UncheckedReason::NoConnection,
            roles.unchecked_since,
            everybody,
        );
    }
    let elsewhere = roles.given.iter().filter(|g| match &g.provider {
        Some(p) => !asked.contains(&p.as_str()),
        None => asked.is_empty(),
    });
    of(UncheckedReason::OtherForge, None, people(elsewhere)).or_else(|| {
        let since = roles.unchecked_since?;
        of(UncheckedReason::NoAnswer, Some(since), everybody)
    })
}
