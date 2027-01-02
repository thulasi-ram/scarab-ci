//! The signed-in caller: who they are, and the orgs they may mint tokens for
//! or administer.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::api::auth::rbac::PrincipalIdentityDto;
use crate::auth::roles::token_owner_roles;
use crate::auth::{authenticate, Caller};
use crate::base::error::ApiError;
use crate::state::AppState;

/// The authenticated principal — powers the UI's identity menu.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeResponse {
    /// The Principal's id: stable, random, never shown as a name.
    pub subject: String,
    /// The same id, under the name every person response uses.
    pub id: String,
    /// The Principal's handle (`github:alice`): what people read and type.
    pub handle: String,
    /// Human display name, when the identity provides one.
    pub display_name: Option<String>,
    /// The principal's Scarab-native roles (e.g. `["Owner"]`).
    pub roles: Vec<String>,
    /// May this principal administer org-level settings? The gate on
    /// the global Settings area — the UI hides the nav entry when false, since
    /// nothing there is actionable or informative without `Administer`.
    ///
    /// True for a globally-`Administer` role, or an `Admin`+ binding on the Org
    /// scope of any org the caller can see. Deliberately *not* implied by a
    /// Project-scoped `Administer`: administering one repo does not grant the
    /// org's secrets or its forge connections (Org inherits down, never
    /// up).
    pub can_administer: bool,
    /// The orgs this principal may administer, for the Settings area to act on.
    /// One entry in practice (single implicit Org) — a list because
    /// `Org` remains the model's real inheritance root, not a collapsed
    /// constant. Empty on a fresh install: an org only exists once a Project is
    /// bound to it, so `can_administer` can be true with nothing to administer
    /// yet.
    pub admin_orgs: Vec<String>,
    /// Does the caller hold a global `Administer` role? Only such a caller
    /// may add the first connection of an Org that does not exist yet, or
    /// act on an unassigned connection (git-bug 19b0a45). Always `false` for
    /// an API token.
    pub global_admin: bool,
    /// Does this person hold no role at all: none in an org or a repository,
    /// none on all orgs, and none from signing in? Then there is nothing they
    /// can read, and somebody has to give them a role first. Always `false`
    /// for an API token.
    pub no_role: bool,
    /// The Environments whose protection rules this principal may change
    /// without being an org admin, sorted. Always empty for an API token and
    /// for a CLI session: a maintainer acts from a browser.
    pub maintained_environments: Vec<MaintainedEnvironmentDto>,
    /// The orgs this principal may mint a personal API token in, sorted: every
    /// org where they hold a role binding (org or project), and every org for
    /// a bootstrap owner. The mint still checks the role in the exact scope.
    /// Always empty for an API token, which may not mint.
    pub token_mint_orgs: Vec<String>,
    /// The provider accounts this Principal can sign in with.
    /// Empty when no identity store is wired (dev).
    pub identities: Vec<PrincipalIdentityDto>,
}

/// An Environment the caller maintains.
#[derive(Debug, Serialize, ToSchema)]
pub struct MaintainedEnvironmentDto {
    pub org: String,
    pub environment: String,
}

/// Who am I: the caller's principal
///
/// Return the current authenticated principal. In dev (auth disabled) this is
/// the synthetic Owner.
#[utoipa::path(
    get,
    path = "/v1/me",
    responses(
        (status = 200, body = MeResponse),
        (status = 401, description = "not authenticated")
    )
)]
pub(crate) async fn me(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<MeResponse>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let admin_orgs = administrable_orgs(&st, &caller).await?;
    let global_admin = caller.may_globally(Action::Administer);
    let no_role = no_role(&st, &caller).await?;
    let can_administer = global_admin || !admin_orgs.is_empty();
    let token_mint_orgs = token_mint_orgs(&st, &caller).await;
    let maintained_environments = maintained_environments(&st, &caller).await;
    let identities = match st.identities.as_ref() {
        Some(store) => store
            .identities_of(&caller.principal.subject)
            .await
            .map_err(ApiError::from)?
            .into_iter()
            .map(|i| PrincipalIdentityDto {
                provider: i.provider,
                handle: i.handle,
            })
            .collect(),
        None => Vec::new(),
    };
    // `roles` stays the caller's GLOBAL roles, which for a token caller is the
    // owner's C1 bootstrap and nothing else — so an API token never reports an
    // administrable org it could not actually act on.
    Ok(Json(MeResponse {
        id: caller.principal.subject.clone(),
        handle: caller.principal.handle().to_string(),
        subject: caller.principal.subject,
        display_name: caller.principal.display_name,
        roles: caller
            .principal
            .roles
            .iter()
            .map(|r| format!("{r:?}"))
            .collect(),
        can_administer,
        admin_orgs,
        global_admin,
        no_role,
        maintained_environments,
        token_mint_orgs,
        identities,
    }))
}

/// [`MeResponse::no_role`]. On a server with no role store a sign-in gives
/// every role there is.
async fn no_role(st: &AppState, caller: &Caller) -> Result<bool, ApiError> {
    let Some(rbac) = st.rbac.as_deref() else {
        return Ok(false);
    };
    if caller.grant.is_some() || !caller.principal.roles.is_empty() {
        return Ok(false);
    }
    let held = rbac.max_role(&caller.principal.subject).await?;
    Ok(held.is_none())
}

/// The Environments `caller` maintains, for the pages to offer. A store
/// failure only leaves the list empty; a change asks the store itself.
async fn maintained_environments(st: &AppState, caller: &Caller) -> Vec<MaintainedEnvironmentDto> {
    let Some(store) = st.environment_maintainers.as_ref() else {
        return Vec::new();
    };
    if !caller.is_browser_session() {
        return Vec::new();
    }
    match store.maintained_by(&caller.principal.subject).await {
        Ok(found) => found
            .into_iter()
            .map(|(org, environment)| MaintainedEnvironmentDto { org, environment })
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "could not read which Environments a person maintains");
            Vec::new()
        }
    }
}

/// The orgs `caller` may mint a personal API token in (see
/// [`MeResponse::token_mint_orgs`]): the same sources the mint bounds a
/// grant by, so the picker offers no org the mint refuses outright. A store
/// failure only leaves the list shorter.
async fn token_mint_orgs(st: &AppState, caller: &Caller) -> Vec<String> {
    if caller.grant.is_some() {
        return Vec::new();
    }
    let subject = &caller.principal.subject;
    let mut orgs = match st.rbac.as_ref() {
        Some(rbac) => rbac.orgs_of(subject).await.unwrap_or_default(),
        None => Vec::new(),
    };
    if !token_owner_roles(st, subject).await.is_empty() {
        if let Some(connections) = st.connections.as_ref() {
            orgs.extend(connections.list_orgs().await.unwrap_or_default());
        }
    }
    orgs.retain(|o| !o.is_empty());
    orgs.sort();
    orgs.dedup();
    orgs
}

/// The orgs `principal` may administer (ADR-0060), sorted and deduplicated.
///
/// The candidate set is the Org record (git-bug 19b0a45): the registry's
/// [`list_orgs`](scarab_forge::ForgeConnectionStore::list_orgs). A
/// globally-`Administer` role takes all of them; anyone else needs an
/// `Admin`+ role on that specific `Scope::Org`, or on all orgs (an API token:
/// one its scope covers).
pub(crate) async fn administrable_orgs(
    st: &AppState,
    caller: &Caller,
) -> Result<Vec<String>, ApiError> {
    let Some(connections) = st.connections.as_ref() else {
        return Ok(Vec::new()); // no registry wired (dev): no orgs exist yet
    };
    let mut orgs = connections.list_orgs().await.map_err(ApiError::from)?;
    if caller.may_globally(Action::Administer) {
        return Ok(orgs);
    }
    let administered = caller.tenants_where(st, Action::Administer).await?;
    orgs.retain(|org| administered.holds_org(org));
    Ok(orgs)
}
