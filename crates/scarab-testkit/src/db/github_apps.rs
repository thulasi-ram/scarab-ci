//! The InMemoryDb's `GithubAppStore` impl, mirroring Postgres (migration
//! 0134): an App a connection names is not deleted. The rules live on
//! `InMemoryState`; the trait impl takes the lock and delegates.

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

    fn insert_github_app(&mut self, app: &RegisteredGithubApp) -> bool {
        if self.github_apps.contains_key(&app.app_id) {
            return false;
        }
        self.github_apps.insert(app.app_id, app.clone());
        true
    }

    fn github_app(&self, app_id: u64) -> Option<RegisteredGithubApp> {
        self.github_apps.get(&app_id).cloned()
    }

    fn github_apps_of(&self, org: &str) -> Vec<RegisteredGithubApp> {
        self.github_apps
            .values()
            .filter(|a| a.org == org)
            .cloned()
            .collect()
    }

    fn github_app_key_replaced(&mut self, app_id: u64, at: i64) -> bool {
        let Some(app) = self.github_apps.get_mut(&app_id) else {
            return false;
        };
        app.key_version += 1;
        app.key_replaced_at = Some(at);
        true
    }

    fn set_github_app_hook(&mut self, app_id: u64, previous_until: Option<i64>, confirmed: bool) {
        if let Some(app) = self.github_apps.get_mut(&app_id) {
            app.previous_hook_secret_until = previous_until;
            app.hook_confirmed = confirmed;
        }
    }

    fn claim_github_app_hook(&mut self, app_id: u64, now: i64, until: i64) -> bool {
        if !self.github_apps.contains_key(&app_id) {
            return false;
        }
        if self
            .hook_rotations
            .get(&app_id)
            .is_some_and(|held_until| *held_until > now)
        {
            return false;
        }
        self.hook_rotations.insert(app_id, until);
        true
    }

    fn release_github_app_hook(&mut self, app_id: u64, until: i64) {
        if self.hook_rotations.get(&app_id) == Some(&until) {
            self.hook_rotations.remove(&app_id);
        }
    }

    fn insert_app_connection(&mut self, conn: &ForgeConnection) -> Result<bool, RegistryError> {
        if self.forge_connections.contains_key(&conn.id) {
            return Ok(false);
        }
        self.put_connection(conn)?;
        Ok(true)
    }

    fn delete_unassigned_app_connection(&mut self, id: &str, app_id: u64) -> bool {
        let unassigned = self
            .forge_connections
            .get(id)
            .is_some_and(|c| c.org.is_none() && github_app_of(c) == Some(app_id));
        if unassigned {
            self.forge_connections.remove(id);
        }
        unassigned
    }

    fn delete_github_app(&mut self, app_id: u64) -> GithubAppDelete {
        if !self.github_apps.contains_key(&app_id) {
            return GithubAppDelete::Missing;
        }
        let using = self.connections_naming(app_id);
        if !using.is_empty() {
            return GithubAppDelete::InUse(using);
        }
        self.github_apps.remove(&app_id);
        self.hook_rotations.remove(&app_id);
        GithubAppDelete::Deleted
    }

    fn set_connection_github_app(
        &mut self,
        id: &str,
        app_id: Option<u64>,
        server_credential_ref: &str,
    ) -> Result<(), RegistryError> {
        if let Some(app_id) = app_id {
            if !self.github_apps.contains_key(&app_id) {
                return Err(RegistryError::Store(format!(
                    "GitHub App {app_id} is not registered"
                )));
            }
        }
        let conn = self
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

#[async_trait]
impl GithubAppStore for InMemoryDb {
    async fn insert_github_app(&self, app: &RegisteredGithubApp) -> Result<bool, RegistryError> {
        Ok(self.state().insert_github_app(app))
    }

    async fn github_app(&self, app_id: u64) -> Result<Option<RegisteredGithubApp>, RegistryError> {
        Ok(self.state().github_app(app_id))
    }

    async fn github_apps_of(&self, org: &str) -> Result<Vec<RegisteredGithubApp>, RegistryError> {
        Ok(self.state().github_apps_of(org))
    }

    async fn github_app_key_replaced(&self, app_id: u64, at: i64) -> Result<bool, RegistryError> {
        Ok(self.state().github_app_key_replaced(app_id, at))
    }

    async fn set_github_app_hook(
        &self,
        app_id: u64,
        previous_hook_secret_until: Option<i64>,
        hook_confirmed: bool,
    ) -> Result<(), RegistryError> {
        self.state()
            .set_github_app_hook(app_id, previous_hook_secret_until, hook_confirmed);
        Ok(())
    }

    async fn claim_github_app_hook(
        &self,
        app_id: u64,
        now: i64,
        until: i64,
    ) -> Result<bool, RegistryError> {
        Ok(self.state().claim_github_app_hook(app_id, now, until))
    }

    async fn release_github_app_hook(&self, app_id: u64, until: i64) -> Result<(), RegistryError> {
        self.state().release_github_app_hook(app_id, until);
        Ok(())
    }

    async fn insert_app_connection(&self, conn: &ForgeConnection) -> Result<bool, RegistryError> {
        self.state().insert_app_connection(conn)
    }

    async fn delete_unassigned_app_connection(
        &self,
        id: &str,
        app_id: u64,
    ) -> Result<bool, RegistryError> {
        Ok(self.state().delete_unassigned_app_connection(id, app_id))
    }

    async fn delete_github_app(&self, app_id: u64) -> Result<GithubAppDelete, RegistryError> {
        Ok(self.state().delete_github_app(app_id))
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
        self.state()
            .set_connection_github_app(id, app_id, server_credential_ref)
    }
}
