//! Whether a [`Caller`] may go on with what they opened. A request is checked
//! once, when it starts; a debug shell or a followed log can stay open for
//! hours after that.

use std::time::Duration;

use scarab_identity::{Action, Scope};

use super::{login_session_may, tokens, AuthState, Caller};
use crate::base::error::ApiError;

/// How often what stays open is checked again: how long it can outlive the
/// session, the token or the role it was opened with.
const CHECKED_EVERY: Duration = Duration::from_secs(30);

/// Ends once `caller` may no longer do `action` in `scope`: they signed out,
/// their token was revoked, they lost the role, or an owner removed their
/// access, on whichever replica. A check the store does not answer says
/// nothing, and the next one decides.
pub(crate) async fn until_refused<S: AuthState>(
    st: S,
    caller: Caller,
    action: Action,
    scope: Option<Scope>,
) {
    // With no org, only a global role counts, and no binding names this one.
    let scope = scope.unwrap_or_else(|| Scope::Org(String::new()));
    // At any point of the first interval: after a server starts, every browser
    // opens its streams again at once.
    let mut wait = CHECKED_EVERY.mul_f64(rand::random());
    loop {
        tokio::time::sleep(wait).await;
        wait = CHECKED_EVERY;
        if matches!(still_may(&st, &caller, action, &scope).await, Ok(false)) {
            return;
        }
    }
}

async fn still_may<S: AuthState>(
    st: &S,
    caller: &Caller,
    action: Action,
    scope: &Scope,
) -> Result<bool, ApiError> {
    if let Some(session) = &caller.session {
        return login_session_may(st, &session.id_hash, action, scope).await;
    }
    let ports = st.auth_ports();
    let (Some(token), Some(tokens)) = (&caller.grant, ports.api_tokens) else {
        // No sign-in on this server: there is nothing to lose.
        return Ok(true);
    };
    let now = ports.clock.now().await.0;
    if !tokens
        .by_id(&token.id)
        .await?
        .is_some_and(|t| t.is_live(now))
    {
        return Ok(false);
    }
    if caller.service_account_roles.is_none() {
        return caller.may(st, action, scope).await;
    }
    // The caller has the roles the account held when it asked.
    let roles = tokens::service_account_roles(&ports, token)
        .await
        .map_err(|e| ApiError::Unavailable(e.to_string()))?;
    let Some(roles) = roles else {
        return Ok(false);
    };
    let caller = Caller {
        service_account_roles: Some(roles),
        ..caller.clone()
    };
    caller.may(st, action, scope).await
}
