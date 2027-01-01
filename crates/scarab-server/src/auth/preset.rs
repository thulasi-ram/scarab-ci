//! What the server, never the network, sets on a request's task before it
//! is authenticated. Each task-local here has one setter, and each setter
//! one caller:
//!
//! - the route's ApiOperation ([`with_route_operation`]), set by the step-up
//!   guard (`api::step_up::guard::guard_with`) around every routed request;
//! - a replayed StepUpConfirmationRequest's credential ([`replaying`]), set
//!   by `step_up::requests::replay`, which the step-up confirm endpoint
//!   calls around its replay (ADR-0073 §6);
//! - a PluginApi call's DelegatedCallerHandle ([`delegating`]), set by the
//!   PluginApi middleware (`api::plugin::api::authenticate_delegated_call`)
//!   once it has checked the handle (ADR-0086 §4).
//!
//! [`authenticated_as_this_request`] carries all three into a task the
//! request starts. `authenticate` reads them: a delegated call first, then a replay, and
//! only then the request's headers. The callers are built here, from the
//! stores, re-checked live on every call.

use std::future::Future;
use std::sync::Arc;

use axum::http::StatusCode;
use scarab_identity::{Principal, PrincipalToken, Role};

use crate::auth::roles::still_install_owner;
use crate::auth::roles::token_owner_roles;
use crate::auth::session::session_hash;
use crate::auth::tokens::usable_on_core_routes;
use crate::auth::{AuthPorts, AuthVia, Caller, SessionFacts, SessionSecret};
use crate::base::error::ApiError;
use crate::base::people::People;

/// An ApiOperation (ADR-0086 §5) as authentication reads it: its id and
/// the label a refusal names it by.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RouteOperation {
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
}

tokio::task_local! {
    /// The ApiOperation of the route the current request matched (ADR-0086
    /// §5), set by [`with_route_operation`] — which only the step-up
    /// guard's `api::step_up::guard::guard_with` calls — around the whole request: what
    /// `authenticate` checks a token's operation list against. `None` when
    /// the request matched no route of the table.
    static ROUTE_OPERATION: Option<RouteOperation>;
}

/// The ApiOperation of the route the current request matched. `None` when
/// it matched none, or outside a request the guard runs (a token that
/// carries an operation list is then refused).
pub(super) fn route_operation() -> Option<RouteOperation> {
    ROUTE_OPERATION.try_with(|op| *op).ok().flatten()
}

/// Run one request with its route's ApiOperation set ([`route_operation`]).
/// The step-up guard's `api::step_up::guard::guard_with` is its one caller.
pub(crate) async fn with_route_operation<F: Future>(
    operation: Option<RouteOperation>,
    request: F,
) -> F::Output {
    ROUTE_OPERATION.scope(operation, request).await
}

impl Caller {
    /// Whether this caller may use `op` beyond its route's own operation: the
    /// token's list admits it, and on a PluginApi call the DelegatedCallerHandle's
    /// operations name it too. A Plugin caller with no delegated call in scope is
    /// refused (fail closed).
    pub(crate) fn admits_operation(&self, op: &str) -> bool {
        let token_ok = self
            .grant
            .as_ref()
            .is_none_or(|t| t.admits_operation(Some(op)));
        let handle_ok = match (&self.plugin_installation, delegated_call()) {
            (None, _) => true,
            (Some(_), Some(call)) => call.operations.iter().any(|o| o == op),
            (Some(_), None) => false,
        };
        token_ok && handle_ok
    }

    /// Refuse a token that carries an ApiOperation list (ADR-0086 §5, §6)
    /// on a request whose route's operation is not in it, or whose route
    /// names no operation at all: fail-closed, so a route the guard did not
    /// see can never widen a limited token. Any other caller passes.
    pub(super) fn admit_route_operation(&self) -> Result<(), ApiError> {
        let Some(token) = &self.grant else {
            return Ok(());
        };
        let operation = route_operation();
        if token.admits_operation(operation.map(|op| op.id)) {
            return Ok(());
        }
        let message = match operation {
            Some(op) => format!(
                "this API token may not use the operation `{}` ({}); it may use: {}",
                op.id,
                op.label,
                token.operations.as_deref().unwrap_or_default().join(", ")
            ),
            None => "this API token is limited to a list of operations, and this request \
                     matched no route that names one"
                .to_string(),
        };
        Err(ApiError::Coded {
            status: StatusCode::FORBIDDEN,
            code: "operation_not_granted",
            message,
        })
    }
}

/// Who raised the request being replayed, as the replay re-checks it.
#[derive(Debug, Clone)]
pub(crate) enum ReplayRequester {
    /// An issued API token, by row id.
    ApiToken(String),
    /// A session presented as Bearer, by its id (opened from the seal).
    BearerSession(SessionSecret),
}

/// The credential a replay runs as: who raised the confirmed request, and
/// the human it acts for. The rest of what a replay may do (the one
/// operation, its digest) is the step-up's, and stays there.
#[derive(Debug, Clone)]
pub(crate) struct ReplayCredential {
    pub(crate) requester: ReplayRequester,
    pub(crate) for_human: String,
    /// A Bearer session's global roles are capped at what the session held
    /// when it raised the request.
    pub(crate) role_cap: Option<Role>,
}

tokio::task_local! {
    /// Set by [`replaying`] — which only the step-up confirm endpoint's
    /// replay calls — and nowhere else. No header, body or route can set it.
    static REPLAYED: Arc<ReplayCredential>;
}

/// Run a confirmed StepUpConfirmationRequest's replay as `credential`.
/// `step_up::requests::replay` is its one caller.
pub(crate) async fn replaying<F: Future>(credential: ReplayCredential, request: F) -> F::Output {
    REPLAYED.scope(Arc::new(credential), request).await
}

/// The credential of the request being replayed on this task, if any.
pub(super) fn replayed_credential() -> Option<Arc<ReplayCredential>> {
    REPLAYED.try_with(Arc::clone).ok()
}

/// The caller a replay runs as (ADR-0073 §6): the requester re-checked NOW
/// and narrowed to its human's live authority. Never from headers.
pub(super) async fn replay_caller(
    st: &AuthPorts<'_>,
    a: &ReplayCredential,
) -> Result<Caller, ApiError> {
    let now = st.clock.now().await.0;
    match &a.requester {
        ReplayRequester::ApiToken(id) => {
            let store = st.api_tokens.as_ref().ok_or(ApiError::Unauthorized)?;
            let token = store
                .by_id(id)
                .await
                .map_err(|_| ApiError::Unauthorized)?
                .ok_or(ApiError::Unauthorized)?;
            // Revoked or expired since it asked: it asks for nothing now.
            if !token.is_live(now)
                || token.owner_subject != a.for_human
                || !usable_on_core_routes(&token)
            {
                return Err(ApiError::Unauthorized);
            }
            // The token's grant stays attached, so every decision is
            // min(its ceiling and scope, the owner's live role) — and "a token
            // may not mint tokens" still holds.
            let roles = token_owner_roles(st, &token.owner_subject).await;
            let handle = People::lookup(st.identities, [token.owner_subject.as_str()])
                .await
                .handle(&token.owner_subject);
            Ok(Caller {
                principal: Principal {
                    subject: token.owner_subject.clone(),
                    handle,
                    display_name: Some(format!("API token \u{201c}{}\u{201d}", token.name)),
                    roles,
                },
                grant: Some(token),
                via: Some(AuthVia::Bearer),
                session: None,
                plugin_installation: None,
                service_account_roles: None,
            })
        }
        ReplayRequester::BearerSession(sid) => {
            let sessions = st.sessions.as_ref().ok_or(ApiError::Unauthorized)?;
            let session = sessions
                .get(&sid.0)
                .await
                .map_err(|_| ApiError::Unauthorized)?
                .ok_or(ApiError::Unauthorized)?;
            // Logged out or expired since it asked: nothing runs.
            if !session.is_valid(now) || session.principal.subject != a.for_human {
                return Err(ApiError::Unauthorized);
            }
            // Global roles: the human's LIVE bootstrap role, never above what
            // the session held when it asked. Bindings are read live by every
            // scoped decision, as for any session.
            let was_owner = a.role_cap.is_some_and(|cap| cap >= Role::Owner);
            let roles = if was_owner && still_install_owner(st, &a.for_human).await? {
                vec![Role::Owner]
            } else {
                Vec::new()
            };
            Ok(Caller {
                principal: Principal {
                    subject: session.principal.subject.clone(),
                    handle: session.principal.handle.clone(),
                    display_name: session.principal.display_name.clone(),
                    roles,
                },
                grant: None,
                via: Some(AuthVia::Bearer),
                session: Some(SessionFacts {
                    id: sid.clone(),
                    id_hash: session_hash(&session.id),
                    fresh_login_until: None,
                }),
                plugin_installation: None,
                service_account_roles: None,
            })
        }
    }
}

/// One PluginApi call in flight: what `authenticate` builds the caller
/// from.
#[derive(Debug, Clone)]
pub(crate) struct DelegatedCall {
    pub(crate) installation_id: String,
    /// The handle's operations: the intersection `authenticate` checks the
    /// route against again.
    pub(crate) operations: Vec<String>,
    /// The caller's PrincipalToken, as read on this call.
    pub(crate) token: PrincipalToken,
}

tokio::task_local! {
    /// Set by [`delegating`] — which only the PluginApi middleware,
    /// `api::plugin::api::authenticate_delegated_call`, calls — around one
    /// PluginApi call, and nowhere else. No header, body or route can set it.
    static DELEGATED_CALL: Arc<DelegatedCall>;
}

/// Run one PluginApi call as `call`. The PluginApi middleware is its one
/// caller.
pub(crate) async fn delegating<F: Future>(call: DelegatedCall, request: F) -> F::Output {
    DELEGATED_CALL.scope(Arc::new(call), request).await
}

/// The PluginApi call this task serves, if any.
pub(super) fn delegated_call() -> Option<Arc<DelegatedCall>> {
    DELEGATED_CALL.try_with(Arc::clone).ok()
}

/// `work`, a part of this request that runs in a task of its own, with all
/// that `authenticate` reads of the request beside its headers: the route's
/// operation, and the PluginApi call or the replay it is part of.
pub(crate) fn authenticated_as_this_request<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let operation = route_operation();
    let replayed = replayed_credential();
    let delegated = delegated_call();
    async move {
        let work = ROUTE_OPERATION.scope(operation, work);
        match (replayed, delegated) {
            (Some(replayed), _) => REPLAYED.scope(replayed, work).await,
            (None, Some(call)) => DELEGATED_CALL.scope(call, work).await,
            (None, None) => work.await,
        }
    }
}

/// The caller a PluginApi call runs as: the handle's PrincipalToken, its
/// grant attached (scope, role ceiling and operation list), its owner's
/// live roles re-derived, and the installation recorded so every write's
/// DelegationTrail names it. Never from headers.
pub(super) async fn delegated_caller(
    st: &AuthPorts<'_>,
    call: &DelegatedCall,
) -> Result<Caller, ApiError> {
    // The middleware checked this; checked again so `authenticate` never
    // depends on it alone.
    let operation = route_operation();
    if !operation.is_some_and(|op| call.operations.iter().any(|o| o == op.id)) {
        return Err(operation_not_granted(operation.map(|op| op.id)));
    }
    let token = call.token.clone();
    let roles = token_owner_roles(st, &token.owner_subject).await;
    let handle = People::lookup(st.identities, [token.owner_subject.as_str()])
        .await
        .handle(&token.owner_subject);
    Ok(Caller {
        principal: Principal {
            subject: token.owner_subject.clone(),
            handle,
            display_name: Some(format!(
                "{} through plugin installation {}",
                token.name, call.installation_id
            )),
            roles,
        },
        grant: Some(token),
        via: Some(AuthVia::Bearer),
        session: None,
        plugin_installation: Some(call.installation_id.clone()),
        service_account_roles: None,
    })
}

pub(crate) fn operation_not_granted(operation: Option<&str>) -> ApiError {
    ApiError::Coded {
        status: StatusCode::FORBIDDEN,
        code: "operation_not_granted",
        message: match operation {
            Some(op) => format!("this delegated caller handle may not use the operation `{op}`"),
            None => "this request matched no route that names an operation".into(),
        },
    }
}
