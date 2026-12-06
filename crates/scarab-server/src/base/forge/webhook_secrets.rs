//! Each Forgejo connection's own webhook secret (flow audit A1): the HMAC
//! key its hooks are signed with and its endpoint
//! (`/webhooks/forgejo/{connection id}`) verifies.
//!
//! The secret is made when the connection is created, kept in the secret
//! store beside the connection's credential (in [`FORGE_CREDENTIALS_ORG`]),
//! read by nothing but the endpoint and hook registration, and removed with
//! the connection, or when a config-declared connection moves to another
//! host.

use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};

use crate::base::orgs::FORGE_CREDENTIALS_ORG;

/// Random bytes in a connection's webhook secret (sent hex-encoded).
const SECRET_BYTES: usize = 32;

fn scope() -> SecretScope {
    SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.to_string(),
    }
}

/// The key, in [`FORGE_CREDENTIALS_ORG`], of `connection_id`'s webhook secret.
fn secret_key(connection_id: &str) -> String {
    format!("{connection_id}-webhook-secret")
}

/// `connection_id`'s webhook secret, or `None` when it has none. A stored
/// empty value is none: a zero-length HMAC key is no secret.
pub(crate) async fn webhook_secret(
    secrets: &dyn SecretProvider,
    connection_id: &str,
) -> Result<Option<String>, SecretError> {
    match secrets.get(&scope(), &secret_key(connection_id)).await {
        Ok(secret) => String::from_utf8(secret.value)
            .map(|s| Some(s).filter(|s| !s.is_empty()))
            .map_err(|_| SecretError::Backend("a webhook secret is not UTF-8".into())),
        Err(SecretError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `connection_id`'s webhook secret, made and stored now when it has none:
/// [`SECRET_BYTES`] from the operating system's generator, hex-encoded.
///
/// The connection's create makes it, and the startup move makes it for a
/// connection from before (or one an older server created during a rolling
/// upgrade). It is stored only when none is, or the one stored is empty
/// ([`put_if_absent`](SecretProvider::put_if_absent)), and what is stored is
/// read back and returned, so two callers making one at once (two
/// registrations of a repository from before) both sign with the first
/// value stored, and the hook kept carries it whichever made it.
pub(crate) async fn ensure_webhook_secret(
    secrets: &dyn SecretProvider,
    connection_id: &str,
) -> Result<String, SecretError> {
    if let Some(secret) = webhook_secret(secrets, connection_id).await? {
        return Ok(secret);
    }
    let mut bytes = [0u8; SECRET_BYTES];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    secrets
        .put_if_absent(
            &scope(),
            Secret {
                key: secret_key(connection_id),
                value: to_hex(&bytes).into_bytes(),
            },
        )
        .await?;
    webhook_secret(secrets, connection_id)
        .await?
        .ok_or(SecretError::NotFound)
}

/// Remove `connection_id`'s webhook secret; one already gone is not an error.
pub(crate) async fn delete_webhook_secret(
    secrets: &dyn SecretProvider,
    connection_id: &str,
) -> Result<(), SecretError> {
    match secrets.delete(&scope(), &secret_key(connection_id)).await {
        Ok(()) | Err(SecretError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}
