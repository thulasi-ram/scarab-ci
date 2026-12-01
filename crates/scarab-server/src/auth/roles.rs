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

/// [`LiveRoles`] of `principal`: its bindings in every org it holds one in.
pub(crate) async fn live_roles<S: AuthState + ?Sized>(
    st: &S,
    principal: &Principal,
) -> Result<LiveRoles, ApiError> {
    let global = principal.roles.iter().copied().max();
    let mut bound = Vec::new();
    if let Some(rbac) = st.auth_ports().rbac {
        let subject = &principal.subject;
        let orgs = rbac
            .orgs_of(subject)
            .await
            .map_err(|_| ApiError::Forbidden)?;
        for org in orgs {
            let bindings = rbac.bindings(&org).await.map_err(|_| ApiError::Forbidden)?;
            bound.extend(
                bindings
                    .into_iter()
                    .map(|(b, _)| b)
                    .filter(|b| &b.subject == subject)
                    .map(|b| (b.scope, b.role)),
            );
        }
    }
    Ok(LiveRoles { global, bound })
}
