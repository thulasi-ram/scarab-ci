//! [`CloudIdentityStore`] on Postgres (migrations 0136, 0159, 0177,
//! 0182): `scope` is the
//! scope's key as the identity was made, `scope_match` the key of its
//! [`SecretScope::project_folded`] form, which every lookup and the unique
//! name per scope use.

use async_trait::async_trait;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityError, CloudIdentityForm, CloudIdentityId, CloudIdentityName,
    CloudIdentityService, CloudIdentityStore, LibraryLimit,
};
use scarab_secrets::SecretScope;
use sqlx::Row;

use crate::PostgresDb;

const COLUMNS: &str =
    "id, org, scope, name, form, audience, plugin, settings, created_by, created_at, updated_at, \
     library_source, library_repository_id, targets, usable_before_approval";

/// The audience stored for a `token` identity with targets, whose audiences
/// are in `targets`. A server from before targets takes a token row without
/// an audience for a corrupt one and lists none of the org's identities. No
/// cloud accepts this one.
const TARGETS_AUDIENCE: &str = "scarab:targets";

/// What `audience` holds for `service`.
fn audience_column(service: &CloudIdentityService) -> Option<&str> {
    match service.form() {
        CloudIdentityForm::Token if !service.target_names().is_empty() => Some(TARGETS_AUDIENCE),
        _ => service.audience(),
    }
}

fn store_err(e: sqlx::Error) -> CloudIdentityError {
    CloudIdentityError::Backend(e.to_string())
}

/// A limit's two columns.
fn limit_columns(
    limit: Option<&LibraryLimit>,
) -> Result<(Option<&str>, Option<i64>), CloudIdentityError> {
    let Some(limit) = limit else {
        return Ok((None, None));
    };
    let id = i64::try_from(limit.repository_id).map_err(|_| {
        CloudIdentityError::Invalid(format!(
            "the forge's repository id {} is too large",
            limit.repository_id
        ))
    })?;
    Ok((Some(&limit.source), Some(id)))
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
    let form = CloudIdentityForm::parse(&form).map_err(unreadable)?;
    let plugin = row.try_get("plugin").map_err(store_err)?;
    let service = match row.try_get("targets").map_err(store_err)? {
        Some(targets) => CloudIdentityService::with_targets(form, plugin, targets),
        None => CloudIdentityService::new(
            form,
            row.try_get("audience").map_err(store_err)?,
            plugin,
            Some(row.try_get("settings").map_err(store_err)?),
        ),
    }
    .map_err(unreadable)?;
    let limit: (Option<String>, Option<i64>) = (
        row.try_get("library_source").map_err(store_err)?,
        row.try_get("library_repository_id").map_err(store_err)?,
    );
    let only_library = match limit {
        (None, None) => None,
        (Some(source), Some(repository_id)) => Some(LibraryLimit {
            source,
            repository_id: u64::try_from(repository_id)
                .map_err(|_| corrupt(format!("`{id}` with a negative repository id")))?,
        }),
        _ => return Err(corrupt(format!("`{id}` with half a library limit"))),
    };
    Ok(CloudIdentity {
        id: CloudIdentityId::parse(&id).map_err(unreadable)?,
        scope,
        name: CloudIdentityName::parse(&name).map_err(unreadable)?,
        service,
        only_library,
        usable_before_approval: row.try_get("usable_before_approval").map_err(store_err)?,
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
        let (library_source, library_repository_id) =
            limit_columns(identity.only_library.as_ref())?;
        let inserted = sqlx::query(
            "INSERT INTO cloud_identities
                 (id, org, scope, scope_match, name, form, audience, plugin, settings,
                  created_by, created_at, updated_at, library_source, library_repository_id, targets,
                  usable_before_approval)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
             ON CONFLICT (org, scope_match, name) DO NOTHING",
        )
        .bind(identity.id.as_str())
        .bind(identity.scope.org())
        .bind(identity.scope.scope_key())
        .bind(scope_match(&identity.scope))
        .bind(identity.name.as_str())
        .bind(service.form().as_str())
        .bind(audience_column(service))
        .bind(service.plugin())
        .bind(service.settings())
        .bind(&identity.created_by)
        .bind(identity.created_at)
        .bind(identity.updated_at)
        .bind(library_source)
        .bind(library_repository_id)
        .bind(service.targets())
        .bind(identity.usable_before_approval)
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
        changed: &CloudIdentity,
        was: &CloudIdentity,
    ) -> Result<bool, CloudIdentityError> {
        let service = &changed.service;
        let (library_source, library_repository_id) = limit_columns(changed.only_library.as_ref())?;
        let (was_source, was_repository_id) = limit_columns(was.only_library.as_ref())?;
        let updated = sqlx::query(
            "UPDATE cloud_identities
             SET audience = $4, plugin = $5, settings = $6, updated_at = $7,
                 library_source = $8, library_repository_id = $9, targets = $12
             WHERE org = $1 AND id = $2 AND form = $3
               AND library_source IS NOT DISTINCT FROM $10
               AND library_repository_id IS NOT DISTINCT FROM $11
               AND targets IS NOT DISTINCT FROM $13",
        )
        .bind(changed.scope.org())
        .bind(changed.id.as_str())
        .bind(service.form().as_str())
        .bind(audience_column(service))
        .bind(service.plugin())
        .bind(service.settings())
        .bind(changed.updated_at)
        .bind(library_source)
        .bind(library_repository_id)
        .bind(was_source)
        .bind(was_repository_id)
        .bind(service.targets())
        .bind(was.service.targets())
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
