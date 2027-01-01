//! The role a principal holds in a scope right now. A role's name is
//! [`Role::as_str`](scarab_identity::Role::as_str).

use scarab_identity::{IdentityError, Principal, Role};

use crate::auth::{AuthPorts, AuthState};
use crate::base::error::ApiError;
use crate::base::people::principal_names;

/// Is `subject` in the operator's owners list (`scarab.oauth.owners`) **right
/// now**: by id or handle (those of accounts merged into it included), or by
/// the verified email of one of its linked identities under that provider's
/// rules? The email is the one the person's last sign-in through that provider
/// stored. An identity store error is an error, never a "no".
pub(crate) async fn is_install_owner<S: AuthState + ?Sized>(
    st: &S,
    subject: &str,
) -> Result<bool, IdentityError> {
    let ports = st.auth_ports();
    let names = principal_names(ports.identities, subject).await?;
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    if ports
        .oauth_providers
        .iter()
        .any(|p| p.matches_owner(&names, None))
    {
        return Ok(true);
    }
    let Some(store) = ports.identities else {
        return Ok(false);
    };
    let identities = store.identities_of(subject).await?;
    Ok(identities.iter().any(|i| {
        let email = i.email.as_deref().filter(|_| i.email_verified);
        ports
            .oauth_providers
            .iter()
            .filter(|p| p.provider_id() == i.provider)
            .any(|p| p.matches_owner(&[], email))
    }))
}

/// The global roles an issued token can re-derive for `subject` on **every**
/// request: the C1 bootstrap owners list, and nothing else.
///
/// Deliberately not `Principal::roles` off a session. Those are a login-time
/// snapshot — including the blanket `Viewer` a login may hand every human — and a
/// token capped by them would be capped by authority nothing can re-check
/// later, which is the frozen-authority trap this design exists to avoid. The
/// mint endpoint bounds a grant with exactly this view too, so what a minter is
/// allowed to issue and what the token will actually do cannot drift.
pub(crate) async fn token_owner_roles<S: AuthState + ?Sized>(st: &S, subject: &str) -> Vec<Role> {
    let st = st.auth_ports();
    // An owners entry naming an id since merged into this Principal still
    // means them (ADR-0069 §6). A store failure leaves only the subject's
    // id, which only ever costs authority. An entry is typed as a handle and
    // may be an id (ADR-0080 §4), so both of each name count.
    let names = principal_names(st.identities, subject)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(subject, error = %e, "could not read the Principal's names; only its id is matched against the owners entries");
            vec![subject.to_string()]
        });
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    // The owners list is install-wide (ADR-0069), so any provider's view of it
    // answers; `max` keeps this correct should they ever differ.
    st.oauth_providers
        .iter()
        .filter_map(|o| o.bootstrap_owner_role(&names))
        .max()
        .into_iter()
        .collect()
}

/// The person a login session belongs to, with the global role they hold
/// **now**. The session keeps the roles of the sign-in, and the owners list can
/// change while it lasts: someone taken off it is from their next request what
/// a new sign-in would make them, and that is the same for everybody else who
/// is no owner ([`SignInReads`](crate::base::config::SignInReads)): a `Viewer`,
/// or nobody until a role is given to them. Someone added to the list signs in
/// again: a session never gains a role.
///
/// The server always has a login provider when it has sessions
/// (`serve::boot`). Without one there is no list to ask, and the session's roles
/// stand: a test that signs people in with a fake.
pub(super) async fn session_principal(
    ports: &AuthPorts<'_>,
    mut principal: Principal,
) -> Result<Principal, ApiError> {
    if ports.oauth_providers.is_empty() {
        return Ok(principal);
    }
    let elevated = principal.roles.iter().any(|r| *r > Role::Viewer);
    if elevated && still_install_owner(ports, &principal.subject).await? {
        return Ok(principal);
    }
    let stored = if elevated {
        vec![Role::Viewer]
    } else {
        principal.roles
    };
    principal.roles = ports.sign_in_reads.of_a_reader(stored);
    Ok(principal)
}

/// [`is_install_owner`], for a person signed in with a session: while it cannot
/// be told, the request fails as a failure of the server and runs with neither
/// role.
pub(super) async fn still_install_owner(
    ports: &AuthPorts<'_>,
    subject: &str,
) -> Result<bool, ApiError> {
    is_install_owner(ports, subject).await.map_err(|e| {
        tracing::error!(%subject, error = %e, "could not check whether a signed-in person is still in the owners list");
        ApiError::Unavailable(
            "could not check your administrator role; try again in a moment. An operator finds \
             the error in the server's log"
                .into(),
        )
    })
}

/// The role `principal` holds in `scope` **right now**, across the two live
/// sources ADR-0049 recognises: the C1 global bootstrap carried on the
/// principal (of a login session: through [`session_principal`]), and the C2 native bindings in the store. The higher wins, exactly
/// as [`authorize_scoped`](crate::auth::authorize_scoped) has always treated them.
///
/// "Right now" is the load-bearing word for tokens. This is re-read on every
/// request rather than frozen into the token row at mint, which is why a
/// demotion reaches a token the instant it lands.
pub(crate) async fn live_role_in<S: AuthState + ?Sized>(
    st: &S,
    principal: &Principal,
    scope: &scarab_identity::Scope,
) -> Result<Option<scarab_identity::Role>, ApiError> {
    let st = st.auth_ports();
    let global = principal.roles.iter().copied().max();
    let bound = match st.rbac.as_ref() {
        Some(rbac) => rbac
            .role_of(&principal.subject, scope)
            .await
            .map_err(|_| ApiError::Forbidden)?,
        None => None,
    };
    Ok(global.into_iter().chain(bound).max())
}

/// Does `principal` hold a live role in Org `org` — a binding there (Org- or
/// Project-scoped), a role on all orgs, or an install-wide role above the
/// blanket `Viewer` a login may carry? What a security event asks before it names an Org, so a
/// stranger's request never lands in another Org's log. A store error
/// answers "no": the event is then Org-less, never planted.
pub(crate) async fn holds_role_in<S: AuthState + ?Sized>(
    st: &S,
    principal: &Principal,
    org: &str,
) -> bool {
    if principal.roles.iter().any(|r| *r > Role::Viewer) {
        return true;
    }
    match st.auth_ports().rbac {
        Some(rbac) => rbac
            .orgs_of(&principal.subject)
            .await
            .is_ok_and(|orgs| orgs.iter().any(|o| o == org)),
        None => false,
    }
}

/// Does the person `id` have access to Org `org` now: a role there, or an
/// install-wide one?
pub(crate) async fn principal_has_access<S: AuthState + ?Sized>(
    st: &S,
    id: &str,
    org: &str,
) -> bool {
    let person = Principal {
        subject: id.to_string(),
        handle: String::new(),
        display_name: None,
        roles: token_owner_roles(st, id).await,
    };
    holds_role_in(st, &person, org).await
}

/// Every role `principal` holds **right now**, from the same two sources as
/// [`live_role_in`]: its global roles and its bindings, read once, so one
/// request can ask which tenants allow several actions.
pub(crate) struct LiveRoles {
    global: Option<scarab_identity::Role>,
    bound: Vec<(scarab_identity::Scope, scarab_identity::Role)>,
}

impl LiveRoles {
    /// The roles of a service account: its own, and no global one.
    pub(super) fn of_service_account(
        bound: Vec<(scarab_identity::Scope, scarab_identity::Role)>,
    ) -> Self {
        Self {
            global: None,
            bound,
        }
    }

    /// The tenants in which the roles allow `action`: every tenant for a
    /// global role that allows it, else the orgs where an Org binding's role
    /// allows it and the repositories where a Project binding's does (an
    /// Org role inherits down, so its repositories are in its org).
    pub(crate) fn tenants_where(
        &self,
        action: scarab_identity::Action,
    ) -> scarab_engine::TenantScope {
        if self.global.is_some_and(|r| r.allows(action)) {
            return scarab_engine::TenantScope::every();
        }
        let mut tenants = scarab_engine::TenantScope::none();
        for (scope, role) in &self.bound {
            if !role.allows(action) {
                continue;
            }
            match scope {
                scarab_identity::Scope::Org(o) => tenants.add_org(o),
                scarab_identity::Scope::Project { org, name } => tenants.add_project(org, name),
            }
        }
        tenants
    }
}

/// [`LiveRoles`] of `principal`: its global roles and its own bindings, in
/// one read of each.
pub(crate) async fn live_roles<S: AuthState + ?Sized>(
    st: &S,
    principal: &Principal,
) -> Result<LiveRoles, ApiError> {
    let global = principal.roles.iter().copied().max();
    let bound = match st.auth_ports().rbac {
        Some(rbac) => rbac
            .bindings_of(&principal.subject)
            .await
            .map_err(|_| ApiError::Forbidden)?
            .into_iter()
            .map(|b| (b.scope, b.role))
            .collect(),
        None => Vec::new(),
    };
    Ok(LiveRoles { global, bound })
}
