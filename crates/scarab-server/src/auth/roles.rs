//! The role a principal holds in a scope right now. A role's name is
//! [`Role::as_str`](scarab_identity::Role::as_str).

use scarab_identity::Principal;

use crate::auth::AuthState;
use crate::base::error::ApiError;

/// The role `principal` holds in `scope` **right now**, across the two live
/// sources ADR-0049 recognises: the C1 global bootstrap carried on the
/// principal, and the C2 native bindings in the store. The higher wins, exactly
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
/// Project-scoped), or an install-wide role above the blanket `Viewer` every
/// login carries? What a security event asks before it names an Org, so a
/// stranger's request never lands in another Org's log. A store error
/// answers "no": the event is then Org-less, never planted.
pub(crate) async fn holds_role_in<S: AuthState + ?Sized>(
    st: &S,
    principal: &Principal,
    org: &str,
) -> bool {
    use scarab_identity::Role;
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

/// Every role `principal` holds **right now**, from the same two sources as
/// [`live_role_in`]: its global roles and its bindings, read once, so one
/// request can ask which tenants allow several actions.
pub(crate) struct LiveRoles {
    global: Option<scarab_identity::Role>,
    bound: Vec<(scarab_identity::Scope, scarab_identity::Role)>,
}

impl LiveRoles {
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
