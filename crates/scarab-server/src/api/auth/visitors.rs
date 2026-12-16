//! The people who signed in and opened an org but hold no role in it, nor
//! are listed by the forge as its members: who an admin may want to give a
//! role. Where a visit is recorded is [`AppState::note_org_visit`].

use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::auth::rbac::PrincipalIdentityDto;
use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::state::AppState;

/// The most people the list returns, newest first.
const VISITORS_LIMIT: usize = 200;

/// One person who opened the org and holds no role in it.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgVisitorDto {
    /// The Principal's id: what the member page's URL carries.
    pub id: String,
    /// What people read and type (`github:alice`).
    pub handle: String,
    pub display_name: Option<String>,
    /// The sign-in accounts linked to them, by provider: what tells two
    /// people with similar names apart.
    pub identities: Vec<PrincipalIdentityDto>,
    /// When the server first recorded them opening the org, in milliseconds.
    pub first_seen_at: i64,
    /// When it last did, in milliseconds. A replica records a person and
    /// org at most once every 15 minutes, so the time can be up to 15
    /// minutes early.
    pub last_seen_at: i64,
}

/// `GET /v1/orgs/{org}/visitors`: the people who signed in and opened the
/// org in the last 90 days, hold no org or repository role in it and are
/// not listed by the forge as its members. Newest visit first, at most 200.
/// Administer, as the Members list. The org is matched ignoring case, as a
/// role binding is: visits are stored under the org's own spelling.
#[utoipa::path(get, path = "/v1/orgs/{org}/visitors", summary = "People who opened an org and hold no role in it", params(("org" = String, Path, description = "org")), responses((status = 200, body = [OrgVisitorDto]), (status = 403, description = "not an org admin"), (status = 404, description = "no role or identity store (authorization off)")))]
pub(crate) async fn list_visitors(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<OrgVisitorDto>>, ApiError> {
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let store_err = |e: scarab_identity::IdentityError| ApiError::BadRequest(e.to_string());
    let org = canonical_org(&st, org).await?;
    let since = st.clock.now().await.0 - scarab_identity::ORG_VISIT_RETENTION_MS;
    let visits = store.org_visits(&org, since).await.map_err(store_err)?;
    let bindings = rbac.bindings(&org).await.map_err(store_err)?;
    let memberships = store.forge_org_memberships(&org).await.map_err(store_err)?;

    // A binding may be stored under a handle (history from before ADR-0080):
    // resolve each subject to the id a visit is keyed by.
    let people = st
        .people(
            bindings
                .iter()
                .map(|(b, _)| b.subject.as_str())
                .chain(visits.iter().map(|v| v.principal.as_str())),
        )
        .await;
    let listed: HashSet<String> = bindings
        .iter()
        .map(|(b, _)| people.person(&b.subject).id)
        .chain(memberships.into_iter().map(|m| m.principal))
        .collect();

    let mut out: Vec<OrgVisitorDto> = visits
        .into_iter()
        .filter(|v| !listed.contains(&v.principal))
        .map(|v| {
            let person = people.person(&v.principal);
            OrgVisitorDto {
                id: person.id,
                handle: person.handle,
                display_name: person.display_name,
                identities: Vec::new(),
                first_seen_at: v.first_seen_at,
                last_seen_at: v.last_seen_at,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.last_seen_at
            .cmp(&a.last_seen_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out.truncate(VISITORS_LIMIT);
    let linked = futures::future::join_all(out.iter().map(|v| store.identities_of(&v.id))).await;
    for (row, ids) in out.iter_mut().zip(linked) {
        row.identities = ids
            .map_err(store_err)?
            .into_iter()
            .map(|i| PrincipalIdentityDto {
                provider: i.provider,
                handle: i.handle,
            })
            .collect();
    }
    Ok(Json(out))
}

/// The org's own spelling of `org`, matched ignoring case against the orgs
/// the server knows; `org` itself when none matches (an empty list).
async fn canonical_org(st: &AppState, org: String) -> Result<String, ApiError> {
    let Some(connections) = st.connections.as_deref() else {
        return Ok(org);
    };
    let orgs = connections
        .list_orgs()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    Ok(orgs
        .into_iter()
        .find(|o| o.eq_ignore_ascii_case(&org))
        .unwrap_or(org))
}
