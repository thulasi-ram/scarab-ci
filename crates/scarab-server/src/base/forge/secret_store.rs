//! Where the forge layer keeps what a connection or a registered GitHub App
//! signs and verifies with: the reserved [`FORGE_CREDENTIALS_ORG`] scope of
//! the secret store. `/v1/secrets` reaches it only for a global admin.

use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};

use crate::base::orgs::FORGE_CREDENTIALS_ORG;

/// Random bytes in a webhook secret Scarab makes (sent hex-encoded).
const SECRET_BYTES: usize = 32;

/// The secret store, in the [`FORGE_CREDENTIALS_ORG`] scope.
#[derive(Clone, Copy)]
pub(crate) struct ForgeSecrets<'a>(&'a dyn SecretProvider);

impl<'a> ForgeSecrets<'a> {
    pub(crate) fn new(secrets: &'a dyn SecretProvider) -> Self {
        Self(secrets)
    }

    fn scope() -> SecretScope {
        SecretScope::Org {
            org: FORGE_CREDENTIALS_ORG.to_string(),
        }
    }

    /// `key`'s value, or `None` when none is stored. A stored empty value is
    /// none: a zero-length HMAC key is no secret.
    pub(crate) async fn get_opt(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
        match self.0.get(&Self::scope(), key).await {
            Ok(secret) => Ok(Some(secret.value).filter(|v| !v.is_empty())),
            Err(SecretError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Store `value` as `key`, over the one stored.
    pub(crate) async fn put(&self, key: String, value: &[u8]) -> Result<(), SecretError> {
        self.0
            .put(
                &Self::scope(),
                Secret {
                    key,
                    value: value.to_vec(),
                },
            )
            .await
    }

    /// Store `value` as `key` only when none is stored, or the one stored is
    /// empty.
    pub(crate) async fn put_if_absent(&self, key: String, value: &[u8]) -> Result<(), SecretError> {
        self.0
            .put_if_absent(
                &Self::scope(),
                Secret {
                    key,
                    value: value.to_vec(),
                },
            )
            .await
            .map(|_| ())
    }

    /// The keys stored.
    pub(crate) async fn keys(&self) -> Result<Vec<String>, SecretError> {
        self.0.list_scoped(&Self::scope()).await
    }

    /// Remove `key`; one already gone is not an error.
    pub(crate) async fn delete_if_present(&self, key: &str) -> Result<(), SecretError> {
        match self.0.delete(&Self::scope(), key).await {
            Ok(()) | Err(SecretError::NotFound) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// A new webhook secret: [`SECRET_BYTES`] from the operating system's
/// generator, hex-encoded.
pub(crate) fn new_hex_secret() -> String {
    use std::fmt::Write;
    let mut bytes = [0u8; SECRET_BYTES];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
