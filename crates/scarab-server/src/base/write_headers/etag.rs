//! Conditional requests: the tag a record is read with, and what a write's
//! `If-Match` or `If-None-Match` asks of the stored one.

use axum::http::HeaderMap;
use scarab_project::WritePrecondition;

use crate::base::error::ApiError;

/// The `ETag` response header carrying `tag`.
pub(crate) fn etag_header_of(tag: &str) -> HeaderMap {
    let mut h = HeaderMap::new();
    if let Ok(v) = axum::http::HeaderValue::from_str(tag) {
        h.insert(axum::http::header::ETAG, v);
    }
    h
}

/// A conditional write's precondition (git-bug 66cce00): `If-None-Match: *`
/// creates only, `If-Match: <etag>` writes only over the record the client
/// read. Neither: no requirement. Both, or an `If-None-Match` other than
/// `*`, is refused 400.
pub(crate) fn write_precondition(headers: &HeaderMap) -> Result<WritePrecondition, ApiError> {
    let header = |name: axum::http::HeaderName| -> Result<Option<String>, ApiError> {
        headers
            .get(&name)
            .map(|v| {
                v.to_str()
                    .map(|s| s.trim().to_string())
                    .map_err(|_| ApiError::BadRequest(format!("`{name}` is not text")))
            })
            .transpose()
    };
    let if_match = header(axum::http::header::IF_MATCH)?;
    let if_none_match = header(axum::http::header::IF_NONE_MATCH)?;
    match (if_match, if_none_match) {
        (None, None) => Ok(WritePrecondition::Any),
        (None, Some(n)) if n == "*" => Ok(WritePrecondition::Absent),
        (None, Some(_)) => Err(ApiError::BadRequest(
            "`If-None-Match` takes only `*` here (create only)".into(),
        )),
        // A list of tags, or `*` (any stored record). Our tags never
        // hold a comma, so splitting on it is exact.
        (Some(m), None) => Ok(WritePrecondition::Matches(
            m.split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
        )),
        (Some(_), Some(_)) => Err(ApiError::BadRequest(
            "send `If-Match` (replace) or `If-None-Match: *` (create), not both".into(),
        )),
    }
}

/// What a write's `If-Match` (or `If-None-Match: *`) asks of the record it
/// replaces, held against `current`, that record's tag as read for this write
/// (`None`: there is none). A form sends the whole record, so one read before
/// another admin's change would undo it, and an open step-up window would let
/// a loosening through unasked (flow audit B15). What changes after that read
/// is for the write itself to refuse. No header: no requirement, as before.
/// `what` names the record in the refusal.
pub(crate) fn unchanged_since_read(
    precondition: &WritePrecondition,
    current: Option<&str>,
    what: &str,
) -> Result<(), ApiError> {
    if precondition.holds(current) {
        Ok(())
    } else if matches!(precondition, WritePrecondition::Absent) {
        Err(ApiError::PreconditionFailed(format!(
            "{what} was created since you opened the form; reload"
        )))
    } else {
        Err(ApiError::PreconditionFailed(format!(
            "{what} changed since you opened it; reload"
        )))
    }
}

/// An entity tag: FNV-1a over `value`'s debug text, as
/// [`OrgEnvironment::etag`](scarab_project::OrgEnvironment::etag) is over the
/// Environment. A change detector for `If-Match`, not a security boundary.
pub(crate) fn tag_of(value: &impl std::fmt::Debug) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{value:?}").bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("\"{h:016x}\"")
}
