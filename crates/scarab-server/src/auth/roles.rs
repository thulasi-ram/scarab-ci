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
