//! The `GithubAppStore`: GitHub Apps Orgs registered (migration 0134). A
//! connection names one through its credential reference; the generated
//! `forge_connections.github_app_id` and its foreign key hold the two
//! together.

use async_trait::async_trait;
use scarab_forge::{
    github_app_credential_ref, GithubAppDelete, GithubAppStore, RegisteredGithubApp,
};
use sqlx::Row;

use crate::{reg_err, PostgresDb};

const COLUMNS: &str = "app_id, org, slug, name, owner_login, owner_id, html_url, key_version, \
                       previous_hook_secret_until, hook_confirmed, registered_by, registered_at, \
                       key_replaced_at";

fn app_from_row(
    row: sqlx::postgres::PgRow,
) -> Result<RegisteredGithubApp, scarab_forge::RegistryError> {
    Ok(RegisteredGithubApp {
        app_id: row.try_get::<i64, _>("app_id").map_err(reg_err)? as u64,
        org: row.try_get("org").map_err(reg_err)?,
        slug: row.try_get("slug").map_err(reg_err)?,
        name: row.try_get("name").map_err(reg_err)?,
        owner_login: row.try_get("owner_login").map_err(reg_err)?,
        owner_id: row.try_get::<i64, _>("owner_id").map_err(reg_err)? as u64,
        html_url: row.try_get("html_url").map_err(reg_err)?,
        key_version: row.try_get("key_version").map_err(reg_err)?,
        previous_hook_secret_until: row.try_get("previous_hook_secret_until").map_err(reg_err)?,
        hook_confirmed: row.try_get("hook_confirmed").map_err(reg_err)?,
        registered_by: row.try_get("registered_by").map_err(reg_err)?,
        registered_at: row.try_get("registered_at").map_err(reg_err)?,
        key_replaced_at: row.try_get("key_replaced_at").map_err(reg_err)?,
    })
}

#[async_trait]
impl GithubAppStore for PostgresDb {
    async fn insert_github_app(
        &self,
        app: &RegisteredGithubApp,
    ) -> Result<bool, scarab_forge::RegistryError> {
        let inserted = sqlx::query(
            "INSERT INTO github_apps
                 (app_id, org, slug, name, owner_login, owner_id, html_url, key_version,
                  previous_hook_secret_until, hook_confirmed, registered_by, registered_at,
                  key_replaced_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT (app_id) DO NOTHING",
        )
        .bind(app.app_id as i64)
        .bind(&app.org)
        .bind(&app.slug)
        .bind(&app.name)
        .bind(&app.owner_login)
        .bind(app.owner_id as i64)
        .bind(&app.html_url)
        .bind(app.key_version)
        .bind(app.previous_hook_secret_until)
        .bind(app.hook_confirmed)
        .bind(&app.registered_by)
        .bind(app.registered_at)
        .bind(app.key_replaced_at)
        .execute(self.pool())
        .await
        .map_err(reg_err)?
        .rows_affected();
        Ok(inserted == 1)
    }

    async fn github_app(
        &self,
        app_id: u64,
    ) -> Result<Option<RegisteredGithubApp>, scarab_forge::RegistryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM github_apps WHERE app_id = $1"
        ))
        .bind(app_id as i64)
        .fetch_optional(self.pool())
        .await
        .map_err(reg_err)?
        .map(app_from_row)
        .transpose()
    }

    async fn github_apps_of(
        &self,
        org: &str,
    ) -> Result<Vec<RegisteredGithubApp>, scarab_forge::RegistryError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM github_apps WHERE org = $1 ORDER BY app_id"
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?
        .into_iter()
        .map(app_from_row)
        .collect()
    }

    async fn github_app_key_replaced(
        &self,
        app_id: u64,
        at: i64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        let updated = sqlx::query(
            "UPDATE github_apps SET key_version = key_version + 1, key_replaced_at = $2
             WHERE app_id = $1",
        )
        .bind(app_id as i64)
        .bind(at)
        .execute(self.pool())
        .await
        .map_err(reg_err)?
        .rows_affected();
        Ok(updated == 1)
    }

    async fn set_github_app_hook(
        &self,
        app_id: u64,
        previous_hook_secret_until: Option<i64>,
        hook_confirmed: bool,
    ) -> Result<(), scarab_forge::RegistryError> {
        sqlx::query(
            "UPDATE github_apps SET previous_hook_secret_until = $2, hook_confirmed = $3
             WHERE app_id = $1",
        )
        .bind(app_id as i64)
        .bind(previous_hook_secret_until)
        .bind(hook_confirmed)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    async fn claim_github_app_hook(
        &self,
        app_id: u64,
        now: i64,
        until: i64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        let claimed = sqlx::query(
            "UPDATE github_apps SET hook_rotating_until = $3
             WHERE app_id = $1 AND (hook_rotating_until IS NULL OR hook_rotating_until <= $2)",
        )
        .bind(app_id as i64)
        .bind(now)
        .bind(until)
        .execute(self.pool())
        .await
        .map_err(reg_err)?
        .rows_affected();
        Ok(claimed == 1)
    }

    async fn release_github_app_hook(
        &self,
        app_id: u64,
        until: i64,
    ) -> Result<(), scarab_forge::RegistryError> {
        sqlx::query(
            "UPDATE github_apps SET hook_rotating_until = NULL
             WHERE app_id = $1 AND hook_rotating_until = $2",
        )
        .bind(app_id as i64)
        .bind(until)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    async fn delete_unassigned_app_connection(
        &self,
        id: &str,
        app_id: u64,
    ) -> Result<bool, scarab_forge::RegistryError> {
        let deleted = sqlx::query(
            "DELETE FROM forge_connections WHERE id = $1 AND org IS NULL AND github_app_id = $2",
        )
        .bind(id)
        .bind(app_id as i64)
        .execute(self.pool())
        .await
        .map_err(reg_err)?
        .rows_affected();
        Ok(deleted == 1)
    }

    async fn insert_app_connection(
        &self,
        conn: &scarab_forge::ForgeConnection,
    ) -> Result<bool, scarab_forge::RegistryError> {
        let inserted = sqlx::query(
            "INSERT INTO forge_connections
                 (id, kind, base_url, credential_ref, org, installation_id, account_id,
                  account_login)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&conn.id)
        .bind(conn.kind.as_str())
        .bind(&conn.base_url)
        .bind(&conn.credential_ref)
        .bind(&conn.org)
        .bind(conn.installation_id.map(|i| i as i64))
        .bind(conn.account_id.map(|i| i as i64))
        .bind(&conn.account_login)
        .execute(self.pool())
        .await
        .map_err(reg_err)?
        .rows_affected();
        Ok(inserted == 1)
    }

    async fn delete_github_app(
        &self,
        app_id: u64,
    ) -> Result<GithubAppDelete, scarab_forge::RegistryError> {
        let mut tx = self.pool().begin().await.map_err(reg_err)?;
        // The App's row first, under an update lock: a connection written
        // to name it waits for the delete (its foreign-key check takes a
        // share lock on this row), and then fails against the deleted row.
        let exists = sqlx::query("SELECT 1 FROM github_apps WHERE app_id = $1 FOR UPDATE")
            .bind(app_id as i64)
            .fetch_optional(&mut *tx)
            .await
            .map_err(reg_err)?
            .is_some();
        if !exists {
            return Ok(GithubAppDelete::Missing);
        }
        let using: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM forge_connections WHERE github_app_id = $1 ORDER BY id",
        )
        .bind(app_id as i64)
        .fetch_all(&mut *tx)
        .await
        .map_err(reg_err)?;
        if !using.is_empty() {
            return Ok(GithubAppDelete::InUse(using));
        }
        sqlx::query("DELETE FROM github_apps WHERE app_id = $1")
            .bind(app_id as i64)
            .execute(&mut *tx)
            .await
            .map_err(reg_err)?;
        tx.commit().await.map_err(reg_err)?;
        Ok(GithubAppDelete::Deleted)
    }

    async fn connections_of_github_app(
        &self,
        app_id: u64,
    ) -> Result<Vec<String>, scarab_forge::RegistryError> {
        sqlx::query_scalar("SELECT id FROM forge_connections WHERE github_app_id = $1 ORDER BY id")
            .bind(app_id as i64)
            .fetch_all(self.pool())
            .await
            .map_err(reg_err)
    }

    async fn set_connection_github_app(
        &self,
        id: &str,
        app_id: Option<u64>,
        server_credential_ref: &str,
    ) -> Result<(), scarab_forge::RegistryError> {
        let credential_ref = match app_id {
            Some(app_id) => github_app_credential_ref(app_id),
            None => server_credential_ref.to_string(),
        };
        let updated = sqlx::query(
            "UPDATE forge_connections SET credential_ref = $2 WHERE id = $1 AND kind = 'github'",
        )
        .bind(id)
        .bind(&credential_ref)
        .execute(self.pool())
        .await
        .map_err(reg_err)?
        .rows_affected();
        if updated == 0 {
            return Err(scarab_forge::RegistryError::Store(format!(
                "no GitHub connection `{id}`"
            )));
        }
        Ok(())
    }
}
