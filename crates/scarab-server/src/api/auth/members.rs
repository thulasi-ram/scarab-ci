//! An org's members: everyone who holds a role in it, and everyone the
//! forge listed as a member of an account one of its connections serves when
//! they last signed in (git-bug 205c39b).

use std::collections::BTreeSet;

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

/// Why a person is listed as a member of an org.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemberVia {
    /// They hold an org or repository role here.
    Binding,
    /// At their last sign-in the forge listed them as a member of an account
    /// one of the org's connections serves. Grants nothing.
    ForgeMembership,
    /// They hold a role on all orgs, which an install-wide owner gave them.
    AllOrgsRole,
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
    /// The role they hold on all orgs (`viewer` | `admin`), this one among
    /// them; absent = none. Only an install-wide owner changes it.
    pub all_orgs_role: Option<String>,
    /// The repositories they hold a role in, by name.
    pub repositories: Vec<String>,
    /// Why they are listed: one or more.
    pub via: Vec<MemberVia>,
    /// When the forge last said they are a member, in milliseconds: the
    /// latest across their login providers. A sign-in the forge did not
    /// answer for leaves it as it was. Absent = listed for a role only.
    pub seen_at: Option<i64>,
    /// Their linked accounts on the forges that serve the org's
    /// connections: the login providers whose forge URL is a connection's.
    /// Empty = they have not linked one, so the forge's roles and member
    /// lists cannot reach them. Absent = no login provider is a forge of
    /// this org's (or no identity store or registry is wired), so there is
    /// nothing to link.
    pub forge_accounts: Option<Vec<PrincipalIdentityDto>>,
}

/// `GET /v1/orgs/{org}/members`: one row per person who holds a role in the
/// org, or whom the forge listed as a member at their last sign-in or, on a
/// host listed in the background, at the org's last listing.
/// Administer, as the bindings it reads are. Nobody else is listed: a person
/// who only opened the org is not a member of it. A URL that spells the org
/// in another case names the org the server knows by it
/// ([`canonical_org_of`]), and the caller needs Administer on that org, as
/// spelled there. Each row names the person's linked accounts on the org's
/// forges. By handle.
#[utoipa::path(get, path = "/v1/orgs/{org}/members", summary = "List an org's members", params(("org" = String, Path, description = "org")), responses((status = 200, body = [OrgMemberDto]), (status = 403, description = "not an org admin"), (status = 404, description = "no role store (authorization off)")))]
pub(crate) async fn list_members(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<OrgMemberDto>>, ApiError> {
    let org = canonical_org_of(st.connections.as_deref(), &org).await?;
    let scope = scarab_identity::Scope::Org(org.clone());
    authorize_scoped(&st, &headers, Action::Administer, Some(&scope)).await?;
    st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let mut out: Vec<OrgMemberDto> = OrgPeople::members(&st, &org)
        .await?
        .member_rows()
        .into_iter()
        .map(|r| OrgMemberDto {
            id: r.person.id,
            handle: r.person.handle,
            display_name: r.person.display_name,
            claimed: r.claimed,
            org_role: r.org_role,
            repositories: r.repositories,
            via: [
                (r.bound, MemberVia::Binding),
                (r.forge_listed, MemberVia::ForgeMembership),
                (r.all_orgs_role.is_some(), MemberVia::AllOrgsRole),
            ]
            .into_iter()
            .filter_map(|(on, via)| on.then_some(via))
            .collect(),
            all_orgs_role: r.all_orgs_role,
            seen_at: r.seen_at,
            forge_accounts: None,
        })
        .collect();
    fill_forge_accounts(&st, &org, &mut out).await?;
    out.sort_by(|a, b| a.handle.cmp(&b.handle).then_with(|| a.id.cmp(&b.id)));
    Ok(Json(out))
}

/// Set each row's `forge_accounts`: its identities on the login providers
/// whose forge URL serves one of `org`'s connections (`org` as
/// [`canonical_org_of`] names it, and a connection's org compared exactly),
/// matched as the forge import matches a repository's connection to its
/// provider. One read of the identities for every row. Left `None` when no
/// such provider exists, or no identity store or registry is wired.
async fn fill_forge_accounts(
    st: &AppState,
    org: &str,
    rows: &mut [OrgMemberDto],
) -> Result<(), ApiError> {
    let (Some(store), Some(connections)) = (st.identities.as_ref(), st.connections.as_ref()) else {
        return Ok(());
    };
    let forges: BTreeSet<String> = connections
        .list_connections()
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .filter(|c| c.org.as_deref() == Some(org))
        .map(|c| c.base_url.trim_end_matches('/').to_string())
        .collect();
    let providers: BTreeSet<&str> = st
        .oauth_providers
        .iter()
        .filter(|p| p.forge_url().is_some_and(|u| forges.contains(u)))
        .map(|p| p.provider_id())
        .collect();
    if providers.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let mut linked = store
        .identities_of_many(&ids)
        .await
        .map_err(ApiError::from)?;
    for r in rows {
        r.forge_accounts = Some(
            linked
                .remove(&r.id)
                .unwrap_or_default()
                .into_iter()
                .filter(|i| providers.contains(i.provider.as_str()))
                .map(PrincipalIdentityDto::from)
                .collect(),
        );
    }
    Ok(())
}
