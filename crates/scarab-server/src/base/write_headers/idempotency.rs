//! The `Idempotency-Key` header, for the routes that take one: starting a Run
//! and minting an API token. A client that loses the answer sends the same
//! request again with the same key, and nothing is done twice. What the second
//! request is answered with is each route's own.
//!
//! The key itself is never stored, logged or named in an answer: a route keeps
//! a [`digest`] of it, with the caller it belongs to.

use axum::http::{HeaderMap, HeaderName};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::base::error::ApiError;

const HEADER: &str = "Idempotency-Key";
/// [`HEADER`] as a request carries it.
pub(crate) const HEADER_NAME: HeaderName = HeaderName::from_static("idempotency-key");
/// The most characters of a key.
const KEY_MAX: usize = 128;

/// The key `headers` carry, or `None` when they carry none.
///
/// # Errors
/// 400 for a key that is not 1 to 128 visible ASCII characters, or sent twice.
pub(crate) fn sent_key(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    let mut sent = headers.get_all(HEADER_NAME).iter();
    let Some(key) = sent.next() else {
        return Ok(None);
    };
    if sent.next().is_some() {
        return Err(ApiError::BadRequest(format!("`{HEADER}` is sent twice")));
    }
    key.to_str()
        .ok()
        .filter(|k| (1..=KEY_MAX).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic()))
        .map(Some)
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "`{HEADER}` must be 1 to {KEY_MAX} visible ASCII characters, with no space"
            ))
        })
}

/// The key's header alone, as `headers` carry it, for a request that is kept
/// and run later.
pub(crate) fn key_header(headers: &HeaderMap) -> HeaderMap {
    headers
        .get_all(HEADER_NAME)
        .iter()
        .map(|value| (HEADER_NAME, value.clone()))
        .collect()
}

/// SHA-256 in hex of `value` as JSON with every object's keys sorted. Two
/// values have one text only when they are equal.
pub(crate) fn digest(value: &Value) -> String {
    let mut text = String::new();
    write_sorted(value, &mut text);
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn write_sorted(value: &Value, out: &mut String) {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(name, _)| *name);
            out.push('{');
            for (i, (name, field)) in fields.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::from(name.as_str()).to_string());
                out.push(':');
                write_sorted(field, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_sorted(item, out);
            }
            out.push(']');
        }
        plain => out.push_str(&plain.to_string()),
    }
}
