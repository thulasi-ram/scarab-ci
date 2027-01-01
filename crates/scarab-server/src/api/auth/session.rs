//! A browser session as the sign-in and identity-link flows both need it:
//! minting one, its cookies, and the OAuth callback URL they share.

use axum::http::HeaderMap;
use scarab_identity::{Principal, Session};
use uuid::Uuid;

use crate::state::AppState;

/// Mint a fresh [`Session`] (opaque id + CSRF token) that lasts `ttl_ms`
/// ([`CredentialLimits`](crate::base::config::CredentialLimits)), stamped with
/// when the login completed and how (ADR-0073 §2): `login_kind` is
/// [`scarab_identity::LoginKind::Browser`] for the OAuth callback and
/// [`scarab_identity::LoginKind::Api`] for the API/CLI exchange — only a
/// fresh browser login may enroll a first passkey.
///
/// Returns the CSRF token beside the session: the session keeps only its hash
/// (git-bug 51d6bcb), so this is the one place the plaintext exists — for the
/// cookie and the login response.
pub(crate) fn mint_session(
    principal: Principal,
    now_ms: i64,
    login_kind: scarab_identity::LoginKind,
    ttl_ms: i64,
) -> (Session, String) {
    let csrf = Uuid::new_v4().to_string();
    let session = Session {
        id: Uuid::new_v4().to_string(),
        principal,
        expires_at: now_ms + ttl_ms,
        csrf_hash: scarab_identity::csrf_hash(&csrf),
        created_at: now_ms,
        login_kind,
    };
    (session, csrf)
}

/// `principal`, whom a provider just signed in, with the global roles a new
/// session stores. Where signing in gives no role the session holds none, so a
/// server that does not know the setting reads none from it either.
pub(crate) fn signed_in(st: &AppState, mut principal: Principal) -> Principal {
    if !st.oauth_providers.is_empty() {
        principal.roles = st.sign_in_reads.of_a_reader(principal.roles);
    }
    principal
}

/// Append the login cookies (ADR-0049), which the browser drops when the
/// session ends: the session cookie is `HttpOnly` +
/// `Secure` + `SameSite=Lax` (script-unreadable); the CSRF cookie is
/// deliberately script-READABLE — the UI double-submits it as `x-csrf-token`,
/// which a cross-site attacker cannot do.
pub(crate) fn set_session_cookies(headers: &mut HeaderMap, session: &Session, csrf: &str) {
    let max_age = (session.expires_at - session.created_at) / 1000;
    for cookie in [
        format!(
            "scarab_session={}; HttpOnly; Secure; Path=/; SameSite=Lax; Max-Age={max_age}",
            session.id
        ),
        format!("scarab_csrf={csrf}; Secure; Path=/; SameSite=Lax; Max-Age={max_age}"),
    ] {
        if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
            headers.append(axum::http::header::SET_COOKIE, v);
        }
    }
}

/// The one registered callback every provider and every flow (sign-in and
/// link) returns to. The authorize redirect and the token exchange must carry
/// it byte-for-byte alike (RFC 6749 §4.1.3), so both build it here.
pub(crate) fn oauth_callback_url(st: &AppState) -> String {
    format!("{}/v1/auth/callback", st.ui_url())
}

/// Where a login started on another loopback name than the UI URL's must go
/// first. The flow cookie is set on the host the login started on and the
/// provider returns to the UI URL's host: a login begun at
/// `http://127.0.0.1:8080` with the UI URL `http://localhost:8080` would
/// reach the callback without its cookie and fail. So such a login is sent
/// to the same path on the UI URL before anything is minted.
///
/// Only between loopback names, and only when the host NAMES differ: a
/// proxy that rewrites `Host` to an internal name never gets a redirect
/// (no loop), and the redirect's own request matches by name.
pub(crate) fn loopback_login_detour(
    st: &AppState,
    headers: &HeaderMap,
    uri: &axum::http::Uri,
) -> Option<String> {
    fn host_name(authority: &str) -> String {
        let a = authority.trim().to_ascii_lowercase();
        match a.strip_prefix('[') {
            Some(v6) => format!("[{}]", v6.split(']').next().unwrap_or_default()),
            None => a.split(':').next().unwrap_or_default().to_string(),
        }
    }
    fn loopback(name: &str) -> bool {
        matches!(name, "localhost" | "127.0.0.1" | "[::1]")
    }
    let ui = st.ui_url();
    let ui_host = host_name(ui.split_once("://")?.1.split(['/', '?', '#']).next()?);
    let req_host = host_name(headers.get(axum::http::header::HOST)?.to_str().ok()?);
    if req_host == ui_host || !loopback(&req_host) || !loopback(&ui_host) {
        return None;
    }
    Some(match uri.query() {
        Some(q) => format!("{ui}/v1/auth/login?{q}"),
        None => format!("{ui}/v1/auth/login"),
    })
}
