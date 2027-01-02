//! Who a request is from, and whether they may act (ADR-0049).
//!
//! [`authenticate`] answers the [`Caller`]: from a credential the server
//! preset on the request's task ([`preset`]: a PluginApi call, a replayed
//! StepUpConfirmationRequest), else from the request's session or API token,
//! each re-checked live on every call. [`authorize_scoped`] then decides an
//! action in a scope from the caller's live roles.
//!
//! This layer reads the stores through [`AuthPorts`], which the server's
//! state hands it ([`AuthState`]); it uses only `base` below it.

use std::sync::Arc;

use axum::http::HeaderMap;
use scarab_engine::Clock;
use scarab_identity::{
    Action, ApiTokenStore, IdentityStore, Principal, RbacStore, ServiceAccountStore, SessionStore,
};

use crate::base::config::SignInReads;
use crate::base::error::ApiError;
use crate::base::oauth::OAuthAuthenticator;

pub mod access_log;
pub(crate) mod caller;
pub(crate) mod login;
pub(crate) mod preset;
pub(crate) mod roles;
pub(crate) mod session;
pub(crate) mod sign_ins;
pub(crate) mod still_allowed;
pub(crate) mod tokens;

pub(crate) use caller::{Caller, SessionFacts, SessionSecret};
pub(crate) use session::AuthVia;
use session::{presented_csrf, session_hash, session_id};
use tokens::{authenticate_api_token, ApiTokenUses, TokenHolder};

/// The stores and state authenticating a request reads. Each `None` is a
/// hand-built state (a test, or the dev stack) with that part off; with no
/// session store, authentication is off and every caller is a synthetic
/// Owner.
#[derive(Clone, Copy)]
pub(crate) struct AuthPorts<'a> {
    pub(crate) clock: &'a dyn Clock,
    /// Sessions, by id.
    pub(crate) sessions: Option<&'a dyn SessionStore>,
    /// Issued API tokens. `None`: every `scarab_pat_…` bearer is a 401.
    pub(crate) api_tokens: Option<&'a dyn ApiTokenStore>,
    /// Service accounts (ADR-0110). `None`: every `scarab_sat_…` bearer is a
    /// 401.
    pub(crate) service_accounts: Option<&'a dyn ServiceAccountStore>,
    /// Token uses counted and not yet written.
    pub(crate) api_token_uses: &'a ApiTokenUses,
    /// Scoped role bindings (ADR-0049 C2). `None`: only global roles count.
    pub(crate) rbac: Option<&'a dyn RbacStore>,
    /// Principals and their pinned identities (ADR-0069).
    pub(crate) identities: Option<&'a dyn IdentityStore>,
    /// The configured login providers, whose owners lists give the
    /// bootstrap role (ADR-0069).
    pub(crate) oauth_providers: &'a [Arc<OAuthAuthenticator>],
    /// What signing in gives a person who holds no role (ADR-0111 §1).
    pub(crate) sign_in_reads: SignInReads,
}

/// A state authentication can read: it hands out its [`AuthPorts`].
pub(crate) trait AuthState {
    fn auth_ports(&self) -> AuthPorts<'_>;
}

impl AuthState for AuthPorts<'_> {
    fn auth_ports(&self) -> AuthPorts<'_> {
        *self
    }
}

impl<T: AuthState + ?Sized> AuthState for &T {
    fn auth_ports(&self) -> AuthPorts<'_> {
        (**self).auth_ports()
    }
}

/// The stores authentication reads, owned: what a domain's state slice
/// carries so its handlers can authenticate ([`AuthState`]). Built from the
/// server's state, sharing its token-use count.
#[derive(Clone)]
pub(crate) struct AuthStores {
    clock: Arc<dyn Clock>,
    sessions: Option<Arc<dyn SessionStore>>,
    api_tokens: Option<Arc<dyn ApiTokenStore>>,
    service_accounts: Option<Arc<dyn ServiceAccountStore>>,
    api_token_uses: Arc<ApiTokenUses>,
    rbac: Option<Arc<dyn RbacStore>>,
    identities: Option<Arc<dyn IdentityStore>>,
    oauth_providers: Vec<Arc<OAuthAuthenticator>>,
    sign_in_reads: SignInReads,
}

impl AuthStores {
    /// `api_token_uses` must be the count the server flushes, shared: a
    /// fresh one would count apart and never be written.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        clock: Arc<dyn Clock>,
        sessions: Option<Arc<dyn SessionStore>>,
        api_tokens: Option<Arc<dyn ApiTokenStore>>,
        service_accounts: Option<Arc<dyn ServiceAccountStore>>,
        api_token_uses: Arc<ApiTokenUses>,
        rbac: Option<Arc<dyn RbacStore>>,
        identities: Option<Arc<dyn IdentityStore>>,
        oauth_providers: Vec<Arc<OAuthAuthenticator>>,
        sign_in_reads: SignInReads,
    ) -> Self {
        Self {
            clock,
            sessions,
            api_tokens,
            service_accounts,
            api_token_uses,
            rbac,
            identities,
            oauth_providers,
            sign_in_reads,
        }
    }
}

impl AuthState for AuthStores {
    fn auth_ports(&self) -> AuthPorts<'_> {
        AuthPorts {
            clock: self.clock.as_ref(),
            sessions: self.sessions.as_deref(),
            api_tokens: self.api_tokens.as_deref(),
            service_accounts: self.service_accounts.as_deref(),
            api_token_uses: &self.api_token_uses,
            rbac: self.rbac.as_deref(),
            identities: self.identities.as_deref(),
            oauth_providers: &self.oauth_providers,
            sign_in_reads: self.sign_in_reads,
        }
    }
}

/// Authenticate the request: resolve the credential (Bearer or cookie), enforce
/// expiry + the CSRF double-submit on cookie mutations, and return the
/// [`Caller`] — **no role decision** (that's [`authorize_scoped`]; `None` scope
/// for an untenanted resource).
/// With no session store configured, authn is **disabled** (dev/test) and every
/// caller is a synthetic Owner (the loud SCARAB_DEV_INSECURE posture).
pub(crate) async fn authenticate<S: AuthState + ?Sized>(
    st: &S,
    headers: &HeaderMap,
    action: Action,
) -> Result<Caller, ApiError> {
    let st = &st.auth_ports();
    // A StepUpConfirmationRequest being replayed (ADR-0073 §6): the request
    // carries no credential at all. The caller is rebuilt from what raised
    // it — the token by id, or the Bearer session — re-checked as live NOW
    // and narrowed to the human's live authority; headers are ignored, and
    // CSRF has nothing to defend (no browser sent this request). The
    // task-local is set only by the confirm endpoint around its replay.
    // A Plugin's call through PluginApi (ADR-0086 §4): the request carries
    // the installation's token and a DelegatedCallerHandle, which the
    // PluginApi middleware already checked. The caller is the handle's
    // PrincipalToken, narrowed to it; headers are ignored, as on a replay.
    // The task-local is set only by that middleware.
    if let Some(call) = preset::delegated_call() {
        let caller = preset::delegated_caller(st, &call).await?;
        access_log::note_caller(&caller);
        caller.admit_route_operation()?;
        return Ok(caller);
    }
    if let Some(credential) = preset::replayed_credential() {
        let caller = preset::replay_caller(st, &credential).await?;
        access_log::note_caller(&caller);
        caller.admit_route_operation()?;
        return Ok(caller);
    }
    let Some(sessions) = st.sessions.as_ref() else {
        let caller = Caller::dev_insecure_owner(Principal {
            subject: "anonymous".into(),
            handle: String::new(),
            display_name: None,
            roles: vec![scarab_identity::Role::Owner],
        });
        access_log::note_caller(&caller);
        return Ok(caller);
    };
    let (sid, via) = session_id(headers).ok_or(ApiError::Unauthorized)?;
    // Route on the prefix rather than probing both stores (ADR-0049
    // amendment): a mistyped token must fail as a token, with no chance of
    // being taken for a session id.
    if let Some(held_by) = TokenHolder::of(&sid) {
        let caller = authenticate_api_token(st, &sid, held_by, via).await?;
        access_log::note_caller(&caller);
        caller.admit_route_operation()?;
        return Ok(caller);
    }
    let session = sessions
        .get(&sid)
        .await
        .map_err(|_| ApiError::Unauthorized)?
        .ok_or(ApiError::Unauthorized)?;
    if !session.is_valid(st.clock.now().await.0) {
        return Err(ApiError::Unauthorized);
    }
    // Before the CSRF check, which refuses a read that only an admin may do.
    access_log::note_principal(&session.principal.subject, || {
        caller::session_label(via).to_string()
    });
    // CSRF (ADR-0049): a cookie-authenticated MUTATION must double-submit the
    // session's token in `x-csrf-token` — a cross-site form can make the
    // browser send the cookie, but it can never read the token. Bearer
    // requests (API/CLI) carry the credential explicitly; no CSRF surface.
    if action != Action::Read
        && via == AuthVia::Cookie
        && !session.csrf_matches(presented_csrf(headers))
    {
        return Err(ApiError::Forbidden);
    }
    let facts = SessionFacts {
        id: SessionSecret(session.id.clone()),
        id_hash: session_hash(&session.id),
        fresh_login_until: session.fresh_login_until(),
    };
    Ok(Caller {
        principal: roles::session_principal(st, session.principal).await?,
        grant: None,
        via: Some(via),
        session: Some(facts),
        plugin_installation: None,
        service_account_roles: None,
    })
}

/// May the person signed in with the login session whose id hashes to
/// `id_hash` still perform `action` in `scope`: the session is there and
/// unexpired now, and its Principal's live role allows the action. What a
/// credential minted from a browser session (a Plugin frame session)
/// re-checks on use, so a logout or a lost role ends it. `false` with no
/// session store: no credential was minted from a session then.
pub(crate) async fn login_session_may<S: AuthState + ?Sized>(
    st: &S,
    id_hash: &str,
    action: Action,
    scope: &scarab_identity::Scope,
) -> Result<bool, ApiError> {
    let ports = st.auth_ports();
    let Some(sessions) = ports.sessions else {
        return Ok(false);
    };
    let Some(session) = sessions
        .binding_by_id_hash(id_hash)
        .await
        .map_err(|_| ApiError::Unauthorized)?
    else {
        return Ok(false);
    };
    if !session.is_valid(ports.clock.now().await.0) {
        return Ok(false);
    }
    let principal = roles::session_principal(&ports, session.principal).await?;
    Ok(roles::live_role_in(&ports, &principal, scope)
        .await?
        .is_some_and(|role| role.allows(action)))
}

/// Authorize `action` in `scope` (ADR-0049 C2). The decision is scope-aware:
/// a flat **global** role on the principal (the C1/owners bootstrap) allows
/// everywhere; otherwise the native role bindings decide **for the request's
/// Org/Project** — never a live forge call. `None` scope (an untenanted
/// resource) is global-only.
pub(crate) async fn authorize_scoped<S: AuthState + ?Sized>(
    st: &S,
    headers: &HeaderMap,
    action: Action,
    scope: Option<&scarab_identity::Scope>,
) -> Result<Principal, ApiError> {
    Ok(authorize_scoped_caller(st, headers, action, scope)
        .await?
        .principal)
}

/// [`authorize_scoped`], answering the whole [`Caller`]: what a write that
/// records how it arrived needs ([`Caller::delegation_trail`], ADR-0086 §6),
/// and what a decision that depends on the credential needs (a token never
/// approves a Gate by itself).
pub(crate) async fn authorize_scoped_caller<S: AuthState + ?Sized>(
    st: &S,
    headers: &HeaderMap,
    action: Action,
    scope: Option<&scarab_identity::Scope>,
) -> Result<Caller, ApiError> {
    let caller = authenticate(st, headers, action).await?;
    authorize_caller(st, &caller, action, scope).await?;
    Ok(caller)
}

/// The decision of [`authorize_scoped`], for a caller already authenticated:
/// what a handler that reads something to know the scope asks, so that a
/// request with no credential reads nothing.
pub(crate) async fn authorize_caller<S: AuthState + ?Sized>(
    st: &S,
    caller: &Caller,
    action: Action,
    scope: Option<&scarab_identity::Scope>,
) -> Result<(), ApiError> {
    if let Some(scope) = scope {
        access_log::note_scope(scope);
    }
    if caller.may_globally(action) {
        return Ok(());
    }
    if let Some(scope) = scope {
        if caller.may(st, action, scope).await? {
            return Ok(());
        }
    }
    Err(ApiError::Forbidden)
}
