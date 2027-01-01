//! The PluginApi middleware (ADR-0086 §4): on the broker listener, before
//! any public route runs for a Plugin, it proves the installation, finds the
//! DelegatedCallerHandle, re-reads the caller's token, journals the call,
//! checks the route's operation, takes a broker permit and spends the
//! handle, then runs the route as the caller — steps 1 to 7 of
//! [`crate::plugin::api`]'s notes. Minting a handle is there too.

use std::sync::Arc;

use axum::extract::{MatchedPath, Request};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use scarab_plugin::{
    DelegatedCallJournalEntry, DelegatedCallSpend, HandleRefusal, JournaledCall, PluginInstallation,
};

use crate::auth::access_log;
use crate::auth::caller::token_label;
use crate::auth::preset::{delegating, operation_not_granted, DelegatedCall};
use crate::base::error::ApiError;
use crate::plugin::api::{
    delegated_caller_handle_hash, DELEGATED_CALLER_HANDLE_HEADER, DELEGATED_CALLER_HANDLE_PREFIX,
};
use crate::plugin::endpoint_address::{endpoint_registration, EndpointResource};
use crate::plugin::gates::api_token_installation;
use crate::plugin::state::PluginState;
use crate::step_up::guard::RouteEntry;
use crate::step_up::ops::{self, Class};

fn unauthorized(why: &str) -> Response {
    tracing::info!(why, "plugin api: call refused");
    ApiError::Unauthorized.into_response()
}

/// Was `token` granted for an endpoint `installation` registers, and does the
/// URL it names still lead there? The audience must be byte for byte one of
/// this server's endpoint URLs, so a token minted for another host, a
/// prefixed path, or a URL with a query names nothing.
async fn granted_for_an_endpoint_of(
    st: &PluginState,
    token: &scarab_identity::PrincipalToken,
    installation: &PluginInstallation,
) -> bool {
    let audience = token.audience.as_deref();
    let resource = audience.and_then(|a| EndpointResource::parse(&st.public_url, a));
    let Some(resource) = resource.filter(|r| r.org() == installation.org) else {
        return false;
    };
    crate::plugin::endpoint_address::granted_endpoint(st, &token.id, &resource)
        .await
        .is_some_and(|t| {
            t.installation_id == installation.id
                && endpoint_registration(installation, &t.endpoint_path).is_some()
        })
}

/// A refusal, journaled: the row `journal_id` finishes with its status.
async fn refuse_journaled(
    st: &PluginState,
    call: &JournaledCall<'_>,
    refusal: Response,
) -> Response {
    let now = st.clock.now().await.0;
    if let Err(e) = call.finish(refusal.status().as_u16(), now).await {
        crate::base::metrics::record_plugin_journal_lost(1);
        let journal_id = call.journal_id();
        tracing::warn!(error = %e, journal_id, "plugin api: a refusal was not journaled");
    }
    refusal
}

/// The PluginApi middleware: steps 1 to 7 of [`crate::plugin::api`]'s notes. A route
/// layer, so the route is matched and its operation known before it runs.
pub(crate) async fn authenticate_delegated_call(
    table: &'static [RouteEntry],
    st: PluginState,
    req: Request,
    next: Next,
) -> Response {
    let Some(store) = st.delegated_calls.as_deref() else {
        return unauthorized("no delegated call store configured");
    };
    // 1. The installation, by its `scarab-api` token, kill switch read now;
    //    `trusted_service`, its publisher listed now.
    let installation = match api_token_installation(&st, req.headers()).await {
        Ok(i) => i,
        Err(e) => return e.into_response(),
    };
    if installation.manifest.trust_tier().is_none() {
        return ApiError::Denied(format!(
            "plugin installation `{}` registers no endpoint, so it may not call PluginApi",
            installation.name
        ))
        .into_response();
    }
    if let Err(e) = crate::plugin::policy::check_trusted_service(
        &st.plugin_policy,
        &installation.manifest,
        &installation.image,
    ) {
        return e.into_response();
    }
    if installation.held_by_the_runtime() {
        return ApiError::Denied(format!(
            "plugin installation `{}` is held by the plugin runtime ({})",
            installation.name,
            installation.runtime_status.as_str()
        ))
        .into_response();
    }
    // 2. The handle: required on every PluginApi call, of this installation
    //    and its org.
    let Some(value) = presented_handle(req.headers()) else {
        return unauthorized("no delegated caller handle");
    };
    let presented = match store
        .presented_handle(
            &delegated_caller_handle_hash(&value),
            &installation.id,
            &installation.org,
            async { st.clock.now().await.0 },
        )
        .await
    {
        Ok(p) => p,
        Err(HandleRefusal::Unknown) => return unauthorized("unknown delegated caller handle"),
        Err(HandleRefusal::Store(e)) => {
            return crate::plugin::store::plugin_store_api_error(e).into_response()
        }
        Err(HandleRefusal::OtherInstallation) => {
            return unauthorized("a delegated caller handle of another installation")
        }
        Err(HandleRefusal::Expired) => return unauthorized("an expired delegated caller handle"),
    };
    let now = presented.now_ms();
    let handle = presented.handle();
    // 3. The caller's token: live, `oauth`, of this org, granted for one of
    //    this installation's endpoints.
    let Some(tokens) = st.api_tokens.as_ref() else {
        return unauthorized("no token store configured");
    };
    let token = match tokens.by_id(&handle.token_id).await {
        Ok(Some(t)) if t.is_live(now) => t,
        Ok(_) => return unauthorized("the handle's token is revoked, expired or unknown"),
        Err(_) => return unauthorized("the token store could not be read"),
    };
    if token.kind != scarab_identity::PrincipalTokenKind::Oauth
        || token.scope.org() != installation.org
        || !granted_for_an_endpoint_of(&st, &token, &installation).await
    {
        return unauthorized("the handle's token was not granted for this installation's endpoint");
    }
    access_log::note_principal(&token.owner_subject, || {
        token_label(&token, Some(&installation.id))
    });
    access_log::note_scope(&scarab_identity::Scope::Org(installation.org.clone()));
    let matched = req.extensions().get::<MatchedPath>().map(|m| m.as_str());
    let Some(op) = crate::step_up::guard::route_entry(table, req.method(), matched).map(|e| e.op)
    else {
        return operation_not_granted(None).into_response();
    };
    // 4. The journal: a call that cannot be recorded is not made. The
    //    request id is ours; the plugin's own goes beside it.
    let plugin_request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.chars()
                .take(scarab_plugin::MAX_PLUGIN_REQUEST_ID_CHARS)
                .collect::<String>()
        });
    let entry = DelegatedCallJournalEntry {
        installation_id: installation.id.clone(),
        org: installation.org.clone(),
        handle_id: handle.id.clone(),
        caller_subject: token.owner_subject.clone(),
        token_id: token.id.clone(),
        token_kind: token.kind.as_str().to_string(),
        oauth_client: token.oauth_client.clone(),
        operation: op.id.to_string(),
        method: req.method().as_str().to_string(),
        path: req.uri().path().to_string(),
        request_id: uuid::Uuid::new_v4().to_string(),
        plugin_request_id,
        started_at: now,
    };
    let call = match presented.journal(&entry).await {
        Ok(call) => call,
        Err(e) => {
            tracing::warn!(error = %e, "plugin api: the call could not be journaled; refused");
            return ApiError::Unavailable(
                "the delegated call could not be journaled, so it was not made".into(),
            )
            .into_response();
        }
    };
    // 5. The route's operation: in the handle, in the token's own list, in
    //    the installed manifest's `may`, and delegable at all.
    let allowed = call.grants(op.id)
        && token.admits_operation(Some(op.id))
        && installation.manifest.delegable_operations().contains(op.id)
        && ops::delegable(op).is_ok();
    if !allowed {
        let refusal = operation_not_granted(Some(op.id)).into_response();
        return refuse_journaled(&st, &call, refusal).await;
    }
    // 6. One of the installation's broker permits, held to the end of the
    //    response body; then one call, and one write for anything that is
    //    not a read.
    let permit = match req
        .extensions()
        .get::<Arc<crate::plugin::broker_proxy::BrokerProxy>>()
        .and_then(|proxy| proxy.try_plugin_api_permit(&installation.id))
    {
        Some(permit) => permit,
        None => {
            let refusal = ApiError::TooManyRequests(
                "this plugin installation has as many broker requests in flight, or in the \
                 last minute, as it may"
                    .into(),
            )
            .into_response();
            return refuse_journaled(&st, &call, refusal).await;
        }
    };
    let write = !matches!(op.class, Class::Read);
    let refusal = match call.spend(write).await {
        Ok(DelegatedCallSpend::Spent) => None,
        Ok(DelegatedCallSpend::Exhausted) => Some(
            ApiError::TooManyRequests(format!(
                "this delegated caller handle has no {} left",
                if write { "calls or writes" } else { "calls" }
            ))
            .into_response(),
        ),
        Ok(DelegatedCallSpend::Gone) => Some(unauthorized("the handle expired meanwhile")),
        Err(e) => Some(crate::plugin::store::plugin_store_api_error(e).into_response()),
    };
    if let Some(refusal) = refusal {
        return refuse_journaled(&st, &call, refusal).await;
    }
    // 7. The route, as the caller.
    let delegated = DelegatedCall {
        installation_id: installation.id,
        operations: call.operations().to_vec(),
        token,
    };
    let resp = delegating(delegated, next.run(req)).await;
    let done = st.clock.now().await.0;
    if let Err(e) = call.finish(resp.status().as_u16(), done).await {
        crate::base::metrics::record_plugin_journal_lost(1);
        let journal_id = call.journal_id();
        tracing::warn!(error = %e, journal_id, "plugin api: the call's result was not journaled");
    }
    hold_until_body_ends(resp, permit)
}

/// `resp` with `permit` held until its body has been sent or dropped, so a
/// streamed answer keeps its broker permit to the end.
fn hold_until_body_ends(
    resp: Response,
    permit: crate::plugin::broker_proxy::ProxyPermit,
) -> Response {
    use futures::StreamExt as _;
    let (parts, body) = resp.into_parts();
    let stream = body.into_data_stream().map(move |chunk| {
        let _held = &permit;
        chunk
    });
    Response::from_parts(parts, axum::body::Body::from_stream(stream))
}

/// The handle a request presents, if it presents one that looks like one.
fn presented_handle(headers: &HeaderMap) -> Option<String> {
    headers
        .get(DELEGATED_CALLER_HANDLE_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.starts_with(DELEGATED_CALLER_HANDLE_PREFIX))
        .map(str::to_string)
}
