//! The StepUpConfirmationRequest endpoints (ADR-0073 §6): what its human
//! sees, the challenge, and the confirmation that replays it once
//! ([`crate::step_up::requests`] raises a request and runs its replay).
//!
//! - `GET  /v1/step-up/requests/{id}` — what would run; 404 to anyone but
//!   its human.
//! - `POST /v1/step-up/requests/{id}/options` — a challenge committed to the
//!   request's digest.
//! - `POST /v1/step-up/requests/{id}/confirm` — verify, move it pending →
//!   executing once, and replay it.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::Serialize;
use utoipa::ToSchema;

use scarab_identity::{
    security_event_kind as kind, Action, ChallengePurpose, StepUpConfirmationRequest,
    StepUpConfirmationRequestState, StepUpConfirmationRequester,
};

use crate::api::step_up::ceremony::{browser_session, service, StepUpConfirmRequest};
use crate::auth::preset::{ReplayCredential, ReplayRequester};
use crate::auth::{authenticate, Caller, SessionSecret};
use crate::base::error::ApiError;
use crate::step_up::requests::{
    replay, requester_of, ReplayAuthority, ReplayRouter, StepUpConfirmationRequestContext,
};
use crate::step_up::state::StepUpState;
use crate::step_up::{
    ceremony_error, challenge_invalid, event, Actor, OpSummary, RequestBegin, RequestEvidence,
    StepUpService, WebauthnChallengeDto, REQUEST_REPLAY_TIMEOUT_MS,
};

/// A StepUpConfirmationRequest as its human (or its polling requester)
/// sees it.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepUpRequestDto {
    pub id: String,
    /// The operation id (`secret.put`).
    pub op: String,
    /// What would run, redacted (secret values read `(hidden)`).
    pub summary: OpSummary,
    /// Who asked: `API token “ci-bot” (<id>)` or `a CLI session (Bearer)`.
    pub requested_by: String,
    /// `api_token` or `bearer_session`.
    pub requested_via: String,
    /// The only human who can confirm it.
    pub for_human: String,
    pub org: Option<String>,
    pub method: String,
    pub path: String,
    /// The raw query string the operation runs with (empty = none) — part
    /// of what runs, so the confirm page shows it.
    pub query: String,
    /// `pending`, `executing`, `executed`, `failed` or `expired`.
    pub state: String,
    pub created_at: i64,
    /// A pending request past this can no longer be confirmed.
    pub expires_at: i64,
    pub confirmed_by: Option<String>,
    pub confirmed_at: Option<i64>,
    pub executed_at: Option<i64>,
    /// The replayed operation's HTTP status, once it ran.
    pub result_status: Option<i32>,
}

impl StepUpRequestDto {
    fn new(r: &StepUpConfirmationRequest, now: i64) -> Self {
        let context = StepUpConfirmationRequestContext::of(r).unwrap_or_default();
        Self {
            id: r.id.clone(),
            op: r.op.clone(),
            summary: context.summary,
            requested_by: context.requester,
            requested_via: r.requester.via().to_string(),
            for_human: r.for_human.clone(),
            org: r.org.clone(),
            method: r.method.clone(),
            path: r.path.clone(),
            query: r.query.clone(),
            state: r.state_label(now).to_string(),
            created_at: r.created_at,
            expires_at: r.expires_at,
            confirmed_by: r.confirmed_by.clone(),
            confirmed_at: r.confirmed_at,
            executed_at: r.executed_at,
            result_status: r.result_status,
        }
    }
}

/// What a confirmed request did.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepUpRequestResultDto {
    pub request_id: String,
    /// `executed` (the operation answered 2xx) or `failed`.
    pub state: String,
    /// The operation's HTTP status.
    pub result_status: Option<i32>,
    /// The operation's response body (JSON, or a string), returned once
    /// and never stored — a minted token's plaintext shows only here.
    #[schema(value_type = Object)]
    pub result_body: serde_json::Value,
}

/// Is `subject` the human `for_human` names — itself, or a Principal it was
/// merged into?
async fn is_for_human(st: &StepUpState, subject: &str, for_human: &str) -> bool {
    if subject == for_human {
        return true;
    }
    match st.identities.as_ref() {
        Some(store) => store
            .aliases_of(subject)
            .await
            .unwrap_or_default()
            .iter()
            .any(|a| a.id == for_human || a.handle == for_human),
        None => false,
    }
}

/// The request, if `caller` (a browser session) is its human; 404 otherwise,
/// whoever asks — another admin learns nothing, not even that it exists.
async fn load_as_human(
    st: &StepUpState,
    svc: &StepUpService,
    id: &str,
    caller: &Caller,
) -> Result<StepUpConfirmationRequest, ApiError> {
    let found = svc.request(id).await?;
    match found {
        Some(r) if is_for_human(st, &caller.principal.subject, &r.for_human).await => Ok(r),
        other => Err(probe_refused(st, svc, id, caller, other.as_ref()).await),
    }
}

/// The 404 for a request that does not exist or is not the caller's —
/// recorded (git-bug 69e06b5; ADR-0073 §6's confused deputy) as one reason
/// for both, so the caller's own event log is no oracle for existence.
///
/// A probe of a request that exists is ALSO recorded where its owner and
/// its Org can see it (redteam auth-2): as the request's human's event,
/// in the request's Org, naming the prober. That row is never the
/// prober's (another subject), so the prober's own log reads the same for
/// a request that exists and one that does not; an admin of that Org
/// already sees the request's `request.raised` there.
async fn probe_refused(
    st: &StepUpState,
    svc: &StepUpService,
    id: &str,
    caller: &Caller,
    found: Option<&StepUpConfirmationRequest>,
) -> ApiError {
    let now = st.clock.now().await.0;
    svc.record_ceremony_refusal(&Actor::of(caller), "request_not_found", Some(id), now)
        .await;
    if let Some(r) = found {
        let mut ev = event(
            kind::STEP_UP_REFUSED,
            &r.for_human,
            caller.event_label(),
            r.org.clone(),
            now,
        );
        ev.op = Some(r.op.clone());
        ev.request_id = Some(id.to_string());
        ev.detail = serde_json::json!({
            "mode": "ceremony",
            "reason": "request_not_found",
            "probed_by": caller.principal.subject,
        });
        svc.record_refusal(ev).await;
    }
    ApiError::NotFound
}

/// 410 once expired, 409 once confirmed.
fn confirmable(r: &StepUpConfirmationRequest, now: i64) -> Result<(), ApiError> {
    if r.is_expired(now) {
        return Err(ApiError::Gone(
            "this confirmation request expired (5 minutes); run the operation again to raise a \
             new one"
                .into(),
        ));
    }
    if r.state != StepUpConfirmationRequestState::Pending {
        return Err(ApiError::Conflict(format!(
            "this confirmation request was already confirmed (it is {})",
            r.state.as_str()
        )));
    }
    Ok(())
}

/// A StepUpConfirmationRequest: for its human (a browser session), or for
/// the requester polling its state.
#[utoipa::path(
    get,
    path = "/v1/step-up/requests/{id}",
    params(("id" = String, Path, description = "request id (from `confirmation_url`)")),
    summary = "A step-up confirmation request",
    responses(
        (status = 200, body = StepUpRequestDto),
        (status = 401, description = "not signed in"),
        (status = 404, description = "no such request, or you are neither its human nor its requester; or step-up is off")
    )
)]
pub(crate) async fn get_request(
    State(st): State<StepUpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<StepUpRequestDto>, ApiError> {
    let svc = service(&st.step_up)?;
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let Some(r) = svc.request(&id).await? else {
        return Err(probe_refused(&st, &svc, &id, &caller, None).await);
    };
    let is_human = caller.is_browser_session()
        && is_for_human(&st, &caller.principal.subject, &r.for_human).await;
    let is_requester = requester_of(&caller).is_some_and(|me| me == r.requester);
    if !(is_human || is_requester) {
        return Err(probe_refused(&st, &svc, &id, &caller, Some(&r)).await);
    }
    let now = st.clock.now().await.0;
    let mut dto = StepUpRequestDto::new(&r, now);
    // People by handle (ADR-0080 §3).
    let people = crate::base::people::People::lookup(
        st.identities.as_deref(),
        [dto.for_human.as_str()]
            .into_iter()
            .chain(dto.confirmed_by.as_deref()),
    )
    .await;
    people.show_one(&mut dto.for_human);
    if let Some(by) = &mut dto.confirmed_by {
        people.show_one(by);
    }
    Ok(Json(dto))
}

/// A challenge whose answer confirms this request (committed to its digest).
#[utoipa::path(
    post,
    path = "/v1/step-up/requests/{id}/options",
    params(("id" = String, Path, description = "request id")),
    summary = "Begin confirming a step-up confirmation request",
    responses(
        (status = 200, body = WebauthnChallengeDto, description = "PublicKeyCredentialRequestOptionsJSON under `public_key`"),
        (status = 400, description = "`no_passkey`: enroll one first"),
        (status = 403, description = "not a browser session"),
        (status = 404, description = "no such request of yours, or step-up is off"),
        (status = 409, description = "already confirmed"),
        (status = 410, description = "expired")
    )
)]
pub(crate) async fn request_options(
    State(st): State<StepUpState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<WebauthnChallengeDto>, ApiError> {
    let svc = service(&st.step_up)?;
    let (caller, facts) = browser_session(&st, &st.step_up, &headers, Action::Write).await?;
    let r = load_as_human(&st, &svc, &id, &caller).await?;
    let now = st.clock.now().await.0;
    confirmable(&r, now)?;
    let subject = caller.principal.subject.as_str();
    let passkeys = svc.usable_passkeys(subject).await?;
    if passkeys.is_empty() {
        return Err(crate::step_up::ceremony_error(
            StatusCode::BAD_REQUEST,
            "no_passkey",
            "you have no passkey; enroll one first",
        ));
    }
    let digest: [u8; 32] = r
        .action_digest
        .as_slice()
        .try_into()
        .map_err(|_| ApiError::Conflict("the stored request is unreadable".into()))?;
    let (row, sent) = svc
        .mint_challenge(
            subject,
            &facts.id_hash,
            ChallengePurpose::Request,
            Some(digest),
            Some(r.id.clone()),
            None,
            Some(serde_json::json!({ "op": r.op, "summary": r.summary, "request_id": r.id })),
            now,
        )
        .await?;
    Ok(Json(WebauthnChallengeDto {
        id: row.id,
        public_key: svc.assertion_options(&sent, &passkeys),
        expires_at: row.expires_at,
    }))
}

/// Confirm a request with a passkey: it runs once, now, exactly as raised,
/// with the narrower of the requester's scope and your live role.
#[utoipa::path(
    post,
    path = "/v1/step-up/requests/{id}/confirm",
    params(("id" = String, Path, description = "request id")),
    request_body = StepUpConfirmRequest,
    summary = "Confirm a step-up confirmation request: it runs once",
    responses(
        (status = 200, body = StepUpRequestResultDto, description = "it ran; `state` says whether the operation succeeded"),
        (status = 400, description = "challenge unknown/used/expired/for another request, or the assertion failed verification (`code` names the check)"),
        (status = 403, description = "not a browser session, or `clone_suspected`"),
        (status = 404, description = "no such request of yours, or step-up is off"),
        (status = 409, description = "already confirmed — it ran (or is running) once"),
        (status = 410, description = "expired"),
        (status = 504, description = "`request_timed_out`: the operation did not finish in 4 minutes and was stopped; the request is `failed`, and whether the operation ran is not known"),
        (status = 422, description = "a field of the body is missing, or has the wrong type")
    )
)]
pub(crate) async fn confirm_request(
    State(st): State<StepUpState>,
    Extension(replay_router): Extension<ReplayRouter>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<StepUpConfirmRequest>,
) -> Result<Json<StepUpRequestResultDto>, ApiError> {
    let svc = service(&st.step_up)?;
    let (caller, facts) = browser_session(&st, &st.step_up, &headers, Action::Write).await?;
    let r = load_as_human(&st, &svc, &id, &caller).await?;
    let now = st.clock.now().await.0;
    confirmable(&r, now)?;
    let actor = Actor::of(&caller);
    let (row, sent) = svc
        .take_challenge(
            &req.challenge_id,
            &actor,
            &facts,
            &[ChallengePurpose::Request],
            now,
        )
        .await?;
    // The challenge must have been minted for THIS request: its signature
    // commits to this request's digest and nothing else.
    if row.request_id.as_deref() != Some(id.as_str())
        || row.action_digest.as_deref() != Some(r.action_digest.as_slice())
    {
        return Err(challenge_invalid());
    }
    let passkey = svc
        .verify_assertion(&actor, &facts, &sent, req.credential, now)
        .await?;

    // Exactly once: pending → executing, only while unexpired. From here
    // on the request is executing, and every path below finishes it.
    let human = caller.principal.subject.clone();
    let context = StepUpConfirmationRequestContext::of(&r);
    let requested_by = context
        .as_ref()
        .map(|c| c.requester.clone())
        .unwrap_or_default();
    let target = context.as_ref().map(|c| c.summary.target.clone());
    let evidence = RequestEvidence {
        requested_by: requested_by.clone(),
        target: target.clone(),
    };
    let begun = match svc
        .begin_request(&id, &actor, &facts, &passkey, &evidence, now)
        .await?
    {
        RequestBegin::Begun(begun) => *begun,
        RequestBegin::NotFound => return Err(ApiError::NotFound),
        RequestBegin::Expired => {
            return Err(ApiError::Gone(
                "this confirmation request expired (5 minutes)".into(),
            ))
        }
        RequestBegin::NotPending(state) => {
            return Err(ApiError::Conflict(format!(
                "this confirmation request was already confirmed (it is {})",
                state.as_str()
            )))
        }
    };
    let (r, confirmation_id) = (begun.request, begun.confirmation_id);
    // What the replay may change is read from the row the swap returned, as
    // the events above were from the row read before it: the summary is
    // written once, at raise.
    let context = StepUpConfirmationRequestContext::of(&r);
    let opened = begun.opened.and_then(|opened| {
        let requester = match &r.requester {
            StepUpConfirmationRequester::ApiToken { id } => ReplayRequester::ApiToken(id.clone()),
            StepUpConfirmationRequester::BearerSession { .. } => {
                ReplayRequester::BearerSession(SessionSecret(
                    opened
                        .session_id
                        .ok_or("the sealed request lost its session")?,
                ))
            }
        };
        Ok((opened.body, opened.idempotency_key, requester))
    });
    let mut timed_out = false;
    let (status, result_body, failure) = match opened {
        Ok((body, idempotency_key, requester)) => {
            let authority = ReplayAuthority {
                request_id: id.clone(),
                confirmation_id: confirmation_id.clone(),
                op_id: r.op.clone(),
                digest: r.action_digest.clone(),
                changes: context.map(|c| c.summary.changes).unwrap_or_default(),
            };
            let credential = ReplayCredential {
                requester,
                // The confirmer: proven (above) to be the request's human
                // or the live Principal it was merged into — whom a merge
                // moved the requesting token to.
                for_human: human.clone(),
                role_cap: r.session_role_cap,
            };
            // The replay is stopped before the sweep would take the request
            // as interrupted, so this handler settles its own request.
            let limit = std::time::Duration::from_millis(REQUEST_REPLAY_TIMEOUT_MS as u64);
            let run = replay(
                replay_router,
                authority,
                credential,
                &r,
                body,
                idempotency_key,
            );
            match tokio::time::timeout(limit, run).await {
                Ok((status, bytes)) => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let body = serde_json::from_slice(&bytes)
                        .unwrap_or_else(|_| serde_json::Value::String(text.clone()));
                    let failure = (!status.is_success()).then_some(text);
                    (Some(status), body, failure)
                }
                Err(_) => {
                    timed_out = true;
                    let why = MSG_REPLAY_TIMED_OUT.to_string();
                    (None, serde_json::Value::String(why.clone()), Some(why))
                }
            }
        }
        Err(why) => (None, serde_json::Value::String(why.clone()), Some(why)),
    };
    let state = match failure {
        None => StepUpConfirmationRequestState::Executed,
        Some(_) => StepUpConfirmationRequestState::Failed,
    };
    let result_status = status.map(|s| i32::from(s.as_u16()));
    let result_summary = match (&status, &failure) {
        (Some(s), None) => format!("HTTP {}", s.as_u16()),
        (Some(s), Some(text)) => format!("HTTP {}: {}", s.as_u16(), cut(text, MAX_RESULT_SUMMARY)),
        (None, Some(text)) => cut(text, MAX_RESULT_SUMMARY),
        (None, None) => String::new(),
    };
    let done = st.clock.now().await.0;
    let mut ev = event(
        match state {
            StepUpConfirmationRequestState::Executed => kind::REQUEST_EXECUTED,
            _ => kind::REQUEST_FAILED,
        },
        &r.for_human,
        caller.event_label(),
        r.org.clone(),
        done,
    );
    ev.op = Some(r.op.clone());
    ev.target = target;
    ev.confirmation_id = Some(confirmation_id);
    ev.request_id = Some(id.clone());
    ev.detail = serde_json::json!({
        "status": result_status,
        "result": result_summary,
        "requested_by": requested_by,
        "confirmed_by": human,
    });
    if timed_out {
        ev.detail["reason"] = "timed_out".into();
    }
    svc.finish_request(&id, state, result_status, &result_summary, ev, done)
        .await?;
    if timed_out {
        return Err(ceremony_error(
            StatusCode::GATEWAY_TIMEOUT,
            "request_timed_out",
            MSG_REPLAY_TIMED_OUT,
        ));
    }
    Ok(Json(StepUpRequestResultDto {
        request_id: id,
        state: state.as_str().to_string(),
        result_status,
        result_body,
    }))
}

fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// The longest failure text kept on a settled request (`result_summary`). A
/// success keeps only its status: its body (a minted token, say) is never
/// stored.
const MAX_RESULT_SUMMARY: usize = 200;

/// What a replay stopped at [`REQUEST_REPLAY_TIMEOUT_MS`] is recorded and
/// answered with.
const MSG_REPLAY_TIMED_OUT: &str = "the operation did not finish in 4 minutes and was stopped; \
     whether it ran is not known";
