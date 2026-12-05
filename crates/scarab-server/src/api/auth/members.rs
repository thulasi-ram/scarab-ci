//! An org's members: everyone who holds a role in it, and everyone the
//! forge listed as a member of an account one of its connections serves when
//! they last signed in (git-bug 205c39b).

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::base::people::People;
use crate::state::AppState;

/// Why a person is listed as a member of an org.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemberVia {
    /// They hold an org or repository role here.
    Binding,
    /// At their last sign-in the forge listed them as a member of an account
    /// one of the org's connections serves. Grants nothing.
    ForgeMembership,
}

/// One row of an org's Members list.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgMemberDto {
    /// The Principal's id: what the member page's URL carries.
    pub id: String,
    /// What people read and type (`github:alice`).
    pub handle: String,
    pub display_name: Option<String>,
    /// `false` = created by a forge import and not signed into yet. Absent
    /// when no identity store knows them.
    pub claimed: Option<bool>,
    /// Their org role (`viewer` | `member` | `admin` | `owner`); absent =
    /// none.
    pub org_role: Option<String>,
    /// The repositories they hold a role in, by name.
    pub repositories: Vec<String>,
    /// Why they are listed: one or both.
    pub via: Vec<MemberVia>,
    /// When the forge last said they are a member, in milliseconds: the
    /// latest across their login providers. A sign-in the forge did not
    /// answer for leaves it as it was. Absent = listed for a role only.
    pub seen_at: Option<i64>,
}

/// `GET /v1/orgs/{org}/members`: one row per person who holds a role in the
/// org, or whom the forge listed as a member at their last sign-in or, on a
/// host listed in the background, at the org's last listing.
/// Administer, as the bindings it reads are. Nobody else is listed: a person
/// who only opened the org is not a member of it. By handle.
#[utoipa::path(get, path = "/v1/orgs/{org}/members", summary = "List an org's members", params(("org" = String, Path, description = "org")), responses((status = 200, body = [OrgMemberDto]), (status = 403, description = "not an org admin"), (status = 404, description = "no role store (authorization off)")))]
pub(crate) async fn list_members(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<OrgMemberDto>>, ApiError> {
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let bindings = rbac
        .bindings(&org)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let memberships = match st.identities.as_ref() {
        Some(store) => store
            .forge_org_memberships(&org)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?,
        None => Vec::new(),
    };
    let people = st
        .people(
            bindings
                .iter()
                .map(|(b, _)| b.subject.as_str())
                .chain(memberships.iter().map(|m| m.principal.as_str())),
        )
        .await;

    // Keyed by Principal id: a binding stored under a handle (history from
    // before ADR-0080) and a membership of the same person are one row.
    let mut rows: BTreeMap<String, OrgMemberDto> = BTreeMap::new();
    for (b, _) in &bindings {
        let entry = row(&mut rows, &people, &b.subject, MemberVia::Binding);
        match &b.scope {
            scarab_identity::Scope::Org(_) => entry.org_role = Some(b.role.as_str().to_string()),
            scarab_identity::Scope::Project { name, .. } => {
                if !entry.repositories.contains(name) {
                    entry.repositories.push(name.clone());
                }
            }
        }
    }
    for m in &memberships {
        let entry = row(&mut rows, &people, &m.principal, MemberVia::ForgeMembership);
        entry.seen_at = entry.seen_at.max(Some(m.seen_at));
    }
    let mut out: Vec<OrgMemberDto> = rows.into_values().collect();
    for r in &mut out {
        r.repositories.sort();
    }
    out.sort_by(|a, b| a.handle.cmp(&b.handle).then_with(|| a.id.cmp(&b.id)));
    Ok(Json(out))
}

/// The row of the person `reference` names, made on first sight, marked as
/// listed `via`.
fn row<'a>(
    rows: &'a mut BTreeMap<String, OrgMemberDto>,
    people: &People,
    reference: &str,
    via: MemberVia,
) -> &'a mut OrgMemberDto {
    let person = people.person(reference);
    let entry = rows
        .entry(person.id.clone())
        .or_insert_with(|| OrgMemberDto {
            claimed: people.get(reference).map(|r| r.claimed_at.is_some()),
            id: person.id,
            handle: person.handle,
            display_name: person.display_name,
            org_role: None,
            repositories: Vec::new(),
            via: Vec::new(),
            seen_at: None,
        });
    if !entry.via.contains(&via) {
        entry.via.push(via);
        entry.via.sort();
    }
    entry
}
