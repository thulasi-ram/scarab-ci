//! A step credential exchange (ADR-0090): one round in which a plugin turns
//! a certificate core signs into a cloud's credential for one Step.
//!
//! Core starts one for each `certificate` identity at a Step's launch and at
//! each refresh, and hands the plugin a single-use **exchange token**. The
//! plugin presents the token when it asks core to sign its CSR, and on each
//! request it sends the cloud through its passthrough connection. Those calls
//! may land on any server replica, so the exchange is a row in Postgres keyed
//! by the token's SHA-256, never the token itself: whoever reads the table
//! cannot take part in an exchange. A row lives
//! [`STEP_CREDENTIAL_EXCHANGE_TTL_MS`], is signed for at most once, and is
//! deleted when core has the plugin's answer.
//!
//! The row also records the long strings the exchange's passthrough
//! responses carried ([`tracked_string_sha256s`]), as hashes. The plugin's
//! credential document may hold no other long string
//! ([`unseen_string_count`]), so a plugin cannot hand a Step a credential
//! it obtained in another exchange, for another identity. Core knows no
//! cloud's field names: every string counts, object keys included.

use std::collections::HashSet;

use async_trait::async_trait;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::signing::CredentialStep;
use crate::{CloudIdentityError, CloudIdentityId, CloudIdentityName};

/// How long an exchange is open: long enough for a plugin to make a key,
/// have it signed and call the cloud once, and no longer.
pub const STEP_CREDENTIAL_EXCHANGE_TTL_MS: i64 = 60_000;

/// How many calls a plugin may make to the broker with one exchange token,
/// refused or not: its CSR's signing and four requests through its
/// passthrough connection (a cloud's exchange and retries). No more, so one
/// token cannot drive many calls with the certificate core issued.
pub const MAX_EXCHANGE_CALLS: i32 = 5;

/// A string in a JSON document that an exchange tracks: this many bytes or
/// more, decoded. A credential (a secret key, a session token) is longer;
/// shorter strings are field values such as a region or a version.
pub const MIN_TRACKED_STRING_BYTES: usize = 16;

/// The most tracked strings one exchange records from its passthrough
/// responses. Strings past it are not recorded, so a document holding one
/// is refused.
pub const MAX_EXCHANGE_RESPONSE_STRINGS: usize = 256;

/// SHA-256 (lowercase hex) of every string in `value` of
/// [`MIN_TRACKED_STRING_BYTES`] or more, object keys included, each once, in
/// the order they appear.
pub fn tracked_string_sha256s(value: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    visit_tracked_strings(value, &mut |s| {
        let hash = sha256_hex(s);
        if seen.insert(hash.clone()) {
            out.push(hash);
        }
    });
    out
}

/// How many tracked strings of `document` ([`tracked_string_sha256s`]) are
/// not in `seen`, the hashes an exchange's passthrough responses carried.
/// Zero is the only answer core accepts.
pub fn unseen_string_count(document: &Value, seen: &HashSet<String>) -> usize {
    let mut unseen = 0;
    visit_tracked_strings(document, &mut |s| {
        if !seen.contains(&sha256_hex(s)) {
            unseen += 1;
        }
    });
    unseen
}

fn visit_tracked_strings(value: &Value, f: &mut impl FnMut(&str)) {
    let mut tracked = |s: &str| {
        if s.len() >= MIN_TRACKED_STRING_BYTES {
            f(s);
        }
    };
    match value {
        Value::String(s) => tracked(s),
        Value::Array(items) => items.iter().for_each(|v| visit_tracked_strings(v, f)),
        Value::Object(map) => {
            for (key, v) in map {
                if key.len() >= MIN_TRACKED_STRING_BYTES {
                    f(key);
                }
                visit_tracked_strings(v, f);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An open exchange.
#[derive(Debug, Clone, PartialEq)]
pub struct StepCredentialExchange {
    /// SHA-256 (lowercase hex) of the exchange token
    /// ([`exchange_token_sha256`]).
    pub token_sha256: String,
    /// The PluginInstallation the exchange was started with: only its calls
    /// may use the token.
    pub installation_id: String,
    pub identity_id: CloudIdentityId,
    pub identity_name: CloudIdentityName,
    /// The Step the certificate is for: its org, Project, Environment (or
    /// none), Run, Attempt and Step.
    pub step: CredentialStep,
    /// The identity's settings when the exchange started: what the exchange
    /// rules' `setting` bindings resolve to.
    pub settings: Map<String, Value>,
    /// The certificate core signed for the exchange, as DER; `None` until
    /// the plugin's CSR is signed.
    pub certificate_der: Option<Vec<u8>>,
    /// Unix ms.
    pub created_at: i64,
    /// Unix ms; [`STEP_CREDENTIAL_EXCHANGE_TTL_MS`] after `created_at`.
    pub expires_at: i64,
}

/// The key an exchange is stored and found by: SHA-256 of `token`, as
/// lowercase hex.
pub fn exchange_token_sha256(token: &str) -> String {
    sha256_hex(token)
}

/// Where open exchanges are kept: shared by every server replica.
#[async_trait]
pub trait StepCredentialExchangeStore: Send + Sync {
    /// Record `exchange`, and delete every exchange that expired before
    /// `now` (unix ms).
    async fn start_exchange(
        &self,
        exchange: &StepCredentialExchange,
        now: i64,
    ) -> Result<(), CloudIdentityError>;

    /// Count one call with the exchange whose token hashes to
    /// `token_sha256`, and return the exchange: when it was started with
    /// installation `installation_id`, has not expired at `now` (unix ms)
    /// and has counted fewer than [`MAX_EXCHANGE_CALLS`]. `None` otherwise,
    /// and nothing changes. Atomic across replicas.
    async fn open_exchange(
        &self,
        token_sha256: &str,
        installation_id: &str,
        now: i64,
    ) -> Result<Option<StepCredentialExchange>, CloudIdentityError>;

    /// Record `certificate_der` on that exchange when it has none yet and
    /// has not expired at `now`. `Ok(false)` when it has one already (the
    /// token signs once), or is gone or expired: nothing changes.
    async fn record_exchange_certificate(
        &self,
        token_sha256: &str,
        installation_id: &str,
        certificate_der: &[u8],
        now: i64,
    ) -> Result<bool, CloudIdentityError>;

    /// Add `sha256s` ([`tracked_string_sha256s`] of one passthrough
    /// response) to the strings that exchange's responses carried, each
    /// once, keeping the first [`MAX_EXCHANGE_RESPONSE_STRINGS`]. Nothing
    /// changes when it was started with another installation, is gone or
    /// has expired at `now`.
    async fn record_exchange_response_strings(
        &self,
        token_sha256: &str,
        installation_id: &str,
        sha256s: &[String],
        now: i64,
    ) -> Result<(), CloudIdentityError>;

    /// Delete the exchange: core has the plugin's answer, or gave up. The
    /// strings its passthrough responses carried, or `None` when it was
    /// gone.
    async fn end_exchange(
        &self,
        token_sha256: &str,
    ) -> Result<Option<HashSet<String>>, CloudIdentityError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn long_strings_and_keys_are_tracked_once_short_ones_are_not() {
        let response = json!({
            "a-key-of-sixteen": ["sixteen-bytes-ok", "short", 12345678901234567u64],
            "nested": {"x": "sixteen-bytes-ok", "y": "fifteen-bytes!!"}
        });
        let tracked = tracked_string_sha256s(&response);
        assert_eq!(
            tracked,
            [
                sha256_hex("a-key-of-sixteen"),
                sha256_hex("sixteen-bytes-ok")
            ]
        );
        let seen: HashSet<String> = tracked.into_iter().collect();
        assert_eq!(
            unseen_string_count(&json!({"k": "sixteen-bytes-ok"}), &seen),
            0
        );
        assert_eq!(
            unseen_string_count(&json!({"k": "short", "n": 1}), &seen),
            0,
            "short strings and numbers are not tracked"
        );
        assert_eq!(
            unseen_string_count(
                &json!({"k": "another-identitys-key", "a-new-key-of-sixteen": 1}),
                &seen
            ),
            2
        );
    }
}
