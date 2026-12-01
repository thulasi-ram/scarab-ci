//! The step-up guard (ADR-0073 §3, and "The guard" in its Implementation
//! notes): one middleware on every route of the main router, deciding from
//! the route's registered [`Op`].
//!
//! 1. A mutating request on a (method, path) the table does not know is
//!    refused 500 — fail-closed at runtime, whatever the tests missed.
//! 0. Every request runs with its route's ApiOperation set
//!    ([`route_operation`], ADR-0086 §5), reads included, so `authenticate`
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

use super::ops::{self, Class, Op, OpInput, OrgOf, ProjectOf};
use super::{GuardCtx, Prepared, Ticket};
use crate::base::run_facts::run_scope;
use crate::{authenticate, AppState, Caller};

/// One registered (method, path) and how it is governed: the guard's lookup
/// record. `crate::serve::routes` fills the table, one entry per route it registers.
#[derive(Debug, Clone)]
pub struct RouteEntry {
    pub method: Method,
    /// The axum path pattern (`/v1/orgs/{org}/bindings`) — what
    /// `MatchedPath` reports for a request.
    pub path: &'static str,
    pub op: &'static Op,
}

/// The body limit the guard buffers within: axum's default
/// `DefaultBodyLimit` (2 MiB), which the handlers' extractors apply too.
pub const GUARD_BODY_LIMIT: usize = 2 * 1024 * 1024;

tokio::task_local! {
    /// The ApiOperation of the route the current request matched (ADR-0086
    /// §5), set by [`guard_with`] around the whole request: what
    /// `authenticate` checks a token's operation list against. `None` when
    /// the request matched no route of the table.
    static ROUTE_OPERATION: Option<&'static Op>;
}

/// The ApiOperation of the route the current request matched. `None` when
/// it matched none, or outside a request the guard runs (a token that
/// carries an operation list is then refused).
pub(crate) fn route_operation() -> Option<&'static Op> {
    ROUTE_OPERATION.try_with(|op| *op).ok().flatten()
}

/// The table entry for `method` (HEAD as the GET that serves it) on the
/// matched path `matched`.
pub(crate) fn route_entry<'t>(
    table: &'t [RouteEntry],
    method: &Method,
    matched: Option<&str>,
) -> Option<&'t RouteEntry> {
    let matched = matched?;
    let head = *method == Method::HEAD;
    table.iter().find(|e| {
        e.path == matched
            && (if head {
                e.method == Method::GET
            } else {
                e.method == *method
            })
    })
}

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
    crate::count_token_use_once(guard_with(table, st, req, next)).await
}

/// [`guard`] over an explicit table — so a test can prove an unclassified
/// mutating route is refused. The route's operation is set for the whole
/// request ([`route_operation`]), reads included.
#[doc(hidden)]
pub async fn guard_with(table: &[RouteEntry], st: AppState, req: Request, next: Next) -> Response {
    let matched = req.extensions().get::<MatchedPath>().map(|m| m.as_str());
    let operation = route_entry(table, req.method(), matched).map(|e| e.op);
    ROUTE_OPERATION
        .scope(operation, guard_route(table, st, req, next))
        .await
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
        OrgOf::Query(name) => query_param(name).map(Scope::Org),
        OrgOf::Body(ptr) => body_str(ptr).map(Scope::Org),
        OrgOf::Resource(ptr) => body_str(ptr)
            .and_then(|r| crate::base::endpoint_address::parse_resource(&st.public_url, &r))
            .map(|(org, _, _)| Scope::Org(org)),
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
    });
    let ctx = GuardCtx {
        op,
        prepared: Some(prepared.clone()),
        ticket: Arc::new(Mutex::new(Ticket::Unresolved)),
        completed_detail: Arc::default(),
    };
    let mut req = rebuild(parts, bytes);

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
    let confirmation = match super::authorise(&st, op, &prepared, &summary).await {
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
    let mut ev = p.event(kind::OP_COMPLETED, ctx.op, &p.summary.target, now);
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
/// ([`crate::base::step_path::resolve_step`]). A store error leaves the segment.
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
            if let Ok(step) = crate::base::step_path::resolve_step(st, &run, value.clone()).await {
                *value = step.0;
            }
        }
    }
}

/// The path parameters of `path` under axum pattern `pattern`, decoded.
fn path_params(pattern: &str, path: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut segs = path.trim_start_matches('/').split('/');
    for p in pattern.trim_start_matches('/').split('/') {
        if let Some(name) = p.strip_prefix("{*").and_then(|n| n.strip_suffix('}')) {
            let rest: Vec<&str> = segs.by_ref().collect();
            out.push((name.to_string(), percent_decode(&rest.join("/"), false)));
            break;
        }
        let seg = segs.next().unwrap_or_default();
        if let Some(name) = p.strip_prefix('{').and_then(|n| n.strip_suffix('}')) {
            out.push((name.to_string(), percent_decode(seg, false)));
        }
    }
    out
}

/// The query's pairs, decoded and sorted (so the order a client wrote them
/// in does not change the digest).
fn sorted_query(raw: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = raw
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k, true), percent_decode(v, true))
        })
        .collect();
    pairs.sort();
    pairs
}

/// Percent-decoding: a `%` followed by exactly two hex digits is a byte;
/// any other `%` is kept literally. `plus_is_space` is the query's
/// `application/x-www-form-urlencoded` rule; a path segment (RFC 3986, as
/// axum's `Path` decodes it) keeps its `+`.
fn percent_decode(s: &str, plus_is_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' if plus_is_space => out.push(b' '),
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                i += 3;
                continue;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// [`canonical_form`] for `op`: with [`Op::digest_without_redacted`], the
/// body's [`Op::redact`] fields are replaced by [`ops::HIDDEN`] first, so
/// what they hold is never digested.
pub(crate) fn op_canonical_form(
    op: &Op,
    method: &str,
    path: &str,
    query: &[(String, String)],
    raw_body: &[u8],
    json: Option<&Value>,
) -> Vec<u8> {
    match json {
        Some(v) if op.digest_without_redacted => {
            let blanked = ops::redact(v, op.redact);
            canonical_form(method, path, query, raw_body, Some(&blanked))
        }
        _ => canonical_form(method, path, query, raw_body, json),
    }
}

/// The canonical form an action digest is computed over: method, concrete
/// path, sorted decoded query, and the body — canonical JSON (keys sorted,
/// compact) when it is JSON, the raw bytes otherwise. Length-prefixed, so no
/// field can bleed into the next.
pub(crate) fn canonical_form(
    method: &str,
    path: &str,
    query: &[(String, String)],
    raw_body: &[u8],
    json: Option<&Value>,
) -> Vec<u8> {
    let mut out = b"scarab-step-up-canonical/v1\n".to_vec();
    let mut field = |tag: &str, bytes: &[u8]| {
        out.extend_from_slice(tag.as_bytes());
        out.extend_from_slice(format!(":{}:", bytes.len()).as_bytes());
        out.extend_from_slice(bytes);
        out.push(b'\n');
    };
    field("method", method.as_bytes());
    field("path", path.as_bytes());
    for (k, v) in query {
        field("qk", k.as_bytes());
        field("qv", v.as_bytes());
    }
    match json {
        Some(v) => field("json", canonical_json(v).as_bytes()),
        None => field("raw", raw_body),
    }
    out
}

/// JSON with every object's keys sorted, compact.
fn canonical_json(v: &Value) -> String {
    fn sort(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                let mut out = serde_json::Map::new();
                for k in keys {
                    out.insert(k.clone(), sort(&m[k]));
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(sort).collect()),
            other => other.clone(),
        }
    }
    sort(v).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn params_follow_the_pattern_including_a_wildcard() {
        assert_eq!(
            path_params(
                "/v1/orgs/{org}/plugins/{name}",
                "/v1/orgs/acme/plugins/argo%20cd"
            ),
            vec![
                ("org".to_string(), "acme".to_string()),
                ("name".to_string(), "argo cd".to_string())
            ]
        );
        assert_eq!(
            path_params(
                "/v1/runs/{id}/artifacts/{*name}",
                "/v1/runs/r1/artifacts/a/b.txt"
            ),
            vec![
                ("id".to_string(), "r1".to_string()),
                ("name".to_string(), "a/b.txt".to_string())
            ]
        );
    }

    #[test]
    fn the_canonical_form_ignores_key_and_query_order_but_nothing_else() {
        let a = json!({"b": 1, "a": {"y": 2, "x": 3}});
        let b = json!({"a": {"x": 3, "y": 2}, "b": 1});
        let q1 = sorted_query("org=acme&name=X");
        let q2 = sorted_query("name=X&org=acme");
        assert_eq!(
            canonical_form("POST", "/p", &q1, b"", Some(&a)),
            canonical_form("POST", "/p", &q2, b"", Some(&b))
        );
        let c = json!({"a": {"x": 3, "y": 2}, "b": 2});
        assert_ne!(
            canonical_form("POST", "/p", &q1, b"", Some(&a)),
            canonical_form("POST", "/p", &q1, b"", Some(&c))
        );
        assert_ne!(
            canonical_form("POST", "/p", &q1, b"", Some(&a)),
            canonical_form("PUT", "/p", &q1, b"", Some(&a))
        );
    }

    /// A leak check's digest covers the org and the operation, never the
    /// pasted text: two different texts give the same canonical form (and
    /// so the same digest), and the text is not in it. Another org is
    /// another digest, and an operation without the flag still digests its
    /// redacted fields.
    #[test]
    fn a_leak_checks_text_is_never_digested() {
        let form = |op: &Op, path: &str, body: &Value| {
            let raw = body.to_string();
            op_canonical_form(op, "POST", path, &[], raw.as_bytes(), Some(body))
        };
        let path = "/v1/orgs/acme/secrets/match";
        let a = form(&ops::SECRET_MATCH, path, &json!({"text": "PASTE-CANARY-1"}));
        let b = form(
            &ops::SECRET_MATCH,
            path,
            &json!({"text": "PASTE-CANARY-2 another paste"}),
        );
        assert_eq!(a, b);
        for bytes in [&a, &b] {
            assert!(
                !String::from_utf8_lossy(bytes).contains("PASTE-CANARY"),
                "{}",
                String::from_utf8_lossy(bytes)
            );
        }
        let other_org = form(
            &ops::SECRET_MATCH,
            "/v1/orgs/globex/secrets/match",
            &json!({"text": "PASTE-CANARY-1"}),
        );
        assert_ne!(a, other_org);

        let put = |value: &str| {
            form(
                &ops::SECRET_PUT,
                "/v1/secrets",
                &json!({"org": "acme", "name": "K", "value": value}),
            )
        };
        assert_ne!(put("VALUE-CANARY-1"), put("VALUE-CANARY-2"));
    }

    #[test]
    fn percent_decoding_keeps_a_bad_escape_literally() {
        assert_eq!(percent_decode("a%2Fb+c", true), "a/b c");
        assert_eq!(percent_decode("100%", true), "100%");
        assert_eq!(percent_decode("%zz", true), "%zz");
        assert_eq!(percent_decode("%+1", true), "% 1");
    }

    #[test]
    fn a_signed_escape_is_not_a_byte() {
        // `u8::from_str_radix` accepts a leading `+`: `%+1` must not decode
        // to 0x01, or two different queries share one digest.
        assert_ne!(sorted_query("a=%+1"), sorted_query("a=%01"));
    }

    #[test]
    fn a_path_parameter_keeps_its_plus() {
        assert_eq!(
            path_params(
                "/v1/orgs/{org}/plugins/{name}",
                "/v1/orgs/acme/plugins/argo+cd"
            ),
            vec![
                ("org".to_string(), "acme".to_string()),
                ("name".to_string(), "argo+cd".to_string())
            ]
        );
    }
}
