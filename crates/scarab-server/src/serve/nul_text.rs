//! The refusal of the NUL character (U+0000) in a request. Postgres stores it
//! neither in `text` nor in `jsonb`, so a name or a note with one failed on
//! the database, a 500. No handler has to look for it.
//!
//! The path and the query are looked at before the handler runs, the body
//! while somebody reads it. So a route that reads no body answers whatever is
//! sent with it, and one that does reads it when it always did, within its own
//! limit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{MatchedPath, Request};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;

use crate::base::error::ApiError;
use crate::step_up::guard::{route_entry, RouteEntry};

/// The middleware. `table` says which routes take a body that Scarab does not
/// store as the caller's text ([`RouteEntry::raw_body`]); their path and query
/// are checked all the same.
pub(crate) async fn refuse_nul(table: &[RouteEntry], req: Request, next: Next) -> Response {
    let holds = |part: &str| {
        ApiError::BadRequest(format!(
            "the {part} holds the NUL character (U+0000), which Scarab cannot store"
        ))
        .into_response()
    };
    let target = req.uri().path_and_query();
    if target.is_some_and(|target| target.as_str().contains("%00")) {
        return holds("URL");
    }
    let matched = req.extensions().get::<MatchedPath>().map(|m| m.as_str());
    let raw = route_entry(table, req.method(), matched).is_some_and(|entry| entry.raw_body);
    if raw || matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        return next.run(req).await;
    }
    // `/oauth/` takes a form, and has the errors RFC 6749 gives.
    let form = req.uri().path().starts_with("/oauth/");
    let mut scan = if form {
        NulScan::form()
    } else {
        NulScan::json()
    };
    let found = Arc::new(AtomicBool::new(false));
    let seen = found.clone();
    let req = req.map(|body| {
        Body::from_stream(body.into_data_stream().map(move |chunk| {
            let chunk = chunk?;
            if scan.finds(&chunk) {
                seen.store(true, Ordering::Release);
                return Err(axum::Error::new("the body holds a NUL"));
            }
            Ok(chunk)
        }))
    });
    let answer = next.run(req).await;
    if !found.load(Ordering::Acquire) {
        return answer;
    }
    // Whoever read the body got an error for it and did nothing. What they
    // answered says only that the body could not be read.
    if form {
        let error = serde_json::json!({
            "error": "invalid_request",
            "error_description": "a parameter holds the NUL character",
        });
        return (StatusCode::BAD_REQUEST, axum::Json(error)).into_response();
    }
    holds("body")
}

/// Looks for a NUL in a body that arrives in pieces: the byte itself, which a
/// form may hold as it is, or its escape.
struct NulScan {
    escape: &'static [u8],
    /// How much of `escape` the bytes so far end with.
    matched: usize,
}

impl NulScan {
    fn json() -> Self {
        Self {
            escape: br"\u0000",
            matched: 0,
        }
    }

    fn form() -> Self {
        Self {
            escape: b"%00",
            matched: 0,
        }
    }

    fn finds(&mut self, piece: &[u8]) -> bool {
        for byte in piece {
            if *byte == 0 {
                return true;
            }
            self.matched = if *byte == self.escape[self.matched] {
                self.matched + 1
            } else if *byte == self.escape[0] && !(self.matched == 1 && *byte == b'\\') {
                1
            } else {
                // After an escaped backslash the same letters are text.
                0
            };
            if self.matched == self.escape.len() {
                self.matched = 0;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::NulScan;

    /// Kills: a script with the letters `\u0000` in it that is refused; a NUL
    /// that passes behind an escaped backslash; and one that passes because it
    /// arrives in two pieces.
    #[test]
    fn only_the_escape_is_a_nul() {
        for (body, nul) in [
            (r#"{"a":"x\u0000y"}"#, true),
            (r#"{"\u0000":1}"#, true),
            (r#"{"a":"\\\u0000"}"#, true),
            (r#"{"a":"\n\u0000"}"#, true),
            (r#"{"a":"\u00\u0000"}"#, true),
            (r#"{"a":"\\u0000"}"#, false),
            (r#"{"a":"\u0001 u0000 %00"}"#, false),
            (r#"{"a":"\"#, false),
            ("", false),
        ] {
            assert_eq!(NulScan::json().finds(body.as_bytes()), nul, "{body}");
            let mut scan = NulScan::json();
            let by_byte = body.bytes().any(|byte| scan.finds(&[byte]));
            assert_eq!(by_byte, nul, "a byte at a time: {body}");
        }
        for (body, nul) in [
            ("a=%00", true),
            ("a=%%00", true),
            ("a=\0", true),
            ("a=%2500", false),
            ("a=%0&b=0", false),
        ] {
            assert_eq!(NulScan::form().finds(body.as_bytes()), nul, "{body:?}");
            let mut scan = NulScan::form();
            let by_byte = body.bytes().any(|byte| scan.finds(&[byte]));
            assert_eq!(by_byte, nul, "a byte at a time: {body:?}");
        }
    }
}
