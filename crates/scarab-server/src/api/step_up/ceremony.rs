//! The passkey and step-up ceremony endpoints (ADR-0073 §1, §2, §4).
//!
//! - `GET  /v1/me/security` — the caller's passkeys and step-up state.
//! - `POST /v1/me/passkeys/registration/options` — begin enrolling. The
//!   FIRST passkey needs this browser session's login to have completed
//!   within 5 minutes (else `403 fresh_login_required`); a later one is the
//!   always-ask crown jewel `passkey.add`.
//! - `POST /v1/me/passkeys/registration` — finish enrolling.
//! - `DELETE /v1/me/passkeys/{id}` — the always-ask crown jewel
//!   `passkey.remove` (enforced by the guard).
//! - `POST /v1/me/step-up/options` — a challenge that opens a window.
//! - `POST /v1/me/step-up` — answer a window or action challenge (one handed
//!   back by a 403, or from `options`): a StepUpConfirmation that expires 5
//!   minutes after it is made, never extended.
//!
//! Every ceremony runs in a **cookie** session: a challenge is bound to
//! `(principal, session hash, purpose)`, lives 2 minutes, and is consumed by
//! its first answer whatever the outcome.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_identity::{security_event_kind as kind, Action, ChallengePurpose, Passkey};

use crate::auth::{authenticate, AuthState, Caller, SessionFacts};
use crate::base::error::ApiError;
use crate::step_up::state::StepUpState;
use crate::step_up::{
    caller_event, ceremony_error, event, ops, Actor, GuardCtx, PasskeyStanding, StepUpPolicy,
    StepUpService, WebauthnChallengeDto, MSG_FLAGGED_RESET,
};

/// The longest passkey label.
pub const MAX_LABEL_LEN: usize = 64;

/// One of the caller's passkeys.
#[derive(Debug, Serialize, ToSchema)]
pub struct PasskeyDto {
    pub id: String,
    pub label: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
    /// The credential may be synced to other devices (BE).
    pub backup_eligible: bool,
    /// It is backed up / synced, as last seen (BS).
    pub backup_state: bool,
    /// Its signature counter went backwards: it is never accepted again.
    pub clone_suspected: bool,
    pub transports: Vec<String>,
}

impl From<&Passkey> for PasskeyDto {
    fn from(p: &Passkey) -> Self {
        Self {
            id: p.id.clone(),
            label: p.label.clone(),
            created_at: p.created_at,
            last_used_at: p.last_used_at,
            backup_eligible: p.backup_eligible,
            backup_state: p.backup_state,
            clone_suspected: p.clone_suspected_at.is_some(),
            transports: p.transports.clone(),
        }
    }
}

/// `GET /v1/me/security`.
#[derive(Debug, Serialize, ToSchema)]
pub struct MeSecurityResponse {
    /// The caller's Principal id.
    pub subject: String,
    /// The caller's handle: what to sign in as.
    pub handle: String,
    /// `enforce` or `off`.
    pub step_up: String,
    /// Holds at least one usable (not clone-flagged) passkey.
    pub has_passkey: bool,
    /// How many usable (not clone-flagged) passkeys are held.
    pub usable_passkey_count: u64,
    /// The passkeys — empty for an API-token caller (see `passkeys_hidden`).
    pub passkeys: Vec<PasskeyDto>,
    /// The caller is an API token: a token, scoped to one Org or Project,
    /// never reads its owner's passkey list (only whether one is held).
    pub passkeys_hidden: bool,
    /// This browser session's open window, if any (unix ms).
    pub window_expires_at: Option<i64>,
    /// No usable passkey yet, and this browser session's login is fresh
    /// enough to enroll the first one.
    pub can_enroll_first: bool,
    /// Until when this session's login is fresh (a browser login only).
    pub fresh_login_until: Option<i64>,
    /// Where this human logs in again — through the login provider they sign
    /// in with — landing on enrollment (a relative URL). The one place the
    /// provider is chosen: `scarab security setup` prints this. `null` when
    /// they hold accounts on link-only providers only: no login signs in as
    /// them, and `fresh_login_message` says what to do.
    pub fresh_login_url: Option<String>,
    /// Set when `fresh_login_url` is `null`: sign in with a provider people
    /// sign in with, then link the account.
    pub fresh_login_message: Option<String>,
}

/// `POST /v1/me/passkeys/registration/options`.
#[derive(Debug, Default, Deserialize, ToSchema)]
pub struct PasskeyRegistrationOptionsRequest {
    /// A name for the passkey ("MacBook Touch ID"). Default `Passkey`.
    #[serde(default)]
    pub label: Option<String>,
}

/// `POST /v1/me/passkeys/registration`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct PasskeyRegistrationRequest {
    pub challenge_id: String,
    /// `RegistrationResponseJSON` — `PublicKeyCredential.toJSON()`.
    #[schema(value_type = Object)]
    pub credential: serde_json::Value,
}

/// `POST /v1/me/step-up`.
#[derive(Debug, Deserialize, ToSchema)]
pub struct StepUpConfirmRequest {
    pub challenge_id: String,
    /// `AuthenticationResponseJSON` — `PublicKeyCredential.toJSON()`.
    #[schema(value_type = Object)]
    pub credential: serde_json::Value,
}

/// A StepUpConfirmation just made.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepUpConfirmResponse {
    pub confirmation_id: String,
    /// `window` or `action`.
    pub kind: String,
    pub confirmed_at: i64,
    /// Fixed at `confirmed_at` + 5 minutes; never extended.
    pub expires_at: i64,
}

pub(crate) fn service(step_up: &StepUpPolicy) -> Result<std::sync::Arc<StepUpService>, ApiError> {
    step_up.service().cloned().ok_or(ApiError::NotFound)
}

/// The caller, who must be a human in a browser: a cookie session, never a
/// token or a session presented as Bearer. Passkeys are browser-only
/// (ADR-0073 §8).
pub(crate) async fn browser_session<S: AuthState + ?Sized>(
    st: &S,
    step_up: &StepUpPolicy,
    headers: &HeaderMap,
    action: Action,
) -> Result<(Caller, SessionFacts), ApiError> {
    let caller = authenticate(st, headers, action).await?;
    if !caller.is_browser_session() {
        if let Some(svc) = step_up.service() {
            let now = st.auth_ports().clock.now().await.0;
            svc.record_ceremony_refusal(&Actor::of(&caller), "browser_session_required", None, now)
                .await;
        }
        return Err(ceremony_error(
            StatusCode::FORBIDDEN,
            "browser_session_required",
            "passkeys and step-up confirmations are made in a signed-in browser",
        ));
    }
    let facts = caller.session.clone().expect("a browser session has facts");
    Ok((caller, facts))
}

/// The caller's passkeys and step-up state.
#[utoipa::path(
    get,
    path = "/v1/me/security",
    summary = "My passkeys and step-up state",
    responses((status = 200, body = MeSecurityResponse), (status = 401, description = "not signed in"))
)]
pub(crate) async fn me_security(
    State(st): State<StepUpState>,
    headers: HeaderMap,
) -> Result<Json<MeSecurityResponse>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let now = st.clock.now().await.0;
    let subject = caller.principal.subject.clone();
    let fresh_login_until = caller
        .session
        .as_ref()
        .and_then(|s| s.fresh_login_until)
        .filter(|_| caller.is_browser_session());
    let fresh_login = crate::auth::login::fresh_login(&st.auth_ports(), &subject).await;
    let fresh_login_url = fresh_login.url().map(String::from);
    let fresh_login_message = fresh_login.link_first().map(String::from);
    let Some(svc) = st.step_up.service() else {
        return Ok(Json(MeSecurityResponse {
            subject,
            handle: caller.principal.handle().to_string(),
            step_up: "off".into(),
            has_passkey: false,
            usable_passkey_count: 0,
            passkeys: vec![],
            passkeys_hidden: false,
            window_expires_at: None,
            can_enroll_first: false,
            fresh_login_until,
            fresh_login_url,
            fresh_login_message,
        }));
    };
    let standing = svc.passkey_standing(&subject).await?;
    let passkeys = standing.all();
    let usable_passkey_count = standing.usable().len() as u64;
    let has_passkey = usable_passkey_count > 0;
    // A first passkey may be enrolled only by one who never had one: a
    // flagged passkey needs an Owner reset first (git-bug 7c6338f).
    let never_enrolled = matches!(standing, PasskeyStanding::Never);
    // An API token is a narrowing of its owner (one scope, a ceiling): it
    // learns whether its human can confirm (the CLI's `security setup`
    // polls that), never the passkeys themselves (git-bug fe777ed). A
    // session presented as Bearer is the human's own and sees all.
    let passkeys_hidden = caller.grant.is_some();
    let window_expires_at = match caller.session.as_ref() {
        Some(s) if caller.is_browser_session() => {
            svc.window_expires_at(&s.id_hash, &subject, now).await?
        }
        _ => None,
    };
    Ok(Json(MeSecurityResponse {
        subject,
        handle: caller.principal.handle().to_string(),
        step_up: "enforce".into(),
        has_passkey,
        usable_passkey_count,
        passkeys: if passkeys_hidden {
            vec![]
        } else {
            passkeys.iter().map(PasskeyDto::from).collect()
        },
        passkeys_hidden,
        window_expires_at,
        can_enroll_first: never_enrolled && fresh_login_until.is_some_and(|t| t > now),
        fresh_login_until,
        fresh_login_url,
        fresh_login_message,
    }))
}

/// Begin enrolling a passkey.
#[utoipa::path(
    post,
    path = "/v1/me/passkeys/registration/options",
    request_body = PasskeyRegistrationOptionsRequest,
    summary = "Begin enrolling a passkey",
    responses(
        (status = 200, body = WebauthnChallengeDto, description = "PublicKeyCredentialCreationOptionsJSON under `public_key`"),
        (status = 403, description = "`fresh_login_required` (a first passkey needs a browser login from the last 5 minutes), `step_up_required` (a later passkey is always-ask), or not a browser session"),
        (status = 404, description = "step-up is off"),
        (status = 422, description = "a field of the body is missing, or has the wrong type")
    )
)]
pub(crate) async fn passkey_registration_options(
    State(st): State<StepUpState>,
    Extension(ctx): Extension<GuardCtx>,
    headers: HeaderMap,
    body: Option<Json<PasskeyRegistrationOptionsRequest>>,
) -> Result<Json<WebauthnChallengeDto>, ApiError> {
    let svc = service(&st.step_up)?;
    let (caller, facts) = browser_session(&st, &st.step_up, &headers, Action::Write).await?;
    let now = st.clock.now().await.0;
    let subject = caller.principal.subject.as_str();
    let label = body
        .and_then(|Json(b)| b.label)
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| "Passkey".to_string());
    if label.chars().count() > MAX_LABEL_LEN || label.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(format!(
            "a passkey label is at most {MAX_LABEL_LEN} printable characters"
        )));
    }
    let standing = svc.passkey_standing(subject).await?;
    let all = standing.all();
    if matches!(standing, PasskeyStanding::AllFlagged(_)) {
        // Every passkey is flagged as a suspected clone (git-bug 7c6338f):
        // only an Owner reset clears them. Otherwise a fresh forge login —
        // which a thief holding the forge account can produce — would
        // enroll a new "first" passkey.
        let mut ev = event(
            kind::STEP_UP_REFUSED,
            subject,
            caller.event_label(),
            None,
            now,
        );
        ev.op = Some(ctx.op.id.to_string());
        ev.target = Some(label.clone());
        ev.session_hash = Some(facts.id_hash.clone());
        ev.detail = serde_json::json!({ "mode": "enroll", "reason": "passkeys flagged" });
        svc.record_refusal(ev).await;
        return Err(ceremony_error(
            StatusCode::FORBIDDEN,
            "passkey_reset_required",
            MSG_FLAGGED_RESET,
        ));
    }
    if all.is_empty() {
        // The FIRST usable passkey: a valid session is not enough (a stolen
        // one could enroll the thief's passkey), only a fresh browser login.
        if !facts.fresh_login_until.is_some_and(|t| t > now) {
            // A refusal like any other (ADR-0073 §7): who, and what for.
            let mut ev = event(
                kind::STEP_UP_REFUSED,
                subject,
                caller.event_label(),
                None,
                now,
            );
            ev.op = Some(ctx.op.id.to_string());
            ev.target = Some(label.clone());
            ev.session_hash = Some(facts.id_hash.clone());
            ev.detail = serde_json::json!({ "mode": "enroll", "reason": "fresh login required" });
            svc.record_refusal(ev).await;
            let login = crate::auth::login::fresh_login(&st.auth_ports(), subject).await;
            return Err(ApiError::FreshLoginRequired {
                login_url: login.url().map(String::from),
                link_first: login.link_first().map(String::from),
            });
        }
        ctx.exempt("first passkey: gated by a fresh browser login instead");
    } else {
        // A later passkey is the always-ask crown jewel `passkey.add`.
        ctx.require(vec![format!("add passkey `{label}`")]).await?;
    }
    let dto = svc
        .registration_options(&Actor::of(&caller), &facts, label, all, now)
        .await?;
    Ok(Json(dto))
}

/// Finish enrolling a passkey.
#[utoipa::path(
    post,
    path = "/v1/me/passkeys/registration",
    request_body = PasskeyRegistrationRequest,
    summary = "Finish enrolling a passkey",
    responses(
        (status = 201, body = PasskeyDto),
        (status = 400, description = "challenge unknown/used/expired, or the credential failed verification (`code` names the check)"),
        (status = 409, description = "this credential is already registered"),
        (status = 404, description = "step-up is off"),
        (status = 422, description = "a field of the body is missing, or has the wrong type")
    )
)]
pub(crate) async fn passkey_registration(
    State(st): State<StepUpState>,
    headers: HeaderMap,
    Json(req): Json<PasskeyRegistrationRequest>,
) -> Result<(StatusCode, Json<PasskeyDto>), ApiError> {
    let svc = service(&st.step_up)?;
    let (caller, facts) = browser_session(&st, &st.step_up, &headers, Action::Write).await?;
    let now = st.clock.now().await.0;
    let passkey = svc
        .enroll(
            &Actor::of(&caller),
            &facts,
            &req.challenge_id,
            req.credential,
            now,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(PasskeyDto::from(&passkey))))
}

/// Remove one of the caller's passkeys (always-ask, enforced by the guard).
#[utoipa::path(
    delete,
    path = "/v1/me/passkeys/{id}",
    params(("id" = String, Path, description = "passkey id")),
    summary = "Remove a passkey (always-ask step-up)",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "`step_up_required` (mode `action`)"),
        (status = 404, description = "no such passkey of yours, or step-up is off")
    )
)]
pub(crate) async fn remove_passkey(
    State(st): State<StepUpState>,
    ctx: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let svc = service(&st.step_up)?;
    let caller = authenticate(&st, &headers, Action::Write).await?;
    let subject = caller.principal.subject.clone();
    let now = st.clock.now().await.0;
    let mut ev = caller_event(
        &caller,
        kind::PASSKEY_REMOVED,
        &ops::PASSKEY_REMOVE,
        None,
        &id,
        now,
    );
    // Linked to the always-ask confirmation (or, replayed, the request)
    // that authorised it.
    ev.confirmation_id = ctx.and_then(|Extension(c)| c.confirmation_id());
    if !svc.remove_passkey(&subject, &id, ev).await? {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// A challenge that, answered, opens a 5-minute window in this session.
#[utoipa::path(
    post,
    path = "/v1/me/step-up/options",
    summary = "Begin a step-up: a challenge that opens a 5-minute window",
    responses(
        (status = 200, body = WebauthnChallengeDto, description = "PublicKeyCredentialRequestOptionsJSON under `public_key`"),
        (status = 400, description = "`no_passkey`: enroll one first"),
        (status = 403, description = "not a browser session"),
        (status = 404, description = "step-up is off")
    )
)]
pub(crate) async fn step_up_options(
    State(st): State<StepUpState>,
    headers: HeaderMap,
) -> Result<Json<WebauthnChallengeDto>, ApiError> {
    let svc = service(&st.step_up)?;
    let (caller, facts) = browser_session(&st, &st.step_up, &headers, Action::Write).await?;
    let now = st.clock.now().await.0;
    let subject = caller.principal.subject.as_str();
    let passkeys = svc.usable_passkeys(subject).await?;
    if passkeys.is_empty() {
        return Err(ceremony_error(
            StatusCode::BAD_REQUEST,
            "no_passkey",
            "you have no passkey; enroll one first",
        ));
    }
    let (row, sent) = svc
        .mint_challenge(
            subject,
            &facts.id_hash,
            ChallengePurpose::Window,
            None,
            None,
            None,
            None,
            now,
        )
        .await?;
    Ok(Json(WebauthnChallengeDto {
        id: row.id,
        public_key: svc.assertion_options(&sent, &passkeys),
        expires_at: row.expires_at,
    }))
}

/// Answer a window or action challenge with a passkey assertion.
#[utoipa::path(
    post,
    path = "/v1/me/step-up",
    request_body = StepUpConfirmRequest,
    summary = "Confirm a step-up with a passkey",
    responses(
        (status = 200, body = StepUpConfirmResponse),
        (status = 400, description = "challenge unknown/used/expired/another session's, unknown credential, or the assertion failed verification (`code` names the check)"),
        (status = 403, description = "`clone_suspected`: the passkey's counter went backwards and it is now refused for good; or not a browser session"),
        (status = 404, description = "step-up is off"),
        (status = 422, description = "a field of the body is missing, or has the wrong type")
    )
)]
pub(crate) async fn step_up_confirm(
    State(st): State<StepUpState>,
    headers: HeaderMap,
    Json(req): Json<StepUpConfirmRequest>,
) -> Result<Json<StepUpConfirmResponse>, ApiError> {
    let svc = service(&st.step_up)?;
    let (caller, facts) = browser_session(&st, &st.step_up, &headers, Action::Write).await?;
    let now = st.clock.now().await.0;
    let confirmation = svc
        .confirm(
            &Actor::of(&caller),
            &facts,
            &req.challenge_id,
            req.credential,
            now,
        )
        .await?;
    Ok(Json(StepUpConfirmResponse {
        confirmation_id: confirmation.id,
        kind: confirmation.kind.as_str().to_string(),
        confirmed_at: now,
        expires_at: confirmation.expires_at,
    }))
}
