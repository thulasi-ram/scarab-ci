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
//! responses carried ([`CarriedStrings`]), as hashes. The plugin's
//! credential document may hold no other long string, so a plugin cannot
//! hand a Step a credential it obtained in another exchange, for another
//! identity. Only a successful response counts: the strings of an error's
//! message are not credentials.

use std::collections::HashSet;

use async_trait::async_trait;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::signing::CredentialStep;
use crate::{CloudIdentityError, CloudIdentityId, CloudIdentityName, CloudIdentityTargetName};

/// How long an exchange is open: long enough for a plugin to make a key,
/// have it signed and call the cloud once, and no longer.
pub const STEP_CREDENTIAL_EXCHANGE_TTL_MS: i64 = 60_000;

/// How many calls a plugin may make to the broker with one exchange token,
/// refused or not: its CSR's signing and four requests through its
/// passthrough connection (a cloud's exchange and retries). No more, so one
/// token cannot drive many calls with the certificate core issued.
pub const MAX_EXCHANGE_CALLS: i32 = 5;

/// The most long strings one exchange records from its passthrough
/// responses. Strings past it are not recorded, so a document holding one
/// is refused.
pub const MAX_EXCHANGE_RESPONSE_STRINGS: usize = 256;

/// What the broker records of every successful response of an exchange,
/// before the hashes of its strings and also when it has none: the cloud
/// answered, so the plugin may hold a credential
/// ([`CarriedStrings::any_success`]). Not a SHA-256, so no string of a
/// document matches it.
pub const ANSWERED_WITH_SUCCESS: &str = "success";

/// The long strings one exchange's successful passthrough responses carried,
/// kept as SHA-256 hashes (lowercase hex), and whether there was such a
/// response. The broker records those of each JSON response
/// ([`CarriedStrings::of_response`]) after [`ANSWERED_WITH_SUCCESS`], and
/// core refuses a credential document holding a long string not among them
/// ([`CarriedStrings::unseen_in`]). A string is long at
/// [`MIN_DOCUMENT_STRING_BYTES`] bytes or more, decoded: a credential (a
/// secret key, a session token) is longer, a region or a version shorter.
/// Core knows no cloud's field names, so every string counts, object keys
/// included.
///
/// [`MIN_DOCUMENT_STRING_BYTES`]: scarab_engine::MIN_DOCUMENT_STRING_BYTES
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CarriedStrings(HashSet<String>);

impl CarriedStrings {
    /// The hashes of the long strings in `response`, each once, in the
    /// order they appear: what the broker records of one response.
    pub fn of_response(response: &Value) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        visit_long_strings(response, &mut |s| {
            let hash = sha256_hex(s);
            if seen.insert(hash.clone()) {
                out.push(hash);
            }
        });
        out
    }

    /// Did the cloud answer a request of the exchange with success? The
    /// plugin may then hold a live credential, whatever it answers core.
    pub fn any_success(&self) -> bool {
        self.0.contains(ANSWERED_WITH_SUCCESS)
    }

    /// How many long strings of `document` are not among these, each
    /// counted once. Zero is the only answer core accepts.
    pub fn unseen_in(&self, document: &Value) -> usize {
        Self::of_response(document)
            .iter()
            .filter(|sha256| !self.0.contains(*sha256))
            .count()
    }
}

/// The strings an exchange recorded, from the hashes the store keeps.
impl FromIterator<String> for CarriedStrings {
    fn from_iter<I: IntoIterator<Item = String>>(sha256s: I) -> Self {
        Self(sha256s.into_iter().collect())
    }
}

/// Call `f` with each string in `value` of
/// [`scarab_engine::MIN_DOCUMENT_STRING_BYTES`] or more, object keys
/// included, in the order they appear.
fn visit_long_strings(value: &Value, f: &mut impl FnMut(&str)) {
    let long = |s: &str| s.len() >= scarab_engine::MIN_DOCUMENT_STRING_BYTES;
    match value {
        Value::String(s) if long(s) => f(s),
        Value::Array(items) => items.iter().for_each(|v| visit_long_strings(v, f)),
        Value::Object(map) => {
            for (key, v) in map {
                if long(key) {
                    f(key);
                }
                visit_long_strings(v, f);
            }
        }
        _ => {}
    }
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A cloud's answer to an exchange request that was no success: what the
/// broker saw, never what the plugin says of it. Everyone who can view the
/// Run may read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudRefusal {
    /// The HTTP status.
    pub status: u16,
    /// The cloud's name for the error, such as `AccessDenied`, from the
    /// response header the plugin's manifest names for it. The broker keeps
    /// one of [`MAX_CLOUD_ERROR_TYPE_CHARS`] plain characters at most.
    pub error_type: Option<String>,
}

/// The longest [`CloudRefusal::error_type`].
pub const MAX_CLOUD_ERROR_TYPE_CHARS: usize = 64;

/// What the broker recorded of an exchange's answers, once it is over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExchangeAnswers {
    pub carried: CarriedStrings,
    /// The cloud's last answer, when that was no success. `None` too when
    /// the cloud gave no answer.
    pub refusal: Option<CloudRefusal>,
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
    /// The identity's target the certificate is for, which it names. `None`
    /// for an identity with no targets.
    pub target: Option<CloudIdentityTargetName>,
    /// The Step the certificate is for: its org, Project, Environment (or
    /// none), Run, Attempt and Step.
    pub step: CredentialStep,
    /// The identity's settings, its target's when it has targets, when the
    /// exchange started: what the exchange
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

    /// Add `strings` ([`ANSWERED_WITH_SUCCESS`], then
    /// [`CarriedStrings::of_response`] of one successful passthrough
    /// response) to the ones recorded for that exchange, each once, keeping
    /// the first [`MAX_EXCHANGE_RESPONSE_STRINGS`]. The marker comes first
    /// in the first response recorded, so it is always kept. The refusal
    /// recorded before it, if any, is forgotten: it is no longer the cloud's
    /// last answer. `Ok(false)`
    /// when the exchange was started with another installation, is gone or
    /// has expired at `now`: nothing changes.
    async fn record_exchange_response_strings(
        &self,
        token_sha256: &str,
        installation_id: &str,
        strings: &[String],
        now: i64,
    ) -> Result<bool, CloudIdentityError>;

    /// Record `refusal` as that exchange's last answer from the cloud.
    /// Nothing changes when the exchange was started with another
    /// installation, is gone or has expired at `now`.
    async fn record_exchange_refusal(
        &self,
        token_sha256: &str,
        installation_id: &str,
        refusal: &CloudRefusal,
        now: i64,
    ) -> Result<(), CloudIdentityError>;

    /// Delete the exchange: core has the plugin's answer, or gave up. What
    /// the broker recorded of its answers, or `None` when it was gone.
    async fn end_exchange(
        &self,
        token_sha256: &str,
    ) -> Result<Option<ExchangeAnswers>, CloudIdentityError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Kills: a short field value (a region, a version) that must match, or
    /// a long string, key or value, that slips past.
    #[test]
    fn long_strings_and_keys_count_once_short_ones_do_not() {
        let response = json!({
            "a-key-of-sixteen": ["sixteen-bytes-ok", "short", 12345678901234567u64],
            "nested": {"x": "sixteen-bytes-ok", "y": "fifteen-bytes!!"}
        });
        assert_eq!(
            CarriedStrings::of_response(&response),
            [
                sha256_hex("a-key-of-sixteen"),
                sha256_hex("sixteen-bytes-ok")
            ]
        );
        let carried = CarriedStrings::of_response(&response)
            .into_iter()
            .collect::<CarriedStrings>();
        assert_eq!(carried.unseen_in(&json!({"k": "sixteen-bytes-ok"})), 0);
        assert_eq!(
            carried.unseen_in(&json!({"k": "short", "n": 1})),
            0,
            "short strings and numbers do not count"
        );
        assert_eq!(
            carried.unseen_in(&json!({"k": "another-identitys-key", "a-new-key-of-sixteen": 1})),
            2
        );
    }
}
