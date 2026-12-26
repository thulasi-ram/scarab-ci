//! FakeSecrets: an in-memory SecretProvider.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};

struct StoredSecret {
    /// The scope as it was written.
    scope: String,
    value: Vec<u8>,
}

/// An in-memory [`SecretProvider`] for tests: values seeded per scope, resolved
/// by exact scope (no crypto, no database). A scope's Project is matched
/// ignoring case, as the Postgres store matches it
/// ([`SecretScope::project_folded`]), and a row keeps the spelling it was
/// first written under.
#[derive(Default)]
pub struct FakeSecrets {
    /// By `(folded scope, key)`.
    values: Mutex<HashMap<(String, String), StoredSecret>>,
}

impl FakeSecrets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed `key`=`value` at `scope`.
    pub fn with_secret(self, scope: &SecretScope, key: &str, value: &[u8]) -> Self {
        self.write(scope, key.to_string(), value.to_vec());
        self
    }

    fn write(&self, scope: &SecretScope, key: String, value: Vec<u8>) {
        let mut values = self.values.lock().unwrap();
        let slot = values
            .entry((matched(scope), key))
            .or_insert_with(|| StoredSecret {
                scope: scope_key(scope),
                value: Vec::new(),
            });
        slot.value = value;
    }
}

/// The key a scope is matched by: its Project folded.
fn matched(scope: &SecretScope) -> String {
    scope_key(&scope.project_folded())
}

fn scope_key(scope: &SecretScope) -> String {
    match scope {
        SecretScope::Org { org } => format!("org:{org}"),
        SecretScope::Repo { org, repo } => format!("repo:{org}/{repo}"),
        SecretScope::EnvironmentProject {
            org,
            project: repo,
            environment,
        } => format!("env:{org}/{repo}/{environment}"),
        SecretScope::OrgEnvironment { org, environment } => {
            format!("orgenv:{org}/{environment}")
        }
    }
}

#[async_trait]
impl SecretProvider for FakeSecrets {
    async fn get(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError> {
        self.values
            .lock()
            .unwrap()
            .get(&(matched(scope), key.to_string()))
            .map(|stored| Secret {
                key: key.to_string(),
                value: stored.value.clone(),
            })
            .ok_or(SecretError::NotFound)
    }

    async fn put(&self, scope: &SecretScope, secret: Secret) -> Result<(), SecretError> {
        self.write(scope, secret.key, secret.value);
        Ok(())
    }

    async fn put_if_absent(
        &self,
        scope: &SecretScope,
        secret: Secret,
    ) -> Result<bool, SecretError> {
        let mut values = self.values.lock().unwrap();
        let slot = values
            .entry((matched(scope), secret.key))
            .or_insert_with(|| StoredSecret {
                scope: scope_key(scope),
                value: Vec::new(),
            });
        if !slot.value.is_empty() {
            return Ok(false);
        }
        slot.value = secret.value;
        Ok(true)
    }

    async fn list_scoped(&self, scope: &SecretScope) -> Result<Vec<String>, SecretError> {
        let sk = matched(scope);
        Ok(self
            .values
            .lock()
            .unwrap()
            .keys()
            .filter(|(s, _)| s == &sk)
            .map(|(_, k)| k.clone())
            .collect())
    }

    async fn delete(&self, scope: &SecretScope, key: &str) -> Result<(), SecretError> {
        self.values
            .lock()
            .unwrap()
            .remove(&(matched(scope), key.to_string()));
        Ok(())
    }

    async fn scope_key_rows(&self, _org: &str) -> Result<Vec<(String, String)>, SecretError> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .iter()
            .map(|((_, key), stored)| (stored.scope.clone(), key.clone()))
            .collect())
    }
}
