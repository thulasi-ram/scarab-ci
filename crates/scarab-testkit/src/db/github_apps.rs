//! The InMemoryDb's `GithubAppStore` impl, mirroring Postgres (migration
//! 0134): an App a connection names is not deleted.

use async_trait::async_trait;
use scarab_forge::{
    github_app_credential_ref, github_app_of, ForgeConnection, GithubAppDelete, GithubAppStore,
    RegisteredGithubApp, RegistryError,
};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn connections_naming(&self, app_id: u64) -> Vec<String> {
        let mut ids: Vec<String> = self
            .forge_connections
            .values()
            .filter(|c| github_app_of(c) == Some(app_id))
            .map(|c| c.id.clone())
            .collect();
        ids.sort();
        ids
    }
}

#[async_trait]
impl GithubAppStore for InMemoryDb {
    async fn insert_github_app(&self, app: &RegisteredGithubApp) -> Result<bool, RegistryError> {
        let mut state = self.state();
        if state.github_apps.contains_key(&app.app_id) {
            return Ok(false);
        }
        state.github_apps.insert(app.app_id, app.clone());
        Ok(true)
    }

    async fn github_app(&self, app_id: u64) -> Result<Option<RegisteredGithubApp>, RegistryError> {
        Ok(self.state().github_apps.get(&app_id).cloned())
    }

    async fn github_apps_of(&self, org: &str) -> Result<Vec<RegisteredGithubApp>, RegistryError> {
        Ok(self
            .state()
            .github_apps
            .values()
            .filter(|a| a.org == org)
            .cloned()
            .collect())
    }

    async fn github_app_key_replaced(&self, app_id: u64, at: i64) -> Result<bool, RegistryError> {
        let mut state = self.state();
        let Some(app) = state.github_apps.get_mut(&app_id) else {
            return Ok(false);
        };
        app.key_version += 1;
        app.key_replaced_at = Some(at);
        Ok(true)
    }

    async fn set_github_app_hook(
        &self,
        app_id: u64,
        previous_hook_secret_until: Option<i64>,
        hook_confirmed: bool,
    ) -> Result<(), RegistryError> {
        if let Some(app) = self.state().github_apps.get_mut(&app_id) {
            app.previous_hook_secret_until = previous_hook_secret_until;
            app.hook_confirmed = hook_confirmed;
        }
        Ok(())
    }

    async fn claim_github_app_hook(
        &self,
        app_id: u64,
        now: i64,
        until: i64,
    ) -> Result<bool, RegistryError> {
        let mut state = self.state();
        if !state.github_apps.contains_key(&app_id) {
            return Ok(false);
        }
        let held = state
            .hook_rotations
            .get(&app_id)
            .is_some_and(|held_until| *held_until > now);
        if held {
            return Ok(false);
        }
        state.hook_rotations.insert(app_id, until);
        Ok(true)
    }

    async fn release_github_app_hook(&self, app_id: u64) -> Result<(), RegistryError> {
        self.state().hook_rotations.remove(&app_id);
        Ok(())
    }

    async fn insert_app_connection(&self, conn: &ForgeConnection) -> Result<bool, RegistryError> {
        if self.state().forge_connections.contains_key(&conn.id) {
            return Ok(false);
        }
        scarab_forge::ForgeConnectionStore::put_connection(self, conn).await?;
        Ok(true)
    }

    async fn delete_github_app(&self, app_id: u64) -> Result<GithubAppDelete, RegistryError> {
        let mut state = self.state();
        if !state.github_apps.contains_key(&app_id) {
            return Ok(GithubAppDelete::Missing);
        }
        let using = state.connections_naming(app_id);
        if !using.is_empty() {
            return Ok(GithubAppDelete::InUse(using));
        }
        state.github_apps.remove(&app_id);
        state.hook_rotations.remove(&app_id);
        Ok(GithubAppDelete::Deleted)
    }

    async fn connections_of_github_app(&self, app_id: u64) -> Result<Vec<String>, RegistryError> {
        Ok(self.state().connections_naming(app_id))
    }

    async fn set_connection_github_app(
        &self,
        id: &str,
        app_id: Option<u64>,
        server_credential_ref: &str,
    ) -> Result<(), RegistryError> {
        let mut state = self.state();
        if let Some(app_id) = app_id {
            if !state.github_apps.contains_key(&app_id) {
                return Err(RegistryError::Store(format!(
                    "GitHub App {app_id} is not registered"
                )));
            }
        }
        let conn = state
            .forge_connections
            .get_mut(id)
            .filter(|c| c.kind == scarab_forge::ForgeKind::GitHub)
            .ok_or_else(|| RegistryError::Store(format!("no GitHub connection `{id}`")))?;
        conn.credential_ref = match app_id {
            Some(app_id) => github_app_credential_ref(app_id),
            None => server_credential_ref.to_string(),
        };
        Ok(())
    }
}
