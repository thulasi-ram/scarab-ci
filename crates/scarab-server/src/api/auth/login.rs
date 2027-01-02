//! Signing in and out: the dev login, the OAuth redirect and callback, and
//! the list of sign-in providers.

use axum::extract::State;
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_identity::{IdentityError, LoginKind, SignInRefusal, SignInVia};

use crate::api::auth::identities::link_callback;
use crate::api::auth::session::{
    loopback_login_detour, mint_session, oauth_callback_url, set_session_cookies, signed_in,
};
use crate::auth::session::{cookie_value, session_id};
use crate::base::error::ApiError;
use crate::base::oauth;
use crate::state::AppState;

/// `POST /v1/auth/login` body: an OAuth/OIDC credential (e.g. a GitHub code).
#[derive(Debug, Deserialize, ToSchema)]
pub struct LoginRequest {
    pub credential: String,
    /// PKCE (RFC 7636) verifier, for an API/CLI client that ran its OWN
    /// authorize redirect and therefore holds one. Absent
    /// = the pre-PKCE API shape, still accepted: this path never had a
    /// server-side browser flow to carry a verifier through.
    #[serde(default)]
    pub code_verifier: Option<String>,
    /// Which login provider issued `credential` — a provider id
    /// from `GET /v1/auth/providers`. Absent = the default provider.
    #[serde(default)]
    pub provider: Option<String>,
    /// The `redirect_uri` the client's own authorize request used, replayed
    /// at the token endpoint (RFC 6749 §4.1.3 — strict providers such as
    /// Authentik refuse the exchange without it).
    #[serde(default)]
    pub redirect_uri: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LoginResponse {
    pub session: String,
    /// The Principal's id.
    pub subject: String,
    /// The Principal's handle: what people read.
    pub handle: String,
    /// The session's CSRF token — browsers echo it in `x-csrf-token` on every
    /// mutation (also delivered as the readable `scarab_csrf` cookie).
    pub csrf: String,
}

/// Record a sign-in refused for `reason`. Its provider is kept only when it
/// names a configured one: the callback reads it from a cookie the caller can
/// write.
async fn record_refused(
    st: &AppState,
    reason: SignInRefusal,
    via: SignInVia<'_>,
    login_kind: LoginKind,
) {
    let Some(sign_ins) = &st.sign_ins else { return };
    let configured = SignInVia {
        provider: via
            .provider
            .and_then(|id| st.oauth_provider(id).ok())
            .map(|p| p.provider_id()),
        ..via
    };
    let now = st.clock.now().await.0;
    sign_ins.refused(reason, configured, login_kind, now).await;
}

/// The answer to a sign-in whose code did not get a person, once recorded.
async fn refused_exchange(
    st: &AppState,
    error: &IdentityError,
    via: SignInVia<'_>,
    login_kind: LoginKind,
) -> ApiError {
    record_refused(st, SignInRefusal::of(error), via, login_kind).await;
    match error {
        IdentityError::AccessRemoved => ApiError::Denied(ACCESS_REMOVED.into()),
        _ => ApiError::Unauthorized,
    }
}

/// What a person whose access was removed is told. They proved who they are, so
/// it tells nobody else anything.
const ACCESS_REMOVED: &str = "Your access to this Scarab was removed. Ask an Owner.";

/// The answer when the session of somebody who got through the exchange was not
/// stored: their access was removed in between, or the store failed.
async fn not_started(
    st: &AppState,
    error: IdentityError,
    via: SignInVia<'_>,
    login_kind: LoginKind,
) -> ApiError {
    if matches!(error, IdentityError::AccessRemoved) {
        return refused_exchange(st, &error, via, login_kind).await;
    }
    tracing::warn!(%error, "sign-in: could not store the new session");
    ApiError::Unauthorized
}

/// `refused` for a browser on its way back from the provider: whoever was
/// removed lands on the sign-in page, which says so.
fn refused_in_browser(refused: ApiError) -> Result<Response, ApiError> {
    if !matches!(&refused, ApiError::Denied(said) if said == ACCESS_REMOVED) {
        return Err(refused);
    }
    Ok((
        StatusCode::FOUND,
        [
            (axum::http::header::LOCATION, "/?sign_in=access_removed"),
            (axum::http::header::SET_COOKIE, SPENT_STATE_COOKIE),
        ],
    )
        .into_response())
}

/// Clears the one-shot state cookie of a login.
const SPENT_STATE_COOKIE: &str =
    "scarab_oauth_state=; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=0";

/// The provider `named` signs people in through ([`AppState::sign_in_provider`]).
/// Naming a link-only one is a refused sign-in, `from` that client address.
async fn provider_to_sign_in_with<'s>(
    st: &'s AppState,
    named: Option<&str>,
    from: Option<&str>,
    login_kind: LoginKind,
) -> Result<Option<&'s std::sync::Arc<oauth::OAuthAuthenticator>>, ApiError> {
    let found = st.sign_in_provider(named);
    let link_only = |id: &str| st.oauth_provider(id).is_ok_and(|p| !p.login());
    if found.is_err() && named.is_some_and(link_only) {
        let via = SignInVia {
            provider: named,
            client_address: from,
        };
        record_refused(st, SignInRefusal::LinkOnlyProvider, via, login_kind).await;
    }
    found
}

/// Exchange an OAuth/OIDC credential for a Scarab session (ADR-0010, 0032):
/// authenticate to a forge-agnostic [`Principal`], mint a server-side
/// [`Session`], and return its id (also set as an httpOnly cookie).
#[utoipa::path(post, path = "/v1/auth/login", summary = "Exchange an OAuth credential for a session (API/CLI)", request_body = LoginRequest, responses((status = 200, body = LoginResponse), (status = 401, description = "bad credential"), (status = 403, description = "the person's access to this Scarab was removed"), (status = 404, description = "login not configured"), (status = 422, description = "a field of the body is missing, or has the wrong type")))]
pub(crate) async fn login(
    State(st): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(req): Json<LoginRequest>,
) -> Result<Response, ApiError> {
    let (Some(auth), Some(sessions)) = (st.auth.as_ref(), st.sessions.as_ref()) else {
        return Err(ApiError::NotFound); // login not configured
    };
    let from = st.client_addresses.to_record(&headers, &extensions);
    let from = from.as_deref();
    // A client that carries a verifier gets it replayed at the token endpoint;
    // otherwise this is exactly the pre-PKCE port call.
    let verifier = req.code_verifier.as_deref().filter(|v| !v.is_empty());
    let redirect_uri = req.redirect_uri.as_deref().filter(|r| !r.is_empty());
    // A named provider exchanges through itself (a link-only one is
    // refused). Unnamed: the default sign-in provider, refusing the
    // ambiguity when several are configured and none is the default; with
    // no verifier or redirect that is the port-level `auth`, which the
    // composition root wires to the default sign-in provider (and whose
    // `exchange` refuses a link-only provider in any case).
    let named = req.provider.as_deref().filter(|p| !p.is_empty());
    let oauth = provider_to_sign_in_with(&st, named, from, LoginKind::Api).await?;
    let exchanged = match oauth {
        None if named.is_some() => return Err(ApiError::NotFound),
        Some(oauth) if named.is_some() || verifier.is_some() || redirect_uri.is_some() => {
            oauth
                .exchange(&req.credential, redirect_uri, verifier, None)
                .await
        }
        _ => auth.authenticate(&req.credential).await,
    };
    let via = SignInVia {
        provider: oauth.map(|p| p.provider_id()),
        client_address: from,
    };
    let principal = match exchanged {
        Ok(principal) => principal,
        Err(e) => {
            tracing::warn!(error = %e, "API login: credential exchange failed");
            return Err(refused_exchange(&st, &e, via, LoginKind::Api).await);
        }
    };
    let principal = signed_in(&st, principal);
    let now = st.clock.now().await.0;
    // An API/CLI exchange: never a fresh browser login (ADR-0073 §2), even
    // though it also sets the browser cookies.
    let (session, csrf) = mint_session(
        principal.clone(),
        now,
        LoginKind::Api,
        st.credential_limits.session_ms(),
    );
    if let Err(e) = sessions.put(&session, via).await {
        return Err(not_started(&st, e, via, LoginKind::Api).await);
    }

    let mut resp = (
        StatusCode::OK,
        Json(LoginResponse {
            session: session.id.clone(),
            handle: principal.handle().to_string(),
            subject: principal.subject,
            csrf: csrf.clone(),
        }),
    )
        .into_response();
    set_session_cookies(resp.headers_mut(), &session, &csrf);
    Ok(resp)
}

/// `GET /v1/auth/login` (ADR-0049): begin the browser OAuth flow — mint the
/// login secrets (`state` + PKCE verifier + OIDC nonce), keep them in one
/// HttpOnly cookie (10 min), and redirect to the provider's authorize endpoint
/// with the `state` echo and the S256 `code_challenge`.
#[utoipa::path(get, path = "/v1/auth/login", summary = "Begin the browser OAuth flow", params(("provider" = Option<String>, Query, description = "login provider id; default = the only, or the unqualified_ids, sign-in provider; a link-only provider is refused"), ("next" = Option<String>, Query, description = "a relative path to land on after the callback; default `/`")), responses((status = 302, description = "redirect to the provider with a state cookie"), (status = 400, description = "unknown or link-only provider, several and none named, or a `next` that is not a relative path"), (status = 404, description = "OAuth not configured")))]
pub(crate) async fn oauth_login_redirect(
    State(st): State<AppState>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let Some(provider) = st.sign_in_provider(q.get("provider").map(String::as_str))? else {
        return Err(ApiError::NotFound);
    };
    if let Some(location) = loopback_login_detour(&st, &headers, &uri) {
        let mut resp = (StatusCode::FOUND, ()).into_response();
        if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
            resp.headers_mut().insert(axum::http::header::LOCATION, v);
        }
        return Ok(resp);
    }
    // The provider rides in the state cookie, so every provider shares the one
    // registered callback URL (ADR-0069).
    // `?next=` (ADR-0073 §10): where the browser lands after the callback —
    // e.g. `scarab security setup` sends a fresh login straight to passkey
    // enrollment. Only a same-origin relative path is kept; anything else
    // is refused rather than silently dropped.
    let next = match q.get("next").filter(|n| !n.is_empty()) {
        Some(n) => oauth::safe_next(n)
            .ok_or_else(|| ApiError::BadRequest("`next` must be a relative path".into()))?,
        None => "",
    };
    let flow = oauth::LoginFlow::generate()
        .for_provider(provider.provider_id())
        .with_next(next);
    let location = provider.authorize_redirect(&oauth_callback_url(&st), &flow);
    let mut resp = (StatusCode::FOUND, ()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    }
    // The verifier never leaves the server except in this HttpOnly cookie —
    // that is what makes the challenge on the redirect worth anything.
    let cookie = format!(
        "scarab_oauth_state={}; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=600",
        flow.to_cookie()
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    Ok(resp)
}

/// `GET /v1/auth/callback?code&state` (ADR-0049): finish the browser OAuth
/// flow — verify the `state` echo against the cookie, exchange the code for a
/// [`Principal`], mint the PG session + CSRF token, and land on `/`.
#[utoipa::path(get, path = "/v1/auth/callback", params(("code" = Option<String>, Query, description = "what the login provider gave"), ("state" = Option<String>, Query, description = "what the login was started with")), summary = "Finish the browser OAuth flow", responses((status = 302, description = "session + CSRF cookies set; redirect to the login's `next`, else /. A person whose access was removed gets no session and is sent to `/?sign_in=access_removed`"), (status = 401, description = "state mismatch or bad code"), (status = 404, description = "login not configured")))]
pub(crate) async fn oauth_callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (Some(auth), Some(sessions)) = (st.auth.as_ref(), st.sessions.as_ref()) else {
        return Err(ApiError::NotFound);
    };
    // The state cookie proves THIS browser started the flow (login-CSRF guard)
    // and carries the flow's PKCE verifier + expected nonce.
    let flow = cookie_value(&headers, "scarab_oauth_state")
        .as_deref()
        .and_then(oauth::LoginFlow::from_cookie);
    // Someone who links an account is signed in already: what is refused then
    // is no sign-in.
    let linking = flow.as_ref().is_some_and(|f| !f.link.is_empty());
    let from = st.client_addresses.to_record(&headers, &extensions);
    let from = from.as_deref();
    let via = SignInVia {
        provider: flow.as_ref().map(|f| f.provider.as_str()),
        client_address: from,
    };
    let server = &st;
    let refused = move |reason: SignInRefusal| async move {
        if !linking {
            record_refused(server, reason, via, LoginKind::Browser).await;
        }
        ApiError::Unauthorized
    };
    let (Some(code), Some(state)) = (q.get("code"), q.get("state")) else {
        if q.contains_key("error") {
            refused(SignInRefusal::ProviderDenied).await;
        }
        return Err(ApiError::BadRequest("missing code/state".into()));
    };
    let Some(flow) = &flow else {
        tracing::warn!("OAuth callback: no valid scarab_oauth_state cookie (expired, blocked, or a different browser)");
        return Err(refused(SignInRefusal::NoLoginStarted).await);
    };
    if flow.state != *state {
        tracing::warn!(provider = %flow.provider, "OAuth callback: state does not match the login cookie");
        return Err(refused(SignInRefusal::StateMismatch).await);
    }
    if !flow.link.is_empty() {
        return link_callback(&st, &headers, flow, code).await;
    }
    // The OAuth provider is the one that can honour PKCE/nonce; a non-OAuth
    // authenticator (dev fakes) still goes through the port unchanged. A
    // flow naming a link-only provider with no link is refused here, before
    // the code is sent anywhere.
    let oauth =
        provider_to_sign_in_with(&st, Some(flow.provider.as_str()), from, LoginKind::Browser)
            .await?;
    let via = SignInVia {
        provider: oauth.map(|p| p.provider_id()),
        client_address: from,
    };
    let exchanged = match oauth {
        Some(oauth) => {
            let redirect_uri = oauth_callback_url(&st);
            oauth
                .exchange(code, Some(&redirect_uri), flow.verifier(), flow.nonce())
                .await
        }
        None => auth.authenticate(code).await,
    };
    let principal = match exchanged {
        Ok(principal) => principal,
        Err(e) => {
            tracing::warn!(provider = %flow.provider, error = %e, "OAuth callback: code exchange failed");
            let refused = refused_exchange(&st, &e, via, LoginKind::Browser).await;
            return refused_in_browser(refused);
        }
    };
    let principal = signed_in(&st, principal);
    let now = st.clock.now().await.0;
    let (session, csrf) = mint_session(
        principal,
        now,
        LoginKind::Browser,
        st.credential_limits.session_ms(),
    );
    if let Err(e) = sessions.put(&session, via).await {
        let refused = not_started(&st, e, via, LoginKind::Browser).await;
        return refused_in_browser(refused);
    }

    // Land where the login was started for (`?next=` on `GET
    // /v1/auth/login`, validated twice: when set and here), else `/`.
    let landing = oauth::safe_next(&flow.next).unwrap_or("/");
    let mut resp = (StatusCode::FOUND, ()).into_response();
    if let Ok(v) = axum::http::HeaderValue::from_str(landing) {
        resp.headers_mut().insert(axum::http::header::LOCATION, v);
    } else {
        resp.headers_mut().insert(
            axum::http::header::LOCATION,
            axum::http::HeaderValue::from_static("/"),
        );
    }
    set_session_cookies(resp.headers_mut(), &session, &csrf);
    // The one-shot state cookie is spent.
    resp.headers_mut().append(
        axum::http::header::SET_COOKIE,
        axum::http::HeaderValue::from_static(SPENT_STATE_COOKIE),
    );
    Ok(resp)
}

/// One login provider, as the login page and the account links offer it.
#[derive(Debug, Serialize, ToSchema)]
pub struct AuthProviderDto {
    /// Pass as `provider` to `GET`/`POST /v1/auth/login` (when `login`) or
    /// `POST /v1/me/identities/link`.
    pub id: String,
    /// The button label.
    pub name: String,
    /// The one used when a login names none. Never a link-only provider.
    pub default: bool,
    /// Whether people sign in with it. `false` = link-only: an account on
    /// it can be linked under Account settings, never signed in with.
    pub login: bool,
}

/// `GET /v1/auth/providers` (ADR-0069): the configured login providers, for
/// the login page and the account links. Unauthenticated by necessity — it
/// is what you see before you have signed in — and it carries nothing
/// secret.
#[utoipa::path(get, path = "/v1/auth/providers", summary = "List login providers", responses((status = 200, body = [AuthProviderDto])))]
pub(crate) async fn auth_providers(State(st): State<AppState>) -> Json<Vec<AuthProviderDto>> {
    let default = st
        .sign_in_provider(None)
        .ok()
        .flatten()
        .map(|p| p.provider_id().to_string());
    Json(
        st.oauth_providers
            .iter()
            .map(|p| AuthProviderDto {
                id: p.provider_id().to_string(),
                name: p.name().to_string(),
                default: default.as_deref() == Some(p.provider_id()),
                login: p.login(),
            })
            .collect(),
    )
}

/// What the operator wants on the sign-in page.
#[derive(Debug, Serialize, ToSchema)]
pub struct SignInPageDto {
    /// The `https` address of the company's own privacy notice, for a link.
    /// Absent: show none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy_notice_url: Option<String>,
}

/// What the operator put on the sign-in page. Readable before anybody signs
/// in, like the list of providers.
#[utoipa::path(get, path = "/v1/auth/sign-in-page", summary = "What the operator put on the sign-in page", responses((status = 200, body = SignInPageDto)))]
pub(crate) async fn sign_in_page(State(st): State<AppState>) -> Json<SignInPageDto> {
    Json(SignInPageDto {
        privacy_notice_url: st.privacy_notice_url.clone(),
    })
}

/// `POST /v1/auth/logout` (ADR-0049): revoke the presented session server-side
/// and expire the browser cookies. Exempt from the CSRF guard by design — the
/// worst a forged logout achieves is logging the victim out.
#[utoipa::path(post, path = "/v1/auth/logout", summary = "Revoke the session", responses((status = 204, description = "session revoked; cookies expired"), (status = 404, description = "login not configured")))]
pub(crate) async fn logout(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Some(sessions) = st.sessions.as_ref() else {
        return Err(ApiError::NotFound);
    };
    if let Some((sid, _)) = session_id(&headers) {
        let now = st.clock.now().await.0;
        sessions
            .delete(&sid, now)
            .await
            .map_err(|_| ApiError::Unauthorized)?;
    }
    let mut resp = StatusCode::NO_CONTENT.into_response();
    for cookie in [
        "scarab_session=; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age=0",
        "scarab_csrf=; Secure; Path=/; SameSite=Lax; Max-Age=0",
    ] {
        if let Ok(v) = axum::http::HeaderValue::from_str(cookie) {
            resp.headers_mut().append(axum::http::header::SET_COOKIE, v);
        }
    }
    Ok(resp)
}
