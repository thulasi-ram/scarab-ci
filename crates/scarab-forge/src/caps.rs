//! The limits on what the forge layer reads and writes: response bodies,
//! changed path counts, status descriptions and trigger titles.

use crate::error::ForgeError;

/// The most chars a commit status description may hold: GitHub refuses a
/// longer one. Forgejo is given the same cap so one text fits both.
pub const STATUS_DESCRIPTION_MAX: usize = 140;

/// `s` cut to [`STATUS_DESCRIPTION_MAX`] chars on a char boundary, ending in
/// `…` when it was cut.
pub fn cap_status_description(s: &str) -> String {
    if s.chars().count() <= STATUS_DESCRIPTION_MAX {
        return s.to_string();
    }
    let mut cut = truncate_on_char_boundary(s, STATUS_DESCRIPTION_MAX - 1);
    cut.push('…');
    cut
}

/// The most step ids an `upstream` event's `allowed_failures` carries: the
/// first by id. A follower that tests `size(event.allowed_failures) == 0`
/// reads a cut list the same as the whole one.
pub const ALLOWED_FAILURES_MAX: usize = 100;

/// Server-side cap on a stored [`Event::trigger_title`] (ADR-0057 §1): an
/// anti-bloat backstop, not the display truncation. 200 covers effectively every
/// real subject / PR title (GitHub soft-wraps subjects at ~72, hard-limits PR
/// titles at 256); the UI owns the *display* clamp + full-text tooltip.
pub const TRIGGER_TITLE_MAX: usize = 200;

/// Truncate `s` to at most `max` **chars** (Unicode scalar values), never
/// splitting a UTF-8 sequence. Returns `s` unchanged when already within the
/// cap. No ellipsis — the value is stored clean (ADR-0057 §1).
fn truncate_on_char_boundary(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((byte_idx, _)) => s[..byte_idx].to_string(),
    }
}

/// A forge's `payload` without the NUL characters (U+0000) in its strings:
/// Postgres cannot store one, and what a forge sends is not the Run's to
/// refuse. A forge that does not check the objects pushed to it can send one
/// in an author's name.
pub fn without_nul(payload: &serde_json::Value) -> std::borrow::Cow<'_, serde_json::Value> {
    use serde_json::Value;
    fn holds(v: &Value) -> bool {
        match v {
            Value::String(s) => s.contains('\0'),
            Value::Array(items) => items.iter().any(holds),
            Value::Object(fields) => fields.values().any(holds),
            _ => false,
        }
    }
    fn strip(v: &mut Value) {
        match v {
            Value::String(s) => s.retain(|c| c != '\0'),
            Value::Array(items) => items.iter_mut().for_each(strip),
            Value::Object(fields) => fields.values_mut().for_each(strip),
            _ => {}
        }
    }
    if !holds(payload) {
        return std::borrow::Cow::Borrowed(payload);
    }
    let mut clean = payload.clone();
    strip(&mut clean);
    std::borrow::Cow::Owned(clean)
}

/// Normalize a raw headline candidate into a stored [`Event::trigger_title`]
/// (ADR-0057 §1): trim, drop when empty, and cap to [`TRIGGER_TITLE_MAX`] chars
/// on a char boundary (stored clean, no ellipsis). Shared by
/// [`Event::trigger_title`] and the inline `POST /v1/runs` dispatch path, which
/// stamps a reason directly without a full [`Event`].
///
/// A NUL (U+0000) is removed: Postgres cannot store it in `text`, and a forge's
/// commit subject or pull request title is not the Run's to refuse. The API
/// refuses a dispatch reason holding one before it gets here.
pub fn cap_trigger_title(raw: &str) -> Option<String> {
    let cleaned;
    let raw = if raw.contains('\0') {
        cleaned = raw.replace('\0', "");
        cleaned.as_str()
    } else {
        raw
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(truncate_on_char_boundary(trimmed, TRIGGER_TITLE_MAX))
}

/// The most changed files Scarab takes from one trigger (git-bug 418f55e). A
/// trigger that changes this many files or more has unknown changed paths.
/// GitHub's pull request files API lists at most 3000 files and says nothing
/// when it stops there, so a list of 3000 may be cut short; the same number
/// applies to every list so that one rule covers them all. It also bounds the
/// forge calls one pull request costs: 30 pages on GitHub, 60 on Forgejo.
pub const CHANGED_PATHS_MAX: usize = 3000;

/// The most commits a push may carry before Scarab stops asking the forge for
/// its changed files (ADR-0081 §3). Forgejo's compare answer lists every
/// pushed commit with its files and runs one `git log --name-status` per
/// commit to build it, so a push that merges a long-lived branch would load
/// the forge for one `when:`. A Forgejo push payload says how many commits it
/// carries (`total_commits`); over this many, the paths are
/// [`TooManyCommits`](PathsUnknown::TooManyCommits) and no request is made.
pub const PUSH_COMPARE_COMMITS_MAX: u64 = 1000;

/// The largest answer body an adapter reads from a forge (git-bug bfa8dfd):
/// every JSON answer, every file read, every error body. A longer body is
/// never kept whole and never parsed; the read is
/// [`body_too_large`]. The largest answer a forge sends Scarab is a compare
/// answer, so the cap is the one that answer always had.
pub const FORGE_BODY_MAX_BYTES: usize = 16 * 1024 * 1024;

/// The largest compare answer an adapter reads (ADR-0081 §3). A longer body
/// is [`TooLarge`](PathsUnknown::TooLarge) and is never parsed.
pub const COMPARE_BODY_MAX_BYTES: usize = FORGE_BODY_MAX_BYTES;

/// A forge answer body gathered chunk by chunk under a byte cap. The adapters
/// read every body through one, so none of them holds more than the cap of a
/// forge's answer in memory (git-bug bfa8dfd).
#[derive(Debug)]
pub struct CappedBody {
    bytes: Vec<u8>,
    cap: usize,
}

impl CappedBody {
    pub fn new(cap: usize) -> Self {
        CappedBody {
            bytes: Vec::new(),
            cap,
        }
    }

    /// Add the next chunk. `false` when the body would pass the cap: the
    /// reader stops there and drops the body, and the chunk is not kept. A
    /// body of exactly the cap is accepted.
    #[must_use]
    pub fn push(&mut self, chunk: &[u8]) -> bool {
        if self.bytes.len() + chunk.len() > self.cap {
            return false;
        }
        self.bytes.extend_from_slice(chunk);
        true
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// The error for a forge answer over `cap` bytes. It names the cap and
/// carries none of the body. A failed answer is named by its class, not its
/// status: an org admin chooses a Forgejo connection's base URL and reads
/// this text, so the exact status would tell them what any address the
/// server reaches answers.
pub fn body_too_large(status: u16, cap: usize) -> ForgeError {
    let answer = match status {
        200..=299 => "the forge's answer",
        400..=499 => "the forge refused the request, and its answer",
        _ => "the forge answered with an error, and its answer",
    };
    ForgeError::Api(format!("{answer} was over {cap} bytes and was not read"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_description_is_cut_to_the_forge_limit_on_a_char_boundary() {
        let short = "environment `prod` does not exist";
        assert_eq!(cap_status_description(short), short);
        let exact = "é".repeat(STATUS_DESCRIPTION_MAX);
        assert_eq!(cap_status_description(&exact), exact);
        let long = "é".repeat(STATUS_DESCRIPTION_MAX + 5);
        let cut = cap_status_description(&long);
        assert_eq!(cut.chars().count(), STATUS_DESCRIPTION_MAX);
        assert!(cut.ends_with('…'), "{cut}");
    }
}
