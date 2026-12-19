//! Where plugin state lives, as every plugin surface reaches it: the
//! registry's errors as API errors, and the secret scope PluginConnection
//! credentials are written under.

use scarab_engine::DbError;
use scarab_plugin::PluginStoreError;

use crate::base::error::ApiError;

/// The reserved secret-scope org PluginConnection credentials live under
/// (ADR-0072 §5), beside forge credentials' `_forge`: a connection row holds
/// only its key there (`pc-<uuid>`), and the broker reads the bytes at use.
pub const PLUGIN_CONNECTION_CREDENTIALS_ORG: &str = "_plugin_connections";

/// [`PLUGIN_CONNECTION_CREDENTIALS_ORG`] as a secret scope.
pub fn plugin_connection_secret_scope() -> scarab_secrets::SecretScope {
    scarab_secrets::SecretScope::Org {
        org: PLUGIN_CONNECTION_CREDENTIALS_ORG.to_string(),
    }
}

/// A [`PluginStoreError`] as the API answers it.
pub(crate) fn plugin_store_api_error(e: PluginStoreError) -> ApiError {
    match e {
        PluginStoreError::Invalid(m) => ApiError::BadRequest(m),
        e @ (PluginStoreError::NameTaken(_)
        | PluginStoreError::NameRetired(_)
        | PluginStoreError::Changed(_)
        | PluginStoreError::Conflict(_)) => ApiError::Conflict(e.to_string()),
        PluginStoreError::NotFound => ApiError::NotFound,
        e @ PluginStoreError::Killed => ApiError::Denied(e.to_string()),
        // Busy reaches here only from the public API's own pool; the broker
        // answers it 503 itself.
        e
        @ (PluginStoreError::IdTaken | PluginStoreError::Busy(_) | PluginStoreError::Store(_)) => {
            ApiError::Db(DbError::Other(e.to_string()))
        }
    }
}
