//! What a Step does on failure: its retry policy and the exit codes it
//! allows.

use serde::{Deserialize, Serialize};

/// A step's opt-in retry policy (ADR-0020 syntax, ADR-0047 semantics).
///
/// ⚠ **At-least-once warning** (surfaced verbatim to authors): *retry re-runs
/// the whole step at-least-once; enable only if the step is idempotent or
/// fenced against a cooperating sink.*
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    /// Which failures the author's assertion covers. `failure` (the default
    /// and only value today) selects every *post-start* class: post-start
    /// infra, step verdict, and timeout. Never-started infra retries
    /// automatically regardless.
    #[serde(default)]
    pub on: RetryOn,
    /// The re-run budget: up to `max` additional attempts after the first.
    /// Bounded by [`validate`] to 1..=10 — a liveness bound, not a safety one
    /// (ADR-0047): side-effect safety remains at-least-once.
    pub max: u32,
}

/// The failure selector of a [`Retry`] policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RetryOn {
    /// Any post-start failure: post-start infra, step verdict, or timeout.
    #[default]
    Failure,
}

/// A Step's allowed failure (ADR-0088): a failure with one of these exit
/// codes is still `Failed` on record, and does not fail the Run. Only the
/// Step's own exit counts: a timeout, an infra, config or missing-input
/// failure and a cancellation always fail the Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowFailure {
    /// The exit codes allowed: a list of codes from 1 to 127, or `any` for
    /// 1 to 125. Required.
    pub exit_codes: ExitCodes,
    /// On a matrix Step only: a CEL predicate over the dimensions, decided
    /// when the matrix expands, as `exclude:` is. An instance where it holds
    /// keeps `allow_failure` (without `when`); any other gets none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

impl AllowFailure {
    /// Whether a Step that exited with `code` failed in a way its author
    /// allowed.
    pub fn allows(&self, code: i32) -> bool {
        self.exit_codes.allows(code)
    }
}

/// The most characters a Check lane's name may have. The commit status it is
/// posted under is `scarab/<pipeline>/<lane>`, and with the longest pipeline
/// name a Run is stamped with (200 characters) that stays under the 255 a
/// forge stores.
pub const CHECK_LANE_NAME_MAX: usize = 32;

/// The most Check lanes a Pipeline may have besides the default one. Each is
/// a commit status posted at least twice per Run.
pub const MAX_CHECK_LANES: usize = 10;

/// Whether `name` can be a Check lane's name: 1 to [`CHECK_LANE_NAME_MAX`]
/// characters, lowercase letters, digits, `-` and `_`, the first a letter or
/// a digit. With no `/`, space or parenthesis in it, a lane's commit-status
/// context has one reading.
pub fn is_check_lane_name(name: &str) -> bool {
    name.len() <= CHECK_LANE_NAME_MAX
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
}

/// The highest exit code an [`AllowFailure`] may name. A process killed by a
/// signal exits with 128 plus the signal's number (a SIGKILL is 137), so a
/// code above this is a crash, never a verdict.
pub const MAX_ALLOWED_EXIT_CODE: i32 = 127;

/// The highest exit code `any` allows. A shell exits 126 when the command
/// cannot be run and 127 when it is not found: the Step never ran, so `any`
/// leaves them out. A list may still name them.
pub const MAX_ANY_EXIT_CODE: i32 = 125;

/// The exit codes of an [`AllowFailure`]: written `any` (1 to
/// [`MAX_ANY_EXIT_CODE`]) or as a list of codes (1 to
/// [`MAX_ALLOWED_EXIT_CODE`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitCodes {
    /// Every code from 1 to [`MAX_ANY_EXIT_CODE`].
    Any,
    /// These codes. Signed, so that a `0` or a negative code reaches the
    /// compiler's message instead of a parse error.
    Codes(Vec<i32>),
}

impl ExitCodes {
    /// Whether `code` is allowed. A code outside 1 to
    /// [`MAX_ALLOWED_EXIT_CODE`] never is, even when listed: the compiler
    /// refuses such a list, and a stored one must not allow a signal death.
    pub fn allows(&self, code: i32) -> bool {
        match self {
            ExitCodes::Any => (1..=MAX_ANY_EXIT_CODE).contains(&code),
            ExitCodes::Codes(codes) => {
                (1..=MAX_ALLOWED_EXIT_CODE).contains(&code) && codes.contains(&code)
            }
        }
    }
}

impl Serialize for ExitCodes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            ExitCodes::Any => serializer.serialize_str("any"),
            ExitCodes::Codes(codes) => codes.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ExitCodes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CodesVisitor;
        impl<'de> serde::de::Visitor<'de> for CodesVisitor {
            type Value = ExitCodes;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("`any`, or a list of exit codes such as `[1, 2]`")
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<ExitCodes, A::Error> {
                Vec::<i32>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(ExitCodes::Codes)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ExitCodes, E> {
                if v == "any" {
                    Ok(ExitCodes::Any)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(v), &self))
                }
            }
        }
        deserializer.deserialize_any(CodesVisitor)
    }
}
