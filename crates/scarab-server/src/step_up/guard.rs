//! What the step-up guard reads (ADR-0073 §3): the route table, one
//! [`RouteEntry`] per registered (method, path) with its [`Op`], and a
//! request's canonical form, which its digest is taken over. The middleware
//! itself is `api::step_up::guard`.

use axum::extract::Request;
use axum::http::Method;
use serde_json::Value;

use super::ops::{self, Access, Op};
use crate::auth::access_log::{RequestId, SensitiveRead};
use crate::base::error::ApiError;

/// A route's body check, run by the guard before a crown jewel asks for a
/// passkey: `crate::base::error::check_body` for the handler's body type.
pub type BodyCheck = fn(&[u8]) -> Result<(), ApiError>;

/// A route's query check, run by the guard before a crown jewel asks for a
/// passkey: `crate::base::error::check_query` for the handler's query type.
pub type QueryCheck = fn(&axum::http::Uri) -> Result<(), ApiError>;

/// One registered (method, path) and how it is governed: the guard's lookup
/// record. `crate::serve::routes` fills the table, one entry per route it registers.
#[derive(Debug, Clone)]
pub struct RouteEntry {
    pub method: Method,
    /// The axum path pattern (`/v1/orgs/{org}/bindings`) — what
    /// `MatchedPath` reports for a request.
    pub path: &'static str,
    pub op: &'static Op,
    /// Set for a crown jewel whose handler reads a strict body: a body it
    /// would refuse is 400 before any passkey is asked for.
    pub body_check: Option<BodyCheck>,
    /// Set for a crown jewel whose handler reads a strict query: a query it
    /// would refuse is 400 before any passkey is asked for.
    pub query_check: Option<QueryCheck>,
    /// The body is not the caller's text for Scarab to store: a file, a
    /// forge's delivery, a plugin's call, text that is only compared, or
    /// results whose handler replaces what cannot be stored. A NUL in it is not
    /// refused.
    pub raw_body: bool,
}

/// The body limit the guard buffers within: axum's default
/// `DefaultBodyLimit` (2 MiB), which the handlers' extractors apply too.
pub const GUARD_BODY_LIMIT: usize = 2 * 1024 * 1024;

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

/// The path parameters of `path` under axum pattern `pattern`, decoded.
pub(crate) fn path_params(pattern: &str, path: &str) -> Vec<(String, String)> {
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

/// What the access log says of `req` on the route `entry`, if reading it is
/// sensitive ([`Access`]). `client_address` is the one to write down, if any.
pub(crate) fn sensitive_read(
    entry: &RouteEntry,
    req: &Request,
    client_address: Option<String>,
) -> Option<SensitiveRead> {
    if entry.op.access != Access::Sensitive {
        return None;
    }
    Some(SensitiveRead {
        op: entry.op.id,
        route: entry.path,
        method: req.method().clone(),
        params: path_params(entry.path, req.uri().path()),
        resumed: req.headers().contains_key("last-event-id"),
        request_id: req.extensions().get::<RequestId>().map(|id| id.0.clone()),
        client_address,
    })
}

/// The query's pairs, decoded and sorted (so the order a client wrote them
/// in does not change the digest).
pub(crate) fn sorted_query(raw: &str) -> Vec<(String, String)> {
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
