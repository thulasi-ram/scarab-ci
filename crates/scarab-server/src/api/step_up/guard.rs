//! The step-up guard (ADR-0073 §3, and "The guard" in its Implementation
//! notes): one middleware on every route of the main router, deciding from
//! the route's registered [`Op`] (the table and the canonical form are
//! [`crate::step_up::guard`]).
//!
//! 1. A mutating request on a (method, path) the table does not know is
//!    refused 500 — fail-closed at runtime, whatever the tests missed.
//! 0. Every request runs with its route's ApiOperation set
//!    ([`route_operation`](crate::auth::preset), ADR-0086 §5), reads included, so `authenticate`
//!    can hold a token to its operation list.
//! 2. Reads, ceremonies, tightenings and ungoverned routes pass untouched.
//!    A GET registered as a crown jewel (the debug shell) is not a read.
//! 3. With step-up off (dev-insecure, hand-built test states) everything
//!    passes; a conditional route still gets a [`GuardCtx`] that answers
//!    "off".
//! 4. Otherwise the body is buffered (within the default body limit), the
//!    caller authenticated exactly as the handler will (401, CSRF), and the
//!    request's canonical form digested under `K_digest`. A non-empty body
//!    that is not JSON the guard can parse is refused 400, so no request
//!    runs on a body whose summary and Org the guard could not read.
//! 5. A caller who holds no role reaching the op's `min_role` anywhere goes
//!    straight to the handler, which refuses it for its role.
//! 6. A crown jewel needs a step-up BEFORE the handler; `op.authorised` is
//!    written before it runs (fail-closed) and `op.completed` after
//!    (best-effort).
//! 7. A conditional route's handler decides; a 2xx with the question
//!    unanswered is a bug (debug: panic; release: `guard.not_consulted`).
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use scarab_identity::{security_event_kind as kind, Action, Scope};

use crate::auth::preset::{with_route_operation, RouteOperation};
use crate::auth::tokens::count_token_use_once;
use crate::auth::{authenticate, Caller};
use crate::base::orgs::{canonical_org_of, KnownOrg};
use crate::base::run_facts::run_scope;
use crate::base::write_headers::idempotency;
use crate::state::AppState;
use crate::step_up::guard::{
    op_canonical_form, path_params, route_entry, sorted_query, RouteEntry, GUARD_BODY_LIMIT,
};
use crate::step_up::ops::{self, Class, Op, OpInput, OrgOf, ProjectOf};
use crate::step_up::{authorise, GuardCtx, Prepared, Ticket};

/// The middleware, over `table` (the router's route table, handed in where
/// the router is assembled).
///
/// It also scopes the request for API token counting: the guard and the
/// handler may both authenticate a token, and the request counts once.
pub(crate) async fn guard(
    table: &'static [RouteEntry],
    st: AppState,
    req: Request,
    next: Next,
) -> Response {
    count_token_use_once(guard_with(table, st, req, next)).await
}

/// [`guard`] over an explicit table — so a test can prove an unclassified
/// mutating route is refused. The route's operation is set for the whole
/// request ([`with_route_operation`]), reads included.
#[doc(hidden)]
pub async fn guard_with(table: &[RouteEntry], st: AppState, req: Request, next: Next) -> Response {
    let matched = req.extensions().get::<MatchedPath>().map(|m| m.as_str());
    let operation = route_entry(table, req.method(), matched).map(|e| RouteOperation {
        id: e.op.id,
        label: e.op.label,
    });
    with_route_operation(operation, guard_route(table, st, req, next)).await
}

/// [`guard_with`] once the route's operation is set.
async fn guard_route(table: &[RouteEntry], st: AppState, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let matched = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    if matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
        // A read passes, except a GET registered as a crown jewel (the debug
        // shell's WebSocket upgrade, git-bug 606102b). HEAD is served by the
        // GET route, so it is governed the same way.
        let governed = method != Method::OPTIONS
            && matched.as_deref().is_some_and(|m| {
                table.iter().any(|e| {
                    e.method == Method::GET
                        && e.path == m
                        && matches!(e.op.class, Class::CrownJewel(_))
                })
            });
        if !governed {
            return next.run(req).await;
        }
    }
    let Some(entry) = route_entry(table, &method, matched.as_deref()) else {
        tracing::error!(
            method = %method,
            path = matched.as_deref().unwrap_or("<unmatched>"),
            "step-up guard: unclassified mutating route; refusing (ADR-0073)"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "unclassified route: refused by the step-up guard",
        )
            .into_response();
    };
    let op: &'static Op = entry.op;
    let conditional = matches!(op.class, Class::Conditional { .. });
    match op.class {
        Class::Read | Class::Ceremony | Class::Exempt(_) | Class::NotGoverned(_) => {
            return next.run(req).await
        }
        Class::CrownJewel(_) | Class::Conditional { .. } => {}
    }

    let Some(svc) = st.step_up.service().cloned() else {
        // Off. A conditional handler still takes its GuardCtx.
        if conditional {
            let ctx = GuardCtx::off(op);
            let mut req = req;
            req.extensions_mut().insert(ctx.clone());
            let resp = next.run(req).await;
            tripwire(&st, &ctx, None, resp.status()).await;
            return resp;
        }
        return next.run(req).await;
    };

    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, GUARD_BODY_LIMIT).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response(),
    };
    // Authenticate exactly as the handler will: an unauthenticated caller or
    // a cookie mutation without its CSRF token is refused here, the same way.
    let caller = match authenticate(&st, &parts.headers, Action::Write).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let rebuild = |parts, bytes: Bytes| Request::from_parts(parts, Body::from(bytes));
    // A crown jewel asks before its handler authorizes, so a caller the
    // handler will refuse for its role is passed straight through: a Viewer
    // sees "insufficient role", not "step-up required". (A conditional
    // handler authorizes before it asks, so it needs no such skip.)
    if !conditional && !reaches_min_role(&st, &caller, op).await {
        return next.run(rebuild(parts, bytes)).await;
    }

    let pattern = matched.unwrap_or_default();
    let path = parts.uri.path().to_string();
    let raw_query = parts.uri.query().unwrap_or_default().to_string();
    let mut params = path_params(&pattern, &path);
    // A step route names its step by key; the summary a person confirms
    // shows the step's authored id.
    resolve_step_param(&st, &mut params).await;
    let query = sorted_query(&raw_query);
    // Fail closed on a body the guard cannot read: a typed `Json<T>`
    // extractor skips an unknown field without serde_json's recursion limit
    // or number range check, so a junk field (300-deep nesting, `1e400`) the
    // `Value` parser refuses would otherwise run with a blank summary and no
    // Org. A bodyless request (a DELETE) is not affected.
    let json: Option<Value> = if bytes.is_empty() {
        None
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(v) => Some(v),
            Err(e) => return unreadable_body(&e),
        }
    };
    // A crown jewel's body its handler would refuse with 400 (an unknown
    // field, a name or value out of its rules) is refused here, before a
    // passkey is asked for (flow audit 0.14.0 L45). A conditional handler
    // reads its body before it asks, so it needs no such check. A body over
    // the operation's cap is left to `authorise`, which refuses it (413).
    if let (false, Some(check)) = (conditional, entry.body_check) {
        if bytes.len() <= op.max_request_body {
            if let Err(e) = check(&bytes) {
                return e.into_response();
            }
        }
    }
    // The same for a strict query (pre-release review 0.14.0 B-6): a
    // misspelt `cascade` is 400 before the passkey, not after it.
    if let (false, Some(check)) = (conditional, entry.query_check) {
        if let Err(e) = check(&parts.uri) {
            return e.into_response();
        }
    }
    let canonical = op_canonical_form(
        op,
        parts.method.as_str(),
        &path,
        &query,
        &bytes,
        json.as_ref(),
    );
    let digest = svc.digest(&canonical);
    drop(canonical);
    let body_view = json.clone().unwrap_or(Value::Null);
    let param = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let query_param = |name: &str| {
        query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    let body_str = |ptr: &str| {
        body_view
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // The Project of a cloud identity addressed by id, from its stored
    // record. A failed read leaves the Org, which a Project token does not
    // cover: no request is raised for it.
    let identity_project = match (op.project_of, op.org_of) {
        (ProjectOf::CloudIdentity, OrgOf::Path(org)) => {
            cloud_identity_project(&st, param(org), param("id")).await
        }
        _ => None,
    };
    // A failed read names no Org; the handler reads the same list and fails
    // too.
    let known_org = match op.org_of {
        OrgOf::KnownPath(name) => match param(name) {
            Some(typed) => canonical_org_of(st.connections.as_deref(), &typed)
                .await
                .ok(),
            None => None,
        },
        _ => None,
    };
    // The scope the operation's handler authorizes at — what a token's scope
    // must cover before a request is raised for it.
    let requested_scope = match op.org_of {
        OrgOf::Run => match param("id") {
            Some(id) => run_scope(st.db.as_ref(), &scarab_engine::RunId(id)).await,
            None => None,
        },
        OrgOf::Connection => match (param("id"), st.connections.as_ref()) {
            (Some(id), Some(connections)) => connections
                .get_connection(&id)
                .await
                .ok()
                .flatten()
                .and_then(|c| c.org)
                .map(Scope::Org),
            _ => None,
        },
        OrgOf::Path(name) => param(name).map(Scope::Org),
        OrgOf::KnownPath(_) => known_org.clone().map(Scope::Org),
        OrgOf::Query(name) => query_param(name).map(Scope::Org),
        OrgOf::Body(ptr) => body_str(ptr).map(Scope::Org),
        OrgOf::BodyTrimmed(ptr) => body_str(ptr).map(|o| Scope::Org(o.trim().to_string())),
        OrgOf::Resource(ptr) => body_str(ptr)
            .and_then(|r| {
                crate::plugin::endpoint_address::EndpointResource::parse(&st.public_url, &r)
            })
            .map(|r| Scope::Org(r.org().to_string())),
        OrgOf::None => None,
    }
    .and_then(|scope| match scope {
        scope @ Scope::Project { .. } => Some(scope),
        Scope::Org(org) if org.is_empty() => None,
        Scope::Org(org) => Some(
            match match op.project_of {
                ProjectOf::None => None,
                ProjectOf::Path(name) => param(name),
                ProjectOf::Query(name) => query_param(name),
                ProjectOf::Body(ptr) => body_str(ptr),
                ProjectOf::CloudIdentity => identity_project,
            } {
                // Exactly as the handler's `rbac_scope(org, repo)`.
                Some(name) => Scope::Project { org, name },
                None => Scope::Org(org),
            },
        ),
    });
    let org = requested_scope
        .as_ref()
        .map(|s| s.org().to_string())
        .filter(|o| !o.is_empty());
    // An Org is recorded only for a caller who holds a role in it: the Org is
    // resolved from client input before any handler authorization, so a
    // non-member's confirmation (with her own summary text) must not land
    // in another Org's log. Hers is Org-less, so redacted there.
    let org = match org {
        Some(o) if holds_role_in(&st, &caller, &o).await => Some(o),
        _ => None,
    };
    let summary = op.summary(&OpInput {
        method: parts.method.as_str().to_string(),
        path: path.clone(),
        params,
        query,
        body: ops::redact(&body_view, op.redact),
    });
    let prepared = Arc::new(Prepared {
        svc: svc.clone(),
        caller,
        org,
        requested_scope,
        summary: summary.clone(),
        digest,
        method: parts.method.as_str().to_string(),
        path,
        query: raw_query,
        body: bytes.clone(),
        idempotency_key: idempotency::key_header(&parts.headers),
        clock: st.clock.clone(),
        ui_url: st.ui_url().to_string(),
    });
    let ctx = GuardCtx {
        op,
        prepared: Some(prepared.clone()),
        ticket: Arc::new(Mutex::new(Ticket::Unresolved)),
        completed_detail: Arc::default(),
        named: Arc::default(),
    };
    let mut req = rebuild(parts, bytes);
    if let Some(org) = known_org {
        req.extensions_mut().insert(KnownOrg(org));
    }

    if conditional {
        req.extensions_mut().insert(ctx.clone());
        let resp = next.run(req).await;
        tripwire(&st, &ctx, Some(&prepared), resp.status()).await;
        if let Ticket::Authorised(confirmation) = ctx.ticket() {
            completed(&st, &ctx, &prepared, confirmation, resp.status()).await;
        }
        return resp;
    }

    // A crown jewel: confirmed before the handler runs. The handler may
    // read the GuardCtx to link its own event to the confirmation.
    let confirmation = match authorise(op, &prepared, &summary, op.mode()).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    *ctx.ticket.lock().unwrap() = Ticket::Authorised(confirmation.clone());
    req.extensions_mut().insert(ctx.clone());
    let resp = next.run(req).await;
    completed(&st, &ctx, &prepared, confirmation, resp.status()).await;
    resp
}

/// `op.completed`, best-effort, linked to the confirmation that authorised
/// it, with what the handler noted ([`GuardCtx::note_completed`]).
async fn completed(
    st: &AppState,
    ctx: &GuardCtx,
    p: &Prepared,
    confirmation: Option<String>,
    status: StatusCode,
) {
    let now = st.clock.now().await.0;
    let mut ev = p.event(
        kind::OP_COMPLETED,
        ctx.op,
        &ctx.target(&p.summary.target),
        now,
    );
    ev.confirmation_id = confirmation;
    let mut detail = ctx.completed_detail.lock().unwrap().clone();
    detail.insert("status".to_string(), status.as_u16().into());
    ev.detail = Value::Object(detail);
    p.svc.record(ev).await;
}

/// A conditional handler answered 2xx without asking: a bug that would let
/// a loosening through unconfirmed.
async fn tripwire(st: &AppState, ctx: &GuardCtx, p: Option<&Prepared>, status: StatusCode) {
    if !status.is_success() || ctx.ticket() != Ticket::Unresolved {
        return;
    }
    if cfg!(debug_assertions) {
        panic!(
            "step-up guard: conditional route `{}` answered {status} without calling \
             GuardCtx::require or GuardCtx::exempt (ADR-0073 §3)",
            ctx.op.id
        );
    }
    tracing::error!(
        op = ctx.op.id,
        "step-up guard: conditional handler did not consult the guard"
    );
    if let Some(p) = p {
        let now = st.clock.now().await.0;
        let mut ev = p.event(kind::GUARD_NOT_CONSULTED, ctx.op, &p.summary.target, now);
        ev.detail = serde_json::json!({ "status": status.as_u16() });
        p.svc.record(ev).await;
    }
}

/// The 400 for a governed request whose non-empty body is not parseable
/// JSON.
fn unreadable_body(e: &serde_json::Error) -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(serde_json::json!({
            "code": "unreadable_body",
            "message": format!(
                "the request body is not JSON this operation can be confirmed from ({e}); \
                 a step-up-governed request must carry a plain JSON body (nesting at most \
                 128 deep, numbers in range) or none"
            ),
        })),
    )
        .into_response()
}

/// The Project whose Administer writes cloud identity `id` of `org`, as its
/// handler authorizes it
/// ([`CloudIdentity::written_in_project`](scarab_cloud_identity::CloudIdentity::written_in_project)).
/// `None`, the Org, for an identity at another scope, an id the Org has
/// none for, no store, or a failed read.
async fn cloud_identity_project(
    st: &AppState,
    org: Option<String>,
    id: Option<String>,
) -> Option<String> {
    let store = st.cloud_identities.as_deref()?;
    let id = scarab_cloud_identity::CloudIdentityId::parse(&id?).ok()?;
    let identity = store.cloud_identity(&org?, &id).await.ok()??;
    identity.written_in_project().map(str::to_string)
}

/// Does `caller`'s human hold a live role in Org `org` — a binding there
/// (Org- or Project-scoped), or an install-wide role above the blanket
/// `Viewer` every login carries? A store error answers "no": the event is
/// then Org-less, never planted.
async fn holds_role_in(st: &AppState, caller: &Caller, org: &str) -> bool {
    use scarab_identity::Role;
    if caller.principal.roles.iter().any(|r| *r > Role::Viewer) {
        return true;
    }
    match st.rbac.as_ref() {
        Some(rbac) => rbac
            .orgs_of(&caller.principal.subject)
            .await
            .is_ok_and(|orgs| orgs.iter().any(|o| o == org)),
        None => false,
    }
}

/// Does `caller` hold, anywhere, a role at least `op.min_role`? Coarse on
/// purpose: it only decides whether to ask the step-up question before the
/// handler's own (scoped) authorization. A store error answers "yes" —
/// asking is the fail-closed direction.
async fn reaches_min_role(st: &AppState, caller: &Caller, op: &Op) -> bool {
    let Some(min) = op.min_role else {
        return true;
    };
    let global = caller.principal.roles.iter().copied().max();
    let bound = match st.rbac.as_ref() {
        Some(rbac) => match rbac.max_role(&caller.principal.subject).await {
            Ok(r) => r,
            Err(_) => return true,
        },
        None => None,
    };
    let live = global.into_iter().chain(bound).max();
    let effective = match &caller.grant {
        Some(token) => token.effective_role(live),
        None => live,
    };
    effective.is_some_and(|r| r >= min)
}

/// Replace a `step` path parameter that is a key of a step of the `id` run
/// with that step's authored id, as the route's handler resolves it
/// ([`crate::state::step_path::resolve_step`]). A store error leaves the segment.
async fn resolve_step_param(st: &AppState, params: &mut [(String, String)]) {
    let Some(run) = params
        .iter()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.clone())
    else {
        return;
    };
    for (name, value) in params.iter_mut() {
        if name == "step" {
            let run = scarab_engine::RunId(run.clone());
            if let Ok(step) =
                crate::state::step_path::resolve_step(st.db.as_ref(), &run, value.clone()).await
            {
                *value = step.0;
            }
        }
    }
}
