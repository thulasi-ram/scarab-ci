//! [`ServiceAccountStore`] on Postgres (migration 0186).

use async_trait::async_trait;
use sqlx::{PgConnection, Row};

use scarab_identity::{
    service_account_handle, PrincipalKind, PrincipalToken, Role, SecurityEvent, ServiceAccount,
    ServiceAccountError, ServiceAccountRole, ServiceAccountStore,
};

use super::insert_api_token;
use crate::security_events::{insert_security_event, record_removal};
use crate::PostgresDb;

type Tx = sqlx::Transaction<'static, sqlx::Postgres>;

const ACCOUNTS: &str = "SELECT s.principal_id, s.org, s.name, s.contact, s.created_by,
        s.created_at, s.disabled_at, s.deleted_at,
        COALESCE((SELECT jsonb_agg(jsonb_build_array(r.project, r.role, r.given_by, r.given_at)
                                   ORDER BY r.project)
                  FROM service_account_roles r
                 WHERE r.principal_id = s.principal_id), '[]') AS roles
     FROM service_accounts s";

fn store_err(e: sqlx::Error) -> ServiceAccountError {
    ServiceAccountError::Store(e.to_string())
}

fn from_row(r: &sqlx::postgres::PgRow) -> Result<ServiceAccount, ServiceAccountError> {
    let roles: Vec<(String, String, String, i64)> = serde_json::from_value(r.get("roles"))
        .map_err(|e| ServiceAccountError::Store(format!("a service account's roles: {e}")))?;
    Ok(ServiceAccount {
        id: r.get("principal_id"),
        org: r.get("org"),
        name: r.get("name"),
        contact: r.get("contact"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        disabled_at: r.get("disabled_at"),
        deleted_at: r.get("deleted_at"),
        // A role this binary does not know is left out: it gives nothing.
        roles: roles
            .into_iter()
            .filter_map(|(project, role, given_by, given_at)| {
                Some(ServiceAccountRole {
                    project: Some(project).filter(|p| !p.is_empty()),
                    role: Role::parse(&role)?,
                    given_by,
                    given_at,
                })
            })
            .collect(),
    })
}

/// The change and its event, both or neither.
async fn commit_with(mut tx: Tx, event: &SecurityEvent) -> Result<(), ServiceAccountError> {
    insert_security_event(&mut *tx, event)
        .await
        .map_err(store_err)?;
    tx.commit().await.map_err(store_err)
}

/// What takes access away stands when the log cannot take its event.
async fn commit_removal(mut tx: Tx, event: &SecurityEvent) -> Result<(), ServiceAccountError> {
    record_removal(&mut tx, event).await.map_err(store_err)?;
    tx.commit().await.map_err(store_err)
}

async fn disabled_at(ex: &mut PgConnection, id: &str) -> Result<Option<i64>, ServiceAccountError> {
    sqlx::query_scalar("SELECT disabled_at FROM service_accounts WHERE principal_id = $1")
        .bind(id)
        .fetch_one(ex)
        .await
        .map_err(store_err)
}

impl PostgresDb {
    /// A transaction that holds `org`'s service account `id` against every
    /// other write to it, or [`ServiceAccountError::NotFound`].
    async fn locked_service_account(&self, org: &str, id: &str) -> Result<Tx, ServiceAccountError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        sqlx::query(
            "SELECT 1 FROM service_accounts
              WHERE org = $1 AND principal_id = $2 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(org)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?
        .ok_or(ServiceAccountError::NotFound)?;
        Ok(tx)
    }
}

#[async_trait]
impl ServiceAccountStore for PostgresDb {
    async fn service_accounts(
        &self,
        org: &str,
    ) -> Result<Vec<ServiceAccount>, ServiceAccountError> {
        sqlx::query(&format!(
            "{ACCOUNTS} WHERE s.org = $1 AND s.deleted_at IS NULL ORDER BY s.name"
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?
        .iter()
        .map(from_row)
        .collect()
    }

    async fn service_account(
        &self,
        id: &str,
    ) -> Result<Option<ServiceAccount>, ServiceAccountError> {
        sqlx::query(&format!("{ACCOUNTS} WHERE s.principal_id = $1"))
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(store_err)?
            .as_ref()
            .map(from_row)
            .transpose()
    }

    async fn create_service_account(
        &self,
        org: &str,
        name: &str,
        contact: &str,
        event: &SecurityEvent,
    ) -> Result<ServiceAccount, ServiceAccountError> {
        let handle = service_account_handle(org, name);
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let id: String = sqlx::query_scalar(
            "INSERT INTO principals (handle, created_at, kind) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(&handle)
        .bind(event.at)
        .bind(PrincipalKind::ServiceAccount.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match e.as_database_error() {
            Some(db) if db.is_unique_violation() => ServiceAccountError::NameTaken(handle.clone()),
            _ => store_err(e),
        })?;
        sqlx::query(
            "INSERT INTO service_accounts
                 (principal_id, org, name, contact, created_by, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&id)
        .bind(org)
        .bind(name)
        .bind(contact)
        .bind(&event.subject)
        .bind(event.at)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        commit_with(tx, event).await?;
        Ok(ServiceAccount {
            id,
            org: org.to_string(),
            name: name.to_string(),
            contact: contact.to_string(),
            created_by: event.subject.clone(),
            created_at: event.at,
            disabled_at: None,
            deleted_at: None,
            roles: Vec::new(),
        })
    }

    async fn set_service_account_contact(
        &self,
        org: &str,
        id: &str,
        contact: &str,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        let mut tx = self.locked_service_account(org, id).await?;
        sqlx::query("UPDATE service_accounts SET contact = $2 WHERE principal_id = $1")
            .bind(id)
            .bind(contact)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        commit_with(tx, event).await
    }

    async fn give_service_account_role(
        &self,
        org: &str,
        id: &str,
        role: &ServiceAccountRole,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        let mut tx = self.locked_service_account(org, id).await?;
        sqlx::query(
            "INSERT INTO service_account_roles (principal_id, project, role, given_by, given_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (principal_id, lower(project)) DO UPDATE
                SET role = EXCLUDED.role, given_by = EXCLUDED.given_by,
                    given_at = EXCLUDED.given_at",
        )
        .bind(id)
        .bind(role.project.as_deref().unwrap_or_default())
        .bind(role.role.as_str())
        .bind(&role.given_by)
        .bind(role.given_at)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        commit_with(tx, event).await
    }

    async fn remove_service_account_role(
        &self,
        org: &str,
        id: &str,
        project: Option<&str>,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        let mut tx = self.locked_service_account(org, id).await?;
        let gone = sqlx::query(
            "DELETE FROM service_account_roles
              WHERE principal_id = $1 AND lower(project) = lower($2)",
        )
        .bind(id)
        .bind(project.unwrap_or_default())
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        if gone.rows_affected() == 0 {
            return Err(ServiceAccountError::NotFound);
        }
        commit_removal(tx, event).await
    }

    async fn set_service_account_disabled(
        &self,
        org: &str,
        id: &str,
        disabled: bool,
        event: &SecurityEvent,
    ) -> Result<bool, ServiceAccountError> {
        let mut tx = self.locked_service_account(org, id).await?;
        if disabled_at(&mut tx, id).await?.is_some() == disabled {
            return Ok(false);
        }
        sqlx::query("UPDATE service_accounts SET disabled_at = $2 WHERE principal_id = $1")
            .bind(id)
            .bind(disabled.then_some(event.at))
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        if disabled {
            commit_removal(tx, event).await?;
        } else {
            commit_with(tx, event).await?;
        }
        Ok(true)
    }

    async fn delete_service_account(
        &self,
        org: &str,
        id: &str,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        let mut tx = self.locked_service_account(org, id).await?;
        for (sql, at) in [
            (
                "UPDATE api_tokens SET revoked_at = $2
                  WHERE owner_subject = $1 AND revoked_at IS NULL",
                true,
            ),
            (
                "UPDATE service_accounts SET deleted_at = $2 WHERE principal_id = $1",
                true,
            ),
            (
                "DELETE FROM service_account_roles WHERE principal_id = $1",
                false,
            ),
        ] {
            let mut change = sqlx::query(sql).bind(id);
            if at {
                change = change.bind(event.at);
            }
            change.execute(&mut *tx).await.map_err(store_err)?;
        }
        commit_removal(tx, event).await
    }

    async fn put_service_account_token(
        &self,
        token: &PrincipalToken,
        hash: &str,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        let mut tx = self
            .locked_service_account(token.scope.org(), &token.owner_subject)
            .await?;
        insert_api_token(&mut *tx, token, hash)
            .await
            .map_err(|e| ServiceAccountError::Store(e.to_string()))?;
        commit_with(tx, event).await
    }
}
