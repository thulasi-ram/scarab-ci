//! StepUpConfirmationRequest (ADR-0073 §6): what a machine — an API token,
//! or a session presented as `Bearer` (a CLI) — gets instead of a step-up it
//! can never give.
//!
//! **Raise.** A crown jewel called by such a caller is parked as a request
//! for the human it acts for (the token's owner, the session's principal):
//! the body sealed under the KEK with the AAD bound to the request id, the
//! action digest, a redacted summary, a 5-minute expiry. The 403 carries a
//! one-time `confirmation_url`. At most
//! [`MAX_PENDING_STEP_UP_REQUESTS`](scarab_identity::MAX_PENDING_STEP_UP_REQUESTS) may wait
//! per requester and
//! [`MAX_PENDING_STEP_UP_REQUESTS_PER_HUMAN`](scarab_identity::MAX_PENDING_STEP_UP_REQUESTS_PER_HUMAN) per
//! human, counted atomically with the insert (then 429); a body bigger than
//! the operation's [`Op::max_request_body`] raises none (413). A
//! PluginPrincipal never raises one, nor does a requester that could never
//! execute the operation ([`requestable`]).
//!
//! **Confirm.** Only that human, in their own browser, with their own
//! passkey: `GET /v1/step-up/requests/{id}` shows what would run (anyone
//! else gets 404 — another admin learns nothing), `…/options` mints a
//! challenge committed to the request's digest, and `…/confirm` verifies the
//! assertion, moves the request pending → executing exactly once
//! (compare-and-swap; 409 if it already ran, 410 once expired), and
//! **replays** it.
//!
//! **Replay.** The stored method, path, query, body and Idempotency key run
//! through the real router — so the real handler's validation and authorization decide —
//! inside the [`REPLAY`] task-local and auth's replayed credential
//! ([`replaying`]), which nothing on the network can set. Under them,
//! `authenticate` ignores headers and rebuilds the requester as it
//! is NOW (the token by id, still live; the Bearer session, still valid),
//! narrowed to the human's live authority, and `require` is satisfied only by
//! the confirmed operation with the confirmed digest — a request runs once,
//! exactly as raised, never wider. The response is handed to the human and
//! never stored (a minted token's plaintext shows once); the sealed body is
//! cleared when the request settles.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use serde::{Deserialize, Serialize};

use scarab_identity::{
    security_event_kind as kind, StepUpConfirmationRequest, StepUpConfirmationRequestRaiseOutcome,
    StepUpConfirmationRequestState, StepUpConfirmationRequester, STEP_UP_REQUEST_TTL_MS,
};

use super::{random_id, Op, OpSummary, OrgOf, Prepared, StepUpMachineUse, StepUpRefusal};
use crate::auth::preset::{replaying, ReplayCredential};
use crate::auth::{AuthVia, Caller};
use crate::base::error::ApiError;
use crate::base::write_headers::idempotency::{sent_key, HEADER_NAME};

/// The most of a replayed response handed back to the human.
const MAX_RESULT_BODY: usize = 1024 * 1024;

const MSG_REQUEST: &str = "This needs a step-up confirmation by a human with a passkey. A \
     confirmation request was raised: open `confirmation_url` in a browser signed in as the \
     human this credential acts for, and confirm it with a passkey within 5 minutes. It then \
     runs once, exactly as sent.";

/// The authority a replay runs under: one confirmed request.
#[derive(Debug, Clone)]
pub(crate) struct ReplayAuthority {
    pub(crate) request_id: String,
    /// The `request`-kind StepUpConfirmation the human made.
    pub(crate) confirmation_id: String,
    /// The one operation it may satisfy …
    pub(crate) op_id: String,
    /// … with exactly this digest …
    pub(crate) digest: Vec<u8>,
    /// … changing no more than the human was shown (a conditional handler
    /// re-judges its loosenings at replay; any it did not confirm refuse).
    pub(crate) changes: Vec<String>,
}

tokio::task_local! {
    /// Set by [`replay`], which the confirm endpoint
    /// (`api::step_up::requests::confirm_request`) calls — and nowhere else. No
    /// header, body or route can set it.
    static REPLAY: Arc<ReplayAuthority>;
}

/// The request being replayed on this task, if any.
pub(crate) fn replay_authority() -> Option<Arc<ReplayAuthority>> {
    REPLAY.try_with(Arc::clone).ok()
}

/// The requester a machine caller raises a request as: an API token by id,
/// a Bearer session by its hash. `None` for anyone else (a browser, or the
/// dev-insecure synthetic caller), who never raises one.
pub(crate) fn requester_of(caller: &Caller) -> Option<StepUpConfirmationRequester> {
    if let Some(token) = &caller.grant {
        return Some(StepUpConfirmationRequester::ApiToken {
            id: token.id.clone(),
        });
    }
    match (&caller.via, &caller.session) {
        (Some(AuthVia::Bearer), Some(s)) => Some(StepUpConfirmationRequester::BearerSession {
            session_hash: s.id_hash.clone(),
        }),
        _ => None,
    }
}

/// Why a machine caller may not raise a StepUpConfirmationRequest for an
/// operation: it could never execute it, so the request would only ever end
/// `failed` — and would hand a compromised machine a plausible prompt to
/// send its human.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unrequestable {
    /// Only a human in a browser can perform it ([`StepUpMachineUse::BrowserOnly`]).
    BrowserOnly,
    /// An API token can never perform it ([`StepUpMachineUse::NotByToken`]).
    NotByToken,
    /// The token is in the hands of an app, an agent or a service account
    /// (ADR-0110 §5), which never sends a person something to confirm.
    NotByApp,
    /// It acts on a scope (an Org, or an Org-level write for a Project
    /// token) the API token's scope does not reach.
    OutsideTokenScope,
}

impl Unrequestable {
    /// The `code` of the 403 and the `reason` of the `step_up.refused` event.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::BrowserOnly => "browser_session_required",
            Self::NotByToken => "not_by_api_token",
            Self::NotByApp => "not_by_app",
            Self::OutsideTokenScope => "outside_token_scope",
        }
    }

    pub(crate) fn message(self, op: &Op) -> String {
        let what = op.label;
        match self {
            Self::BrowserOnly => format!(
                "{what} can only be done by a human in a signed-in browser — never with an API \
                 token or a session presented as Bearer — so no confirmation request was raised"
            ),
            Self::NotByToken => format!(
                "{what} can never be done with an API token, so no confirmation request was raised"
            ),
            Self::NotByApp => format!(
                "{what} needs a person to confirm it with a passkey, and a token of an agent or \
                 a service account never asks anyone to; do it from a signed-in browser"
            ),
            Self::OutsideTokenScope => format!(
                "{what} acts outside this API token's scope, so it could never run with it and \
                 no confirmation request was raised"
            ),
        }
    }
}

/// May `p`'s machine caller raise a request for `op` — could it ever execute
/// it once confirmed? Checked BEFORE a request is raised. The handler stays
/// the authority on what runs; this only refuses what it is certain to
/// refuse.
pub(crate) fn requestable(op: &Op, p: &Prepared) -> Result<(), Unrequestable> {
    if op.machine == StepUpMachineUse::BrowserOnly {
        return Err(Unrequestable::BrowserOnly);
    }
    if let Some(token) = &p.caller.grant {
        if !token.kind.used_by_its_owner() {
            return Err(Unrequestable::NotByApp);
        }
        if op.machine == StepUpMachineUse::NotByToken {
            return Err(Unrequestable::NotByToken);
        }
        // An Org-bound operation on a scope the token does not cover (a
        // Project token asking for an Org-level write, another Org, or
        // naming none at all) is refused by its handler for the token's
        // scope, whoever confirms it.
        if op.org_of != OrgOf::None
            && !p
                .requested_scope
                .as_ref()
                .is_some_and(|scope| token.covers(scope))
        {
            return Err(Unrequestable::OutsideTokenScope);
        }
    }
    Ok(())
}

/// What a StepUpConfirmationRequest keeps as its `summary`: what would run
/// (redacted) and who asked. Written once, when the request is raised; read
/// by the confirm page and by the confirm endpoint.
///
/// Each field reads on its own: a stored key that is missing or not the
/// expected type leaves only that field empty.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StepUpConfirmationRequestContext {
    #[serde(flatten)]
    pub(crate) summary: OpSummary,
    /// Who asked: `API token “ci-bot” (<id>)` or `a CLI session (Bearer)`.
    #[serde(default, deserialize_with = "super::ops::stored_string")]
    pub(crate) requester: String,
}

impl StepUpConfirmationRequestContext {
    /// The JSON a request row stores.
    fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).expect("a request context serializes")
    }

    /// The context `r` was raised with. `None` if its `summary` does not
    /// read as one.
    pub(crate) fn of(r: &StepUpConfirmationRequest) -> Option<Self> {
        match serde_json::from_value(r.summary.clone()) {
            Ok(context) => Some(context),
            Err(e) => {
                tracing::warn!(request = %r.id, error = %e, "a request's stored summary does not read");
                None
            }
        }
    }
}

fn requester_label(caller: &Caller) -> String {
    match &caller.grant {
        Some(t) => format!("API token \u{201c}{}\u{201d} ({})", t.name, t.id),
        None => "a CLI session (Bearer)".to_string(),
    }
}

/// Raise a StepUpConfirmationRequest for `p`'s caller and answer the 403
/// that carries its link (or 429 when the requester has too many waiting).
pub(crate) async fn raise<T>(
    op: &'static Op,
    p: &Prepared,
    summary: &OpSummary,
    requester: StepUpConfirmationRequester,
    mut refusal: StepUpRefusal,
) -> Result<T, ApiError> {
    let svc = &p.svc;
    let caller = &p.caller;
    let human = caller.principal.subject.clone();
    let now = p.clock.now().await.0;
    // Refused now, where the sender reads it, and not after a human confirmed.
    let idempotency_key = if op.takes_idempotency_key {
        sent_key(&p.idempotency_key)?.map(str::to_string)
    } else {
        None
    };

    // The sealed body is parked until the request settles or is reaped:
    // bounded per operation, well under the guard's limit.
    if p.body.len() > op.max_request_body {
        let mut ev = p.refused_event(
            op,
            &summary.target,
            refusal.mode,
            "request body too large",
            now,
        );
        ev.detail["bytes"] = p.body.len().into();
        ev.detail["limit"] = op.max_request_body.into();
        svc.record_refusal(ev).await;
        return Err(super::ceremony_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request_body_too_large",
            format!(
                "the body ({} bytes) is larger than a confirmation request for {} may carry ({} \
                 bytes), so none was raised; do it from a signed-in browser instead",
                p.body.len(),
                op.label,
                op.max_request_body
            ),
        ));
    }

    let id = random_id();
    let session_id = match &requester {
        StepUpConfirmationRequester::BearerSession { .. } => {
            caller.session.as_ref().map(|s| s.id.0.clone())
        }
        StepUpConfirmationRequester::ApiToken { .. } => None,
    };
    let label = requester_label(caller);
    let session_role_cap = match &requester {
        StepUpConfirmationRequester::BearerSession { .. } => {
            caller.principal.roles.iter().copied().max()
        }
        StepUpConfirmationRequester::ApiToken { .. } => None,
    };
    let expires_at = now + STEP_UP_REQUEST_TTL_MS;
    let row = StepUpConfirmationRequest {
        id: id.clone(),
        org: p.org.clone(),
        op: op.id.to_string(),
        method: p.method.clone(),
        path: p.path.clone(),
        query: p.query.clone(),
        sealed: None,
        action_digest: p.digest.to_vec(),
        summary: StepUpConfirmationRequestContext {
            summary: summary.clone(),
            requester: label.clone(),
        }
        .to_value(),
        for_human: human.clone(),
        requester: requester.clone(),
        session_role_cap,
        created_at: now,
        expires_at,
        state: StepUpConfirmationRequestState::Pending,
        confirmed_by: None,
        confirmed_at: None,
        confirmation_id: None,
        executed_at: None,
        result_status: None,
        result_summary: None,
    };
    // The caps are counted atomically with the insert: per credential, and
    // per human across every credential acting for them.
    let full = match svc
        .raise_request(row, &p.body, session_id, idempotency_key, now)
        .await?
    {
        StepUpConfirmationRequestRaiseOutcome::Raised => None,
        StepUpConfirmationRequestRaiseOutcome::RequesterFull { pending } => Some((
            pending,
            "too many pending confirmation requests",
            format!(
                "{pending} step-up confirmation requests from this credential are already \
                 waiting for {human}; confirm them, or let them expire (5 minutes), first"
            ),
        )),
        StepUpConfirmationRequestRaiseOutcome::HumanFull { pending } => Some((
            pending,
            "too many pending confirmation requests for this human",
            format!(
                "{pending} step-up confirmation requests are already waiting for {human}; \
                 confirm them, or let them expire (5 minutes), first"
            ),
        )),
    };
    if let Some((pending, reason, message)) = full {
        let mut ev = p.refused_event(op, &summary.target, refusal.mode, reason, now);
        ev.detail["pending"] = pending.into();
        svc.record_refusal(ev).await;
        return Err(ApiError::TooManyRequests(message));
    }

    let mut ev = p.event(kind::REQUEST_RAISED, op, &summary.target, now);
    ev.request_id = Some(id.clone());
    ev.detail = serde_json::json!({
        "requested_via": requester.via(),
        "requested_by": label,
        "expires_at": expires_at,
        "summary": summary,
    });
    svc.record(ev).await;

    refusal.message = MSG_REQUEST.to_string();
    refusal.confirmation_url = Some(format!("{}/security/confirm/{id}", p.ui_url));
    refusal.request_id = Some(id.clone());
    refusal.expires_at = Some(expires_at);
    super::refuse_with(op, p, refusal, "confirmation request raised", Some(id)).await
}

// ---------------------------------------------------------------------------
// The confirm endpoints
// ---------------------------------------------------------------------------

/// Builds the router a confirmed request is replayed through. The main
/// router carries it as an extension ([`crate::serve::router::router`]), so a confirmation
/// replays through the router that served it.
#[derive(Clone)]
pub struct ReplayRouter(Arc<dyn Fn() -> axum::Router + Send + Sync>);

impl ReplayRouter {
    /// A router `build` makes, with the state it serves already bound.
    pub fn new(build: impl Fn() -> axum::Router + Send + Sync + 'static) -> Self {
        Self(Arc::new(build))
    }
}

/// Run the stored request through the real router, under [`REPLAY`] and
/// the replayed credential ([`replaying`]).
pub(crate) async fn replay(
    ReplayRouter(router): ReplayRouter,
    authority: ReplayAuthority,
    credential: ReplayCredential,
    r: &StepUpConfirmationRequest,
    body: Vec<u8>,
    idempotency_key: Option<String>,
) -> (StatusCode, Bytes) {
    use tower::ServiceExt;
    let uri = if r.query.is_empty() {
        r.path.clone()
    } else {
        format!("{}?{}", r.path, r.query)
    };
    let mut builder = Request::builder().method(r.method.as_str()).uri(uri);
    if !body.is_empty() {
        builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
    }
    if let Some(key) = idempotency_key {
        builder = builder.header(HEADER_NAME, key);
    }
    let req = match builder.body(Body::from(body)) {
        Ok(req) => req,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Bytes::from(format!("the stored request is malformed: {e}")),
            )
        }
    };
    let router = router();
    let routed = REPLAY.scope(Arc::new(authority), router.oneshot(req));
    let resp = match replaying(credential, routed).await {
        Ok(resp) => resp,
        Err(never) => match never {},
    };
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), MAX_RESULT_BODY)
        .await
        .unwrap_or_default();
    (status, bytes)
}
