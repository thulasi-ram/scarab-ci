//! Linking a forge identity to the signed-in Principal, merging two
//! Principals that turn out to be one person, and unlinking.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use scarab_identity::{Action, Principal};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::auth::session::oauth_callback_url;
use crate::auth::session::{session_hash, session_id};
use crate::auth::{authenticate, AuthVia};
use crate::base::error::{ApiError, StrictJson};
use crate::base::oauth;
use crate::state::AppState;
use crate::step_up::{self, GuardCtx};

/// The signed-in, cookie-borne session a link acts for, or a refusal. Linking
/// is a browser act on a person's own account: an API token cannot do it (it
/// is a narrowing of someone's authority, not them), and neither can a Bearer
/// session, which has no browser to come back through the callback.
async fn link_session(
    st: &AppState,
    headers: &HeaderMap,
    action: Action,
) -> Result<(String, Principal), ApiError> {
    let caller = authenticate(st, headers, action).await?;
    if caller.grant.is_some() {
        return Err(ApiError::Forbidden);
    }
    match session_id(headers) {
        Some((sid, AuthVia::Cookie)) => Ok((sid, caller.principal)),
        _ => Err(ApiError::Forbidden),
    }
}

/// `POST /v1/me/identities/link` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkIdentityRequest {
    /// The login provider to link an account from (`GET /v1/auth/providers`).
    pub provider: String,
}

/// Where the browser goes to prove the account.
#[derive(Debug, Serialize, ToSchema)]
pub struct LinkIdentityResponse {
    pub authorize_url: String,
}

/// Begin linking another provider's account to the signed-in Principal
/// (ADR-0069 §6). A POST (so the CSRF double-submit applies) that returns the
/// authorize URL and plants a one-shot state cookie bound to THIS session; the
/// shared callback then attaches the proven account, or merges in a Principal
/// whose only way in it was. Never by email.
///
/// A merge of a Principal that holds passkeys also needs one of its passkeys:
/// the callback sends the browser to confirm it
/// (`…/merges/{id}`), and nothing changes until then.
#[utoipa::path(post, path = "/v1/me/identities/link", summary = "Begin linking another sign-in account", request_body = LinkIdentityRequest, responses((status = 200, body = LinkIdentityResponse), (status = 403, description = "not a browser session"), (status = 404, description = "login not configured")))]
pub(crate) async fn begin_link_identity(
    State(st): State<AppState>,
    headers: HeaderMap,
    StrictJson(req): StrictJson<LinkIdentityRequest>,
) -> Result<Response, ApiError> {
    let (sid, _) = link_session(&st, &headers, Action::Write).await?;
    let st = &st;
    let req = &req;
    st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let provider = st.oauth_provider(&req.provider)?;
    let flow = oauth::LoginFlow::generate().for_provider(provider.provider_id());
    // The flow lives no longer than the step-up window that authorised it.
    let expires_at = st.clock.now().await.0 + scarab_identity::STEP_UP_WINDOW_MS;
    // Enforced: a binding only this (guarded) POST can mint, over the
    // provider and the expiry too. Off: the bare session hash, as before —
    // the POST is unguarded then anyway.
    let link = match st.step_up.service() {
        Some(svc) => svc.link_binding(&flow.state, &session_hash(&sid), &flow.provider, expires_at),
        None => session_hash(&sid),
    };
    let flow = flow.for_link(&link, expires_at);
    let mut resp = Json(LinkIdentityResponse {
        authorize_url: provider.authorize_redirect(&oauth_callback_url(st), &flow),
    })
    .into_response();
    let cookie = format!(
        "scarab_oauth_state={}; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=600",
        flow.to_cookie()
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// The callback half of a link (ADR-0069 §6). The session presenting the
/// callback must be the one that started it — the state cookie carries its
/// hash — so a code minted for one person cannot be landed in another's
/// account. Outcomes come back to the UI as a query parameter, not an error
/// page: this is a browser redirect, not an API call.
pub(crate) async fn link_callback(
    st: &AppState,
    headers: &HeaderMap,
    flow: &oauth::LoginFlow,
    code: &str,
) -> Result<Response, ApiError> {
    let (sid, principal) = link_session(st, headers, Action::Read).await?;
    // The link component must be the one the guarded link POST minted for
    // THIS flow, THIS session, THIS provider and THIS expiry (ADR-0073 §3:
    // identity links are a crown jewel, and the state cookie is unsigned
    // client input) — and the flow must not have outlived its step-up.
    let now = st.clock.now().await.0;
    let expires_at = flow.link_expires_at.unwrap_or(i64::MIN);
    // Step-up off: the binding is the bare session hash (the POST is
    // unguarded then).
    let binding = match st.step_up.service() {
        Some(svc) => svc.link_binding(&flow.state, &session_hash(&sid), &flow.provider, expires_at),
        None => session_hash(&sid),
    };
    let minted = scarab_identity::ct_eq(binding.as_bytes(), flow.link.as_bytes());
    if now > expires_at || !minted {
        if let Some(svc) = st.step_up.service() {
            let mut ev = step_up::event(
                scarab_identity::security_event_kind::STEP_UP_REFUSED,
                &principal.subject,
                "session:cookie".to_string(),
                None,
                now,
            );
            ev.op = Some("identity.link".to_string());
            ev.session_hash = Some(session_hash(&sid));
            ev.detail = serde_json::json!({
                "reason": "link flow not minted by the stepped-up POST, or expired",
            });
            svc.record(ev).await;
        }
        return Err(ApiError::Unauthorized);
    }
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let provider = st.oauth_provider(&flow.provider)?;
    let proven = provider
        .exchange_identity(
            code,
            Some(&oauth_callback_url(st)),
            flow.verifier(),
            flow.nonce(),
        )
        .await
        .map_err(|e| {
            tracing::warn!(provider = %flow.provider, error = %e, "OAuth link callback: code exchange failed");
            ApiError::Unauthorized
        })?;
    let identity = proven.identity();
    // Again: somebody may have ended this session while the provider answered,
    // and an account linked now would be a way back in.
    let (_, principal) = link_session(st, headers, Action::Read).await?;
    let now = st.clock.now().await.0;
    let linked = store
        .link(
            &principal.subject,
            identity,
            now,
            &scarab_identity::FoldedPasskey::Unproven,
        )
        .await;
    // The account is the person's now (committed): record the org
    // memberships it proves, as a sign-in with it does. Nothing for a
    // refused link, or one waiting for a passkey.
    if matches!(
        linked,
        Ok(scarab_identity::LinkOutcome::Merged { .. }
            | scarab_identity::LinkOutcome::Attached
            | scarab_identity::LinkOutcome::AlreadyLinked)
    ) {
        provider
            .record_memberships(&proven, &principal.subject)
            .await;
    }
    let location = match linked {
        Ok(scarab_identity::LinkOutcome::Merged {
            from,
            removed_passkeys,
            ..
        }) => {
            record_removed_passkeys(st, &principal.subject, &from, &removed_passkeys, &sid, now)
                .await;
            // A flag, not the folded account's handle: a URL carries no
            // readable name (it lands in history and logs).
            format!(
                "/settings/profile?identity_linked={}&merged=1",
                flow.provider
            )
        }
        Ok(scarab_identity::LinkOutcome::NeedsFoldedPasskey { from, .. }) => {
            match start_identity_merge(st, &sid, &principal.subject, &from, identity, now).await {
                Ok(id) => format!("/settings/profile?identity_merge={}", query_escape(&id)),
                Err(why) => format!(
                    "/settings/profile?identity_link_error={}",
                    query_escape(&why)
                ),
            }
        }
        Ok(_) => format!("/settings/profile?identity_linked={}", flow.provider),
        Err(scarab_identity::IdentityError::Conflict(why)) => {
            format!(
                "/settings/profile?identity_link_error={}",
                query_escape(&why)
            )
        }
        Err(e) => return Err(ApiError::from(e)),
    };
    let mut resp = (StatusCode::FOUND, ()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    }
    if let Ok(v) = axum::http::HeaderValue::from_str(
        "scarab_oauth_state=; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=0",
    ) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// One `passkey.removed_on_merge` per passkey of `from` a link's merge
/// deleted (ADR-0079 §3), through the security-event log. Best-effort: the
/// merge has committed.
async fn record_removed_passkeys(
    st: &AppState,
    into: &str,
    from: &str,
    removed: &[String],
    sid: &str,
    now: i64,
) {
    let Some(svc) = st.step_up.service() else {
        if !removed.is_empty() {
            tracing::info!(
                from,
                into,
                passkeys = removed.len(),
                "identity link: merge removed passkeys"
            );
        }
        return;
    };
    for id in removed {
        let mut ev = step_up::event(
            scarab_identity::security_event_kind::PASSKEY_REMOVED_ON_MERGE,
            into,
            "session:cookie".to_string(),
            None,
            now,
        );
        ev.op = Some("identity.merge_confirm".to_string());
        ev.passkey_id = Some(id.clone());
        ev.session_hash = Some(session_hash(sid));
        ev.detail = serde_json::json!({ "from": from, "into": into });
        svc.record(ev).await;
    }
}

/// The proven sign-in a `merge` challenge carries until the merge is
/// confirmed (ADR-0079 §2): stored in the challenge's summary, bound to the
/// session that completed the OAuth round-trip.
#[derive(Debug, Serialize, Deserialize)]
struct PendingMerge {
    from: String,
    identity: scarab_identity::ProviderIdentity,
}

/// What the passkey assertion of a merge commits to: the folded Principal
/// and the sign-in that proved it. Each part is length-prefixed.
fn merge_digest(from: &str, identity: &scarab_identity::ProviderIdentity) -> [u8; 32] {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    for part in [
        "identity.merge",
        from,
        identity.provider.as_str(),
        identity.external_id.as_str(),
    ] {
        h.update((part.len() as u32).to_be_bytes());
        h.update(part.as_bytes());
    }
    h.finalize().into()
}

/// The callback found that the sign-in is the only one of `from`, who holds
/// passkeys: mint a `merge` challenge for this session that only a passkey
/// of `from` can answer, and return its id. `Err` is the reason shown to
/// the person when no such passkey can answer.
async fn start_identity_merge(
    st: &AppState,
    sid: &str,
    into: &str,
    from: &str,
    identity: &scarab_identity::ProviderIdentity,
    now: i64,
) -> Result<String, String> {
    let Some(svc) = st.step_up.service() else {
        return Err(format!(
            "that {} account is the only sign-in of `{from}`, which holds passkeys; merging it \
             needs one of them, and passkeys are off on this server, so an admin must merge it",
            identity.provider
        ));
    };
    let usable = svc
        .usable_passkeys(from)
        .await
        .map_err(|_| format!("could not read `{from}`'s passkeys; try the link again"))?;
    if usable.is_empty() {
        return Err(format!(
            "`{from}` holds passkeys that can no longer be used (suspected clones); an Owner \
             must reset them before it can be merged into you"
        ));
    }
    let pending = PendingMerge {
        from: from.to_string(),
        identity: identity.clone(),
    };
    let (row, _) = svc
        .mint_challenge(
            into,
            &session_hash(sid),
            scarab_identity::ChallengePurpose::Merge,
            Some(merge_digest(from, identity)),
            None,
            None,
            serde_json::to_value(&pending).ok(),
            now,
        )
        .await
        .map_err(|_| "could not start the merge; try the link again".to_string())?;
    Ok(row.id)
}

/// A merge waiting for a passkey of the Principal it folds in.
#[derive(Debug, Serialize, ToSchema)]
pub struct IdentityMergeDto {
    pub id: String,
    /// The Principal that would be folded into the caller.
    pub from: String,
    /// The sign-in that proved it: its provider and handle.
    pub provider: String,
    pub handle: String,
    /// How many usable passkeys `from` holds; one of them must answer.
    pub passkeys: usize,
    /// `PublicKeyCredentialRequestOptionsJSON`, allowing only `from`'s
    /// passkeys.
    #[schema(value_type = Object)]
    pub public_key: serde_json::Value,
    pub expires_at: i64,
}

/// The pending merge `id` of this session.
async fn pending_merge(
    st: &AppState,
    headers: &HeaderMap,
    id: &str,
) -> Result<(scarab_identity::WebauthnChallenge, PendingMerge), ApiError> {
    let svc = crate::api::step_up::ceremony::service(&st.step_up)?;
    let (caller, facts) =
        crate::api::step_up::ceremony::browser_session(st, &st.step_up, headers, Action::Read)
            .await?;
    let now = st.clock.now().await.0;
    let row = svc
        .peek_challenge(id, &facts.id_hash, now)
        .await?
        .filter(|r| {
            r.purpose == scarab_identity::ChallengePurpose::Merge
                && r.principal == caller.principal.subject
        })
        .ok_or(ApiError::NotFound)?;
    let pending = row
        .summary
        .clone()
        .and_then(|v| serde_json::from_value::<PendingMerge>(v).ok())
        .ok_or(ApiError::NotFound)?;
    Ok((row, pending))
}

/// A merge started by an identity link that folds in a Principal holding
/// passkeys (ADR-0079 §2): who it folds in, and the WebAuthn options that
/// only that Principal's passkeys can answer. 404 once used or expired.
#[utoipa::path(
    get,
    path = "/v1/me/identities/merges/{id}",
    params(("id" = String, Path, description = "the merge id from the link callback")),
    summary = "A merge waiting for the merged account's passkey",
    responses(
        (status = 200, body = IdentityMergeDto),
        (status = 403, description = "not a browser session"),
        (status = 404, description = "no such pending merge in this session, used, or expired")
    )
)]
pub(crate) async fn identity_merge(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<IdentityMergeDto>, ApiError> {
    let svc = crate::api::step_up::ceremony::service(&st.step_up)?;
    let (row, pending) = pending_merge(&st, &headers, &id).await?;
    let passkeys = svc.usable_passkeys(&pending.from).await?;
    let sent = step_up::sent_challenge(&row).ok_or(ApiError::NotFound)?;
    Ok(Json(IdentityMergeDto {
        id: row.id.clone(),
        from: pending.from,
        provider: pending.identity.provider,
        handle: pending.identity.handle,
        passkeys: passkeys.len(),
        public_key: svc.assertion_options(&sent, &passkeys),
        expires_at: row.expires_at,
    }))
}

/// `POST /v1/me/identities/merges/{id}` body.
#[derive(Debug, Deserialize, ToSchema)]
pub struct ConfirmIdentityMergeRequest {
    /// The browser's `AuthenticationResponseJSON`, from a passkey of the
    /// Principal being merged in.
    #[schema(value_type = Object)]
    pub credential: serde_json::Value,
}

/// What a confirmed merge did.
#[derive(Debug, Serialize, ToSchema)]
pub struct IdentityMergedDto {
    /// The Principal folded into the caller; `null` when the sign-in was
    /// attached without a merge (its Principal let go of it since the link
    /// started) or already was the caller's.
    pub merged: Option<String>,
    /// How many of its passkeys the merge deleted.
    pub removed_passkeys: usize,
}

/// Confirm merge `id` with a passkey of the Principal it folds in (ADR-0079
/// §2). The challenge is spent before the assertion is checked. On success
/// the Principal is folded into the caller and its passkeys are deleted
/// (§3).
#[utoipa::path(
    post,
    path = "/v1/me/identities/merges/{id}",
    params(("id" = String, Path, description = "the merge id from the link callback")),
    request_body = ConfirmIdentityMergeRequest,
    summary = "Confirm a merge with the merged account's passkey",
    responses(
        (status = 200, body = IdentityMergedDto),
        (status = 400, description = "the merge is unknown, used, expired or another session's, or the passkey is not one of the merged account's (`code` names the check)"),
        (status = 403, description = "not a browser session"),
        (status = 409, description = "the sign-in or the merged account changed since the merge was started"),
        (status = 422, description = "a field of the body is missing, or has the wrong type")
    )
)]
pub(crate) async fn confirm_identity_merge(
    State(st): State<AppState>,
    guard: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ConfirmIdentityMergeRequest>,
) -> Result<Json<IdentityMergedDto>, ApiError> {
    let svc = crate::api::step_up::ceremony::service(&st.step_up)?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    let (caller, facts) =
        crate::api::step_up::ceremony::browser_session(&st, &st.step_up, &headers, Action::Write)
            .await?;
    let now = st.clock.now().await.0;
    let actor = step_up::Actor::of(&caller);
    let (row, sent) = svc
        .take_challenge(
            &id,
            &actor,
            &facts,
            &[scarab_identity::ChallengePurpose::Merge],
            now,
        )
        .await?;
    let pending = row
        .summary
        .and_then(|v| serde_json::from_value::<PendingMerge>(v).ok())
        .ok_or(ApiError::NotFound)?;
    let passkey = svc
        .verify_assertion_of(&actor, &facts, &pending.from, &sent, req.credential, now)
        .await?;
    let sid = facts.id.0.clone();
    let linked = store
        .link(
            &caller.principal.subject,
            &pending.identity,
            now,
            &scarab_identity::FoldedPasskey::Proven(passkey.id),
        )
        .await;
    if matches!(
        linked,
        Ok(scarab_identity::LinkOutcome::Merged { .. }
            | scarab_identity::LinkOutcome::Attached
            | scarab_identity::LinkOutcome::AlreadyLinked)
    ) {
        record_linked_memberships(&st, &caller.principal.subject, &pending.identity).await;
    }
    match linked {
        Ok(scarab_identity::LinkOutcome::Merged {
            from,
            from_handle,
            removed_passkeys,
        }) => {
            record_removed_passkeys(
                &st,
                &caller.principal.subject,
                &from,
                &removed_passkeys,
                &sid,
                now,
            )
            .await;
            if let Some(Extension(guard)) = &guard {
                guard.name_target(&from);
            }
            Ok(Json(IdentityMergedDto {
                merged: Some(from_handle),
                removed_passkeys: removed_passkeys.len(),
            }))
        }
        // The folded Principal let go of the sign-in since the callback: the
        // link attached it (committed), or it already was the caller's.
        // Either way the sign-in is the caller's now (git-bug 1a81c63).
        Ok(
            outcome @ (scarab_identity::LinkOutcome::Attached
            | scarab_identity::LinkOutcome::AlreadyLinked),
        ) => {
            if let Some(Extension(guard)) = &guard {
                if outcome == scarab_identity::LinkOutcome::AlreadyLinked {
                    guard.unchanged("the sign-in is the caller's already");
                }
                guard.name_target(&pending.identity.provider);
            }
            Ok(Json(IdentityMergedDto {
                merged: None,
                removed_passkeys: 0,
            }))
        }
        Ok(scarab_identity::LinkOutcome::NeedsFoldedPasskey { from_handle, .. }) => {
            Err(ApiError::Conflict(format!(
                "that passkey no longer belongs to `{from_handle}`; start the link again"
            )))
        }
        Err(scarab_identity::IdentityError::Conflict(why)) => Err(ApiError::Conflict(why)),
        Err(e) => Err(ApiError::from(e)),
    }
}

/// The org memberships `identity` proves, recorded once a merge confirmed
/// with a passkey has committed. The access token of the link's round-trip
/// was not kept (a pending merge stores only the identity), so GitHub is
/// asked with the installation tokens and a Forgejo org keeps its rows.
async fn record_linked_memberships(
    st: &AppState,
    principal: &str,
    identity: &scarab_identity::ProviderIdentity,
) {
    let Ok(provider) = st.oauth_provider(&identity.provider) else {
        return;
    };
    provider
        .record_memberships(
            &oauth::ProvenIdentity::without_token(identity.clone()),
            principal,
        )
        .await;
}

/// Percent-encode a query value (everything but RFC 3986 unreserved).
fn query_escape(v: &str) -> String {
    v.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Unlink the signed-in Principal's account on `provider` (ADR-0069 §6).
/// The roles imported through that account go with it, in the store's
/// transaction. Refuses (409) to remove the last way to sign in: what
/// remains must hold an account on a provider people sign in with (a
/// link-only account does not count). A refused unlink changes nothing.
#[utoipa::path(delete, path = "/v1/me/identities/{provider}", params(("provider" = String, Path, description = "the provider of the account")), summary = "Unlink a sign-in account", responses((status = 204, description = "unlinked"), (status = 409, description = "not linked, or the only way to sign in")))]
pub(crate) async fn unlink_identity(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(provider): Path<String>,
) -> Result<StatusCode, ApiError> {
    let (_, principal) = link_session(&st, &headers, Action::Write).await?;
    let store = st.identities.as_ref().ok_or(ApiError::NotFound)?;
    // Empty when no OAuth provider is configured (dev): then every unlink is
    // refused, which is the safe answer for a rule about who can sign in.
    let keep_one_of = st.sign_in_provider_ids();
    // The store decides and drops the imported roles in one transaction.
    match store
        .unlink(&principal.subject, &provider, &keep_one_of)
        .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(scarab_identity::IdentityError::Conflict(why)) => Err(ApiError::Conflict(why)),
        Err(e) => Err(ApiError::from(e)),
    }
}
