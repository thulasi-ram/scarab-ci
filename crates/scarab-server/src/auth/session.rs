//! How a request presents a session: the session id (Bearer header or
//! cookie), the CSRF token beside a cookie, and the hash a session is keyed
//! by where its id must not be stored.

use axum::http::HeaderMap;

/// Extract a session id from `Authorization: Bearer <id>` or a
/// `scarab_session=<id>` cookie.
pub(crate) fn session_id(headers: &HeaderMap) -> Option<(String, AuthVia)> {
    if let Some(tok) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return Some((tok.to_string(), AuthVia::Bearer));
    }
    cookie_value(headers, "scarab_session").map(|v| (v, AuthVia::Cookie))
}

/// The value of cookie `name`, if present.
pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie = headers.get("cookie").and_then(|v| v.to_str().ok())?;
    cookie
        .split(';')
        .filter_map(|p| p.trim().strip_prefix(&format!("{name}=")))
        .map(str::to_string)
        .next()
}

/// The prefix of the `Sec-WebSocket-Protocol` entry that carries a browser's
/// CSRF token on a WebSocket handshake: `scarab.csrf.<token>`.
pub const WS_CSRF_PROTOCOL_PREFIX: &str = "scarab.csrf.";

/// The CSRF token a cookie request presents: the `x-csrf-token` header, or on
/// a WebSocket handshake, which cannot carry custom headers from a browser,
/// a `scarab.csrf.<token>` entry of `Sec-WebSocket-Protocol`. A cross-site
/// page can set neither: it cannot read the token, and a page sets the
/// subprotocol list only through the WebSocket API with values it knows.
pub(crate) fn presented_csrf(headers: &HeaderMap) -> Option<&str> {
    if let Some(v) = headers.get("x-csrf-token") {
        return v.to_str().ok();
    }
    let websocket = headers
        .get(axum::http::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    if !websocket {
        return None;
    }
    headers
        .get_all(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .find_map(|p| p.trim().strip_prefix(WS_CSRF_PROTOCOL_PREFIX))
}

/// The hex SHA-256 of a session id — what a link flow's state cookie carries
/// (ADR-0069 §6) instead of the session id itself.
pub(crate) fn session_hash(sid: &str) -> String {
    scarab_identity::api_token_hash(sid)
}

/// How a request presented its session — Bearer carries the credential
/// explicitly (API/CLI); Cookie rides ambiently on browser requests and
/// therefore needs CSRF proof on mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthVia {
    Bearer,
    Cookie,
}
