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
//! 2. Reads, ceremonies, tightenings and ungoverned routes reach their
//!    handler as they came: no body is read, nothing is authenticated and
//!    nothing can refuse them here ([`run_unconfirmed`]). One the guard
//!    records ([`Recorded::ByGuard`]) has its caller authenticated first, as
//!    the handler will, and gets its `op.completed` after a 2xx, or an error
//!    the handler says came after the change, best-effort, also when the
//!    client has hung up. A GET registered as a crown jewel
//!    (the debug shell) is not a read.
//! 3. With step-up off (dev-insecure, hand-built test states) everything
//!    passes the same way, and is recorded the same way when the server
//!    keeps a security event log; a handler's [`GuardCtx`] answers "off".
//! 4. Otherwise the body is buffered (within the default body limit), the
//!    caller authenticated exactly as the handler will (401, CSRF), and the
//!    request's canonical form digested under `K_digest`. A non-empty body
//!    that is not JSON the guard can parse is refused 400, so no request
//!    runs on a body whose summary and Org the guard could not read.
//! 5. A caller who holds no role reaching the op's `min_role` anywhere goes
//!    straight to the handler, which refuses it for its role.
//! 6. A crown jewel needs a step-up BEFORE the handler; `op.authorised` is
//!    written before it runs (fail-closed) and `op.completed` after
//!    (best-effort). An operation its store, its handler or the Run's log
//!    records gets `op.completed` only when it failed: the record of the
//!    change is the other one, never two ([`recorded_here`]).
//! 7. A conditional route's handler decides; a 2xx with the question
//!    unanswered is a bug (debug: panic; release: `guard.not_consulted`).
//!    One that needed no step-up is recorded as in 2, unless the handler
//!    said that it changes nothing.
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use scarab_identity::{security_event_kind as kind, Action, Scope, SecurityEvent};
use scarab_secrets::SecretScope;

use crate::api::secrets::{orgs_value_refusal, replaces_org_environment_secret};
use crate::auth::access_log::recorded;
use crate::auth::preset::{authenticated_as_this_request, with_route_operation, RouteOperation};
use crate::auth::roles::holds_role_in;
use crate::auth::tokens::{count_token_use_once, counting_with_this_request};
use crate::auth::{authenticate, Caller};
use crate::base::error::ApiError;
use crate::base::orgs::{canonical_org_of, rbac_scope, KnownOrg};
use crate::base::run_facts::run_scope;
use crate::base::write_headers::idempotency;
use crate::state::AppState;
use crate::step_up::guard::{
    op_canonical_form, path_params, route_entry, sensitive_read, sorted_query, RouteEntry,
    GUARD_BODY_LIMIT,
};
use crate::step_up::ops::{self, Class, Op, OpInput, OrgOf, ProjectOf, Recorded};
use crate::step_up::requests::replay_authority;
use crate::step_up::{append_best_effort, authorise, caller_event, GuardCtx, Prepared, Ticket};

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
    let entry = route_entry(table, req.method(), matched);
    let operation = entry.map(|e| RouteOperation {
        id: e.op.id,
        label: e.op.label,
    });
    let read = entry.filter(|_| st.access_log.is_on()).and_then(|entry| {
        let from = st
            .client_addresses
            .to_record(req.headers(), req.extensions());
        sensitive_read(entry, &req, from)
    });
    // Boxed: a confirmed request runs the router, and so this guard, again
    // inside the first request's, and each level's futures would sit on one
    // stack.
    let work = Box::pin(guard_route(table, st, req, next));
    recorded(read, with_route_operation(operation, work)).await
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
    let pattern = matched.unwrap_or_default();
    let conditional = matches!(op.class, Class::Conditional { .. });
    let governed = op.class.mode().is_some();
    let Some(svc) = st.step_up.service().filter(|_| governed).cloned() else {
        return Box::pin(run_unconfirmed(&st, op, &pattern, req, next)).await;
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
    // handler authorizes before it asks, so it needs no such skip.) It gets
    // a GuardCtx, as every handler of a classified route does: one that
    // reads it must answer its own refusal, not 500.
    if !conditional && !reaches_min_role(&st, &caller, op).await {
        let mut req = rebuild(parts, bytes);
        req.extensions_mut().insert(GuardCtx::off(op));
        return next.run(req).await;
    }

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
    let mut input = OpInput {
        method: parts.method.as_str().to_string(),
        path: path.clone(),
        params,
        query,
        body: json.unwrap_or(Value::Null),
    };
    let RequestedScope {
        scope: requested_scope,
        known_org,
        in_place_of_the_orgs,
    } = requested_scope(&st, op, &input).await;
    if let Some((scope, key)) = in_place_of_the_orgs {
        match may_not_replace_the_orgs(&st, &caller, &scope).await {
            Ok(false) => {}
            Ok(true) => return orgs_value_refusal(&scope, &key).into_response(),
            Err(e) => return e.into_response(),
        }
    }
    let org = event_org(&st, &caller, requested_scope.as_ref()).await;
    input.body = ops::redact(&input.body, op.redact);
    let mut summary = op.summary(&input);
    let before_approval = before_approval_note(&st, &caller, op, &input, requested_scope.as_ref());
    summary.changes.splice(0..0, before_approval.await);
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
        changed_despite_error: Arc::default(),
    };
    let mut req = rebuild(parts, bytes);
    if let Some(org) = known_org {
        req.extensions_mut().insert(KnownOrg(org));
    }

    if conditional {
        req.extensions_mut().insert(ctx.clone());
        let state = st.clone();
        let work = async move {
            let resp = next.run(req).await;
            tripwire(&state, &ctx, Some(&prepared), resp.status()).await;
            completed(&state, &ctx, &prepared, resp.status()).await;
            resp
        };
        // What the handler finds exempt has no `op.authorised`: its one
        // record is written after it. A replay is confirmed, and reads this
        // request's task-locals.
        return if op.recorded == Recorded::ByGuard && replay_authority().is_none() {
            finish(&st, op, work).await
        } else {
            work.await
        };
    }

    // A crown jewel: confirmed before the handler runs. The handler may
    // read the GuardCtx to link its own event to the confirmation.
    let confirmation = match authorise(op, &prepared, &summary, op.mode()).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    *ctx.ticket.lock().unwrap() = Ticket::Authorised(confirmation);
    req.extensions_mut().insert(ctx.clone());
    let resp = next.run(req).await;
    completed(&st, &ctx, &prepared, resp.status()).await;
    resp
}

/// The scope a request names, as its operation's handler authorizes it.
struct RequestedScope {
    scope: Option<Scope>,
    /// The Org of an [`OrgOf::KnownPath`] operation, as the server knows it:
    /// handed to the handler, which acts on the same one.
    known_org: Option<String>,
    /// The repository's secret that the request writes or deletes in place of
    /// the org's own for an Environment: its scope and key.
    in_place_of_the_orgs: Option<(SecretScope, String)>,
}

/// The scope `input` names: what a token's scope must cover before a request
/// is raised for it, and whose log its events land in. `input.body` is the
/// body as sent; an operation whose Org is in a body it does not have names
/// none.
async fn requested_scope(st: &AppState, op: &Op, input: &OpInput) -> RequestedScope {
    let param = |name: &str| input.param(name).map(str::to_string);
    let query_param = |name: &str| input.query_value(name).map(str::to_string);
    let body_str = |ptr: &str| {
        input
            .body
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    // The Project of a cloud identity addressed by id, from its stored
    // record. A failed read leaves the Org, which a Project token does not
    // cover: no request is raised for it.
    let identity_project = match (op.project_of, op.org_of) {
        (ProjectOf::CloudIdentity, OrgOf::Path(org)) => {
            cloud_identity_project(st, param(org), param("id")).await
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
    let scope = match op.org_of {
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
    let mut in_place_of_the_orgs = None;
    let scope = match scope {
        Some(Scope::Project { org, name }) => match replaced_org_secret(st, op, input).await {
            Ok(None) => Some(Scope::Project { org, name }),
            Ok(replaced) => {
                in_place_of_the_orgs = replaced;
                Some(Scope::Org(org))
            }
            // Not known, so taken for the org admin's, which a Project token
            // does not cover.
            Err(_) => Some(Scope::Org(org)),
        },
        scope => scope,
    };
    RequestedScope {
        scope,
        known_org,
        in_place_of_the_orgs,
    }
}

/// The scope and key of a secret write or delete that is the org admin's, as
/// its handler authorizes it: a repository's value in place of the org's own
/// for an Environment.
async fn replaced_org_secret(
    st: &AppState,
    op: &Op,
    input: &OpInput,
) -> Result<Option<(SecretScope, String)>, scarab_secrets::SecretError> {
    let part = |name: &str| {
        if op.id == ops::SECRET_PUT.id {
            input
                .body
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            input.query_value(name).map(str::to_string)
        }
    };
    if ![ops::SECRET_PUT.id, ops::SECRET_DELETE.id].contains(&op.id) {
        return Ok(None);
    }
    let (Some(secrets), Some(org), Some(project), Some(environment), Some(key)) = (
        st.secrets.as_deref(),
        part("org"),
        part("repo"),
        part("environment"),
        part("name"),
    ) else {
        return Ok(None);
    };
    let scope = SecretScope::EnvironmentProject {
        org,
        project,
        environment,
    };
    let replaces = replaces_org_environment_secret(secrets, &scope, &key).await?;
    Ok(replaces.then_some((scope, key)))
}

/// Whether the handler refuses `caller` a value at `scope` that stands in place
/// of the org's, because they administer the repository and not the org. They
/// are told before a passkey is asked for. Somebody who does not administer the
/// repository is not told that the org has the key, and a token of an org admin
/// is held to its own scope by the step-up.
async fn may_not_replace_the_orgs(
    st: &AppState,
    caller: &Caller,
    scope: &SecretScope,
) -> Result<bool, ApiError> {
    let org = Scope::Org(scope.org().to_string());
    let repository = rbac_scope(scope.org(), scope.project());
    Ok(!caller.may_globally(Action::Administer)
        && caller.may(st, Action::Administer, &repository).await?
        && !caller.may(st, Action::Administer, &org).await?
        && !caller.person_may(st, Action::Administer, &org).await?)
}

/// Run a request the guard asks no step-up for: an ungoverned operation, a
/// tightening, or any operation while step-up is off. Its handler
/// authenticates and refuses it as if the guard were not there: a kill or a
/// revoke has no body limit, no parsing and no second lookup in its way.
///
/// One the guard records runs in a task of its own ([`run_recorded`]): a
/// client that hangs up stops neither the change nor its record, and the
/// server's shutdown waits for both.
async fn run_unconfirmed(
    st: &AppState,
    op: &'static Op,
    pattern: &str,
    mut req: Request,
    next: Next,
) -> Response {
    let ctx = GuardCtx::off(op);
    req.extensions_mut().insert(ctx.clone());
    if op.recorded == Recorded::ByGuard && st.security_events.is_some() {
        finish(
            st,
            op,
            Box::pin(run_recorded(
                st.clone(),
                pattern.to_string(),
                ctx,
                req,
                next,
            )),
        )
        .await
    } else {
        let resp = next.run(req).await;
        tripwire(st, &ctx, None, resp.status()).await;
        resp
    }
}

/// Run `work`, a handler and the record of what it did, to its end in a task
/// of its own, whether the client waits or not. The task authenticates as
/// this request does and counts its token as this request does. It does not
/// have the step-up request a replay is for: a replay is not run through this.
async fn finish(
    st: &AppState,
    op: &'static Op,
    work: impl std::future::Future<Output = Response> + Send + 'static,
) -> Response {
    let work = authenticated_as_this_request(counting_with_this_request(work));
    match st.request_tasks.finish(op.id, work).await {
        Ok(resp) => resp,
        Err(e) => e.into_response(),
    }
}

/// Run a request nobody confirms and append what it did, best-effort.
///
/// The caller is authenticated first, exactly as the handler will: a
/// request without one is refused before its body is read or anything it
/// names is looked up.
async fn run_recorded(
    st: AppState,
    pattern: String,
    ctx: GuardCtx,
    req: Request,
    next: Next,
) -> Response {
    let op = ctx.op;
    let (parts, body) = req.into_parts();
    let caller = match authenticate(&st, &parts.headers, Action::Write).await {
        Ok(c) => c,
        Err(e) => return e.into_response(),
    };
    let (body, json) = if op.class.mode().is_some() {
        // Step-up is off. What the operation names may be in its body, which
        // the handler's extractor holds to the same limit.
        let Ok(bytes) = axum::body::to_bytes(body, GUARD_BODY_LIMIT).await else {
            return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
        };
        let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (Body::from(bytes), json)
    } else {
        (body, Value::Null)
    };
    let path = parts.uri.path().to_string();
    let mut params = path_params(&pattern, &path);
    resolve_step_param(&st, &mut params).await;
    let mut input = OpInput {
        method: parts.method.as_str().to_string(),
        path,
        params,
        query: sorted_query(parts.uri.query().unwrap_or_default()),
        body: json,
    };
    // Read before the handler runs: what names the Org, and the caller's own
    // role in it, may be gone after.
    let scope = requested_scope(&st, op, &input).await.scope;
    let org = event_org(&st, &caller, scope.as_ref()).await;
    let resp = next.run(Request::from_parts(parts, body)).await;
    tripwire(&st, &ctx, None, resp.status()).await;
    let Some(log) = st
        .security_events
        .as_deref()
        .filter(|_| recorded_here(&ctx, resp.status()))
    else {
        return resp;
    };
    input.body = ops::redact(&input.body, op.redact);
    let target = ctx.target(&op.summary(&input).target);
    let now = st.clock.now().await.0;
    let ev = caller_event(&caller, kind::OP_COMPLETED, op, org, &target, now);
    append_best_effort(log, &with_status(&ctx, ev, resp.status())).await;
    resp
}

/// The Org whose log an event about `scope` lands in: only one the caller
/// holds a role in. The Org is read from client input before any handler
/// authorization, so a non-member's request (with her own summary text) must
/// not land in another Org's log. Hers is Org-less, so redacted there.
async fn event_org(st: &AppState, caller: &Caller, scope: Option<&Scope>) -> Option<String> {
    let org = scope?.org();
    let member = !org.is_empty() && holds_role_in(st, &caller.principal, org).await;
    member.then(|| org.to_string())
}

/// Did the handler do what was asked: a 2xx, or the debug shell's upgrade.
fn done(status: StatusCode) -> bool {
    status.is_success() || status == StatusCode::SWITCHING_PROTOCOLS
}

/// Does the guard write `op.completed` for an operation answered `status`?
///
/// - One it records: when it was done and changed something, when its handler
///   says that it changed something and answers an error for what came after
///   ([`GuardCtx::changed_despite_error`]), and, however it ended, when it was
///   confirmed.
/// - One recorded elsewhere: only when it was confirmed and either failed, or
///   its handler noted what that record does not say
///   ([`GuardCtx::note_completed`]).
fn recorded_here(ctx: &GuardCtx, status: StatusCode) -> bool {
    let ticket = ctx.ticket();
    let confirmed = matches!(ticket, Ticket::Authorised(_));
    if ctx.op.recorded == Recorded::ByGuard {
        return confirmed
            || ctx.changed_despite_error.load(Ordering::Relaxed)
            || (done(status) && !matches!(ticket, Ticket::Unchanged(_)));
    }
    confirmed && (!done(status) || !ctx.completed_detail.lock().unwrap().is_empty())
}

/// `ev` with what the handler noted ([`GuardCtx::note_completed`]) and the
/// status it answered.
fn with_status(ctx: &GuardCtx, mut ev: SecurityEvent, status: StatusCode) -> SecurityEvent {
    let mut detail = ctx.completed_detail.lock().unwrap().clone();
    detail.insert("status".to_string(), status.as_u16().into());
    ev.detail = Value::Object(detail);
    ev
}

/// `op.completed` for a request the guard prepared ([`recorded_here`]),
/// best-effort, linked to the confirmation that authorised it, if any.
async fn completed(st: &AppState, ctx: &GuardCtx, p: &Prepared, status: StatusCode) {
    if !recorded_here(ctx, status) {
        return;
    }
    let now = st.clock.now().await.0;
    let mut ev = p.event(
        kind::OP_COMPLETED,
        ctx.op,
        &ctx.target(&p.summary.target),
        now,
    );
    ev.confirmation_id = ctx.confirmation_id();
    p.svc.record(with_status(ctx, ev, status)).await;
}

/// If a conditional handler answered 2xx without asking: a bug that would let
/// a loosening through unconfirmed.
async fn tripwire(st: &AppState, ctx: &GuardCtx, p: Option<&Prepared>, status: StatusCode) {
    let conditional = matches!(ctx.op.class, Class::Conditional { .. });
    if !conditional || !status.is_success() || ctx.ticket() != Ticket::Unresolved {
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

/// The summary's first line for a change of a cloud identity usable before
/// approval (ADR 0107), which the request does not say: a target added to it
/// is one more account that Runs nobody approved reach. `None` for any other
/// identity or operation, and for a caller without Administer where the
/// identity is written, whom the handler tells nothing about it either.
async fn before_approval_note(
    st: &AppState,
    caller: &Caller,
    op: &Op,
    input: &OpInput,
    scope: Option<&Scope>,
) -> Option<String> {
    if op.id != ops::CLOUD_IDENTITY_UPDATE.id {
        return None;
    }
    let param = |name: &str| input.param(name).map(str::to_string);
    let identity = stored_cloud_identity(st, param("org"), param("id")).await?;
    let (_, environment) = identity.scope.environment()?;
    let told = identity.usable_before_approval
        && caller
            .may(st, Action::Administer, scope?)
            .await
            .is_ok_and(|may| may);
    told.then(|| ops::before_approval_line(identity.scope.project(), environment, &input.body))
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
    let identity = stored_cloud_identity(st, org, id).await?;
    identity.written_in_project().map(str::to_string)
}

/// Cloud identity `id` of `org`; `None` for an id the Org has none for, no
/// store, or a failed read.
async fn stored_cloud_identity(
    st: &AppState,
    org: Option<String>,
    id: Option<String>,
) -> Option<scarab_cloud_identity::CloudIdentity> {
    let store = st.cloud_identities.as_deref()?;
    let id = scarab_cloud_identity::CloudIdentityId::parse(&id?).ok()?;
    store.cloud_identity(&org?, &id).await.ok()?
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
