//! Where the cloud identity signing keys are (ADR-0090): the token issuer,
//! the token key file, the CA bundle and the CA key. Files, never Postgres;
//! `base::cloud_identity_keys` reads and writes them.

use scarab_cloud_identity::signing::TokenIssuer;

use crate::base::config::error::ConfigError;

/// The four settings, all set. With none set, cloud identities are off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudIdentityConfig {
    /// `SCARAB_CLOUD_IDENTITY_ISSUER`: every token's `iss`, an `https://`
    /// URL. Nothing fetches it.
    pub issuer: String,
    /// `SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE`: RSA private keys (PEM); the
    /// first signs, every one is published.
    pub token_key_file: String,
    /// `SCARAB_CLOUD_IDENTITY_CA_FILE`: CA certificates (PEM); the first
    /// signs, every one is published.
    pub ca_file: String,
    /// `SCARAB_CLOUD_IDENTITY_CA_KEY_FILE`: the first CA certificate's
    /// private key (PKCS#8 PEM).
    pub ca_key_file: String,
}

const KEYS: [&str; 4] = [
    "SCARAB_CLOUD_IDENTITY_ISSUER",
    "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE",
    "SCARAB_CLOUD_IDENTITY_CA_FILE",
    "SCARAB_CLOUD_IDENTITY_CA_KEY_FILE",
];

impl CloudIdentityConfig {
    /// `None` when none of the four is set (empty is unset); all four or a
    /// refusal naming the missing ones; the issuer must be an `https://`
    /// URL.
    pub fn resolve(env: &impl Fn(&str) -> Option<String>) -> Result<Option<Self>, ConfigError> {
        let values: Vec<Option<String>> = KEYS
            .iter()
            .map(|k| env(k).filter(|v| !v.trim().is_empty()))
            .collect();
        if values.iter().all(Option::is_none) {
            return Ok(None);
        }
        let missing: Vec<&str> = KEYS
            .iter()
            .zip(&values)
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| *k)
            .collect();
        if !missing.is_empty() {
            return Err(ConfigError::PartialCloudIdentity(missing.join(", ")));
        }
        let [issuer, token_key_file, ca_file, ca_key_file]: [String; 4] = values
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .try_into()
            .expect("four values, each set");
        TokenIssuer::parse(&issuer)
            .map_err(|_| ConfigError::InvalidCloudIdentityIssuer(issuer.clone()))?;
        Ok(Some(Self {
            issuer,
            token_key_file,
            ca_file,
            ca_key_file,
        }))
    }
}
