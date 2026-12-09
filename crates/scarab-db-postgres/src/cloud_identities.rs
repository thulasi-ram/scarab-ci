//! [`CloudIdentityStore`] on Postgres (migration 0136): `scope` is the
//! scope's key as the identity was made, `scope_match` the key of its
//! [`SecretScope::project_folded`] form, which every lookup and the unique
//! name per scope use.

use async_trait::async_trait;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityError, CloudIdentityForm, CloudIdentityId, CloudIdentityName,
    CloudIdentityService, CloudIdentityStore,
};
use scarab_secrets::SecretScope;
use sqlx::Row;

use crate::PostgresDb;

const COLUMNS: &str =
    "id, org, scope, name, form, audience, plugin, settings, created_by, created_at, updated_at";

fn store_err(e: sqlx::Error) -> CloudIdentityError {
    CloudIdentityError::Backend(e.to_string())
}

/// The key lookups match `scope` by.
fn scope_match(scope: &SecretScope) -> String {
    scope.project_folded().scope_key()
}

/// A stored row, read back through the rules a new identity follows: a row
/// that breaks one is reported, never served.
fn identity_from_row(row: sqlx::postgres::PgRow) -> Result<CloudIdentity, CloudIdentityError> {
    let corrupt = |what: String| {
        CloudIdentityError::Backend(format!("`cloud_identities` holds a row {what}"))
    };
    let id: String = row.try_get("id").map_err(store_err)?;
    let org: String = row.try_get("org").map_err(store_err)?;
    let scope_key: String = row.try_get("scope").map_err(store_err)?;
    let scope = SecretScope::of_scope_key(&scope_key, &org).ok_or_else(|| {
        corrupt(format!(
            "`{id}` whose scope `{scope_key}` is not of `{org}`"
        ))
    })?;
    let name: String = row.try_get("name").map_err(store_err)?;
    let form: String = row.try_get("form").map_err(store_err)?;
    let unreadable =
        |e: CloudIdentityError| corrupt(format!("`{id}` this server cannot read: {e}"));
    let service = CloudIdentityService::new(
        CloudIdentityForm::parse(&form).map_err(unreadable)?,
        row.try_get("audience").map_err(store_err)?,
        row.try_get("plugin").map_err(store_err)?,
        Some(row.try_get("settings").map_err(store_err)?),
    )
    .map_err(unreadable)?;
    Ok(CloudIdentity {
        id: CloudIdentityId::parse(&id).map_err(unreadable)?,
        scope,
        name: CloudIdentityName::parse(&name).map_err(unreadable)?,
        service,
        created_by: row.try_get("created_by").map_err(store_err)?,
        created_at: row.try_get("created_at").map_err(store_err)?,
        updated_at: row.try_get("updated_at").map_err(store_err)?,
    })
}

#[async_trait]
impl CloudIdentityStore for PostgresDb {
    async fn insert_cloud_identity(
        &self,
        identity: &CloudIdentity,
    ) -> Result<bool, CloudIdentityError> {
        let service = &identity.service;
        let inserted = sqlx::query(
            "INSERT INTO cloud_identities
                 (id, org, scope, scope_match, name, form, audience, plugin, settings,
                  created_by, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (org, scope_match, name) DO NOTHING",
        )
        .bind(identity.id.as_str())
        .bind(identity.scope.org())
        .bind(identity.scope.scope_key())
        .bind(scope_match(&identity.scope))
        .bind(identity.name.as_str())
        .bind(service.form().as_str())
        .bind(service.audience())
        .bind(service.plugin())
        .bind(service.settings())
        .bind(&identity.created_by)
        .bind(identity.created_at)
        .bind(identity.updated_at)
        .execute(self.pool())
        .await
        .map_err(store_err)?
        .rows_affected();
        Ok(inserted == 1)
    }

    async fn cloud_identity(
        &self,
        org: &str,
        id: &CloudIdentityId,
    ) -> Result<Option<CloudIdentity>, CloudIdentityError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM cloud_identities WHERE org = $1 AND id = $2"
        ))
        .bind(org)
        .bind(id.as_str())
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?
        .map(identity_from_row)
        .transpose()
    }

    async fn cloud_identity_at(
        &self,
        scope: &SecretScope,
        name: &CloudIdentityName,
    ) -> Result<Option<CloudIdentity>, CloudIdentityError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM cloud_identities
             WHERE org = $1 AND scope_match = $2 AND name = $3"
        ))
        .bind(scope.org())
        .bind(scope_match(scope))
        .bind(name.as_str())
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?
        .map(identity_from_row)
        .transpose()
    }

    async fn cloud_identities_of(
        &self,
        org: &str,
    ) -> Result<Vec<CloudIdentity>, CloudIdentityError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM cloud_identities WHERE org = $1
             ORDER BY scope_match COLLATE \"C\", name COLLATE \"C\""
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?
        .into_iter()
        .map(identity_from_row)
        .collect()
    }

    async fn cloud_identities_at(
        &self,
        scope: &SecretScope,
    ) -> Result<Vec<CloudIdentity>, CloudIdentityError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM cloud_identities WHERE org = $1 AND scope_match = $2
             ORDER BY name COLLATE \"C\""
        ))
        .bind(scope.org())
        .bind(scope_match(scope))
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?
        .into_iter()
        .map(identity_from_row)
        .collect()
    }

    async fn update_cloud_identity(
        &self,
        org: &str,
        id: &CloudIdentityId,
        service: &CloudIdentityService,
        updated_at: i64,
    ) -> Result<bool, CloudIdentityError> {
        let updated = sqlx::query(
            "UPDATE cloud_identities
             SET audience = $4, plugin = $5, settings = $6, updated_at = $7
             WHERE org = $1 AND id = $2 AND form = $3",
        )
        .bind(org)
        .bind(id.as_str())
        .bind(service.form().as_str())
        .bind(service.audience())
        .bind(service.plugin())
        .bind(service.settings())
        .bind(updated_at)
        .execute(self.pool())
        .await
        .map_err(store_err)?
        .rows_affected();
        Ok(updated == 1)
    }

    async fn delete_cloud_identity(
        &self,
        org: &str,
        id: &CloudIdentityId,
    ) -> Result<bool, CloudIdentityError> {
        let deleted = sqlx::query("DELETE FROM cloud_identities WHERE org = $1 AND id = $2")
            .bind(org)
            .bind(id.as_str())
            .execute(self.pool())
            .await
            .map_err(store_err)?
            .rows_affected();
        Ok(deleted == 1)
    }
}
