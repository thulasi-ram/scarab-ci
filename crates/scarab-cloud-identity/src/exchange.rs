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

use async_trait::async_trait;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::signing::CredentialStep;
use crate::{CloudIdentityError, CloudIdentityId, CloudIdentityName};

/// How long an exchange is open: long enough for a plugin to make a key,
/// have it signed and call the cloud once, and no longer.
pub const STEP_CREDENTIAL_EXCHANGE_TTL_MS: i64 = 60_000;

/// How many requests a plugin may send through its passthrough connection
/// in one exchange, refused or forwarded: enough for a cloud's exchange and
/// a retry, and no more, so one exchange token cannot drive many calls with
/// the certificate core issued.
pub const MAX_EXCHANGE_PASSTHROUGH_CALLS: i32 = 4;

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
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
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

    /// The exchange whose token hashes to `token_sha256`, when it was
    /// started with installation `installation_id` and has not expired at
    /// `now` (unix ms).
    async fn open_exchange(
        &self,
        token_sha256: &str,
        installation_id: &str,
        now: i64,
    ) -> Result<Option<StepCredentialExchange>, CloudIdentityError>;

    /// Count one passthrough call on the exchange whose token hashes to
    /// `token_sha256`, when it was started with installation
    /// `installation_id`, has not expired at `now` (unix ms) and has
    /// counted fewer than [`MAX_EXCHANGE_PASSTHROUGH_CALLS`]: the exchange,
    /// or `None` and nothing changes. Atomic across replicas.
    async fn spend_passthrough_call(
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

    /// Delete the exchange: core has the plugin's answer, or gave up.
    async fn end_exchange(&self, token_sha256: &str) -> Result<(), CloudIdentityError>;
}
