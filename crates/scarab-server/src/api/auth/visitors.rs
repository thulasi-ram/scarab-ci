//! The people who signed in and opened an org but hold no role in it, nor
//! are listed by the forge as its members: who an admin may want to give a
//! role. Where a visit is recorded is [`AppState::note_org_visit`].

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::auth::org_people::OrgPeople;
use crate::api::auth::rbac::PrincipalIdentityDto;
use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::orgs::canonical_org_of;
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
/// Administer, as the Members list. A URL that spells the org in another
/// case names the org the server knows by it ([`canonical_org_of`]), whose
/// spelling visits are stored under, and the caller needs Administer on that
/// org.
#[utoipa::path(get, path = "/v1/orgs/{org}/visitors", summary = "People who opened an org and hold no role in it", params(("org" = String, Path, description = "org")), responses((status = 200, body = [OrgVisitorDto]), (status = 403, description = "not an org admin"), (status = 404, description = "no role or identity store (authorization off)")))]
pub(crate) async fn list_visitors(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<OrgVisitorDto>>, ApiError> {
    let org = canonical_org_of(st.connections.as_deref(), &org).await?;
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let mut out: Vec<OrgVisitorDto> = OrgPeople::everyone(&st, &org)
        .await?
        .visitors()
        .into_iter()
        .map(|v| OrgVisitorDto {
            id: v.person.id,
            handle: v.person.handle,
            display_name: v.person.display_name,
            identities: Vec::new(),
            first_seen_at: v.first_seen_at,
            last_seen_at: v.last_seen_at,
        })
        .collect();
    out.sort_by(|a, b| {
        b.last_seen_at
            .cmp(&a.last_seen_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    out.truncate(VISITORS_LIMIT);
    let ids: Vec<String> = out.iter().map(|v| v.id.clone()).collect();
    let mut linked = store
        .identities_of_many(&ids)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    for row in &mut out {
        row.identities = linked
            .remove(&row.id)
            .unwrap_or_default()
            .into_iter()
            .map(PrincipalIdentityDto::from)
            .collect();
    }
    Ok(Json(out))
}
