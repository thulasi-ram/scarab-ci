//! [`PluginEndpointAddressStore`] on Postgres (ADR-0102, migration 0163).
//!
//! Lock order: the target's installation row, as every write of the plugin
//! store takes it first, then the address row.

use async_trait::async_trait;
use sqlx::Row;

use scarab_identity::{
    PluginEndpointAddress, PluginEndpointAddressChange, PluginEndpointAddressError,
    PluginEndpointAddressStore, PluginEndpointTarget, SecurityEvent, OAUTH_GRANT_IDLE_LIFETIME_MS,
};
use scarab_plugin::PluginManifest;

use crate::identity::oauth::end_grants_at_path;
use crate::security_events::insert_security_event;
use crate::PostgresDb;

type Tx = sqlx::Transaction<'static, sqlx::Postgres>;

/// `$1`'s addresses. The people of an address in use are those with a live
/// grant for it at `$3`; of an ended one, those whose grant ended with it.
const ADDRESSES: &str = "
    SELECT a.label, a.installation_id, a.endpoint_path, a.version, a.set_by, a.set_at,
           a.ended_at, a.installation_name,
           (SELECT COUNT(DISTINCT g.principal_subject)
              FROM oauth_grants g
             WHERE g.installation_id = a.installation_id
               AND g.resource = $2 || a.label
               AND g.revoked_at IS NOT DISTINCT FROM a.ended_at
               AND g.expires_at > COALESCE(a.ended_at, $3)
               AND g.last_used_at + $4 > COALESCE(a.ended_at, $3)) AS people
      FROM (SELECT p.*, n.name AS installation_name,
                   COALESCE(p.stopped_at, n.retired_at) AS ended_at
              FROM plugin_endpoint_addresses p
              JOIN plugin_installation_names n ON n.installation_id = p.installation_id
             WHERE p.org = $1) a
     ORDER BY a.label";

fn store_err(e: sqlx::Error) -> PluginEndpointAddressError {
    PluginEndpointAddressError::Store(e.to_string())
}

/// A write that the primary key or the index of endpoints refused lost to
/// another one.
fn write_err(e: sqlx::Error) -> PluginEndpointAddressError {
    match e.as_database_error() {
        Some(db) if db.is_unique_violation() => PluginEndpointAddressError::Changed,
        _ => store_err(e),
    }
}

/// Take the address row for this transaction and check that it is at the
/// version the caller judged. Answers whether it is there and stopped.
async fn lock_address(
    tx: &mut Tx,
    change: &PluginEndpointAddressChange<'_>,
) -> Result<Option<bool>, PluginEndpointAddressError> {
    let row: Option<(i64, bool)> = sqlx::query_as(
        "SELECT version, stopped_at IS NOT NULL FROM plugin_endpoint_addresses
          WHERE org = $1 AND label = $2 FOR UPDATE",
    )
    .bind(change.org)
    .bind(change.label)
    .fetch_optional(&mut **tx)
    .await
    .map_err(store_err)?;
    if row.map_or(0, |(version, _)| version) != change.expected_version {
        return Err(PluginEndpointAddressError::Changed);
    }
    Ok(row.map(|(_, stopped)| stopped))
}

/// End everything granted at the address, record `event` and commit.
async fn end_grants_and_commit(
    mut tx: Tx,
    change: &PluginEndpointAddressChange<'_>,
    reason: &str,
    event: &SecurityEvent,
) -> Result<(), PluginEndpointAddressError> {
    let ended = end_grants_at_path(&mut tx, change.org, change.url_path, reason, event.at)
        .await
        .map_err(store_err)?;
    let mut event = event.clone();
    event.detail["grants_revoked"] = ended.into();
    insert_security_event(&mut *tx, &event)
        .await
        .map_err(store_err)?;
    tx.commit().await.map_err(store_err)
}

#[async_trait]
impl PluginEndpointAddressStore for PostgresDb {
    async fn address_target(
        &self,
        org: &str,
        label: &str,
    ) -> Result<Option<PluginEndpointTarget>, PluginEndpointAddressError> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT a.installation_id, a.endpoint_path
               FROM plugin_endpoint_addresses a
               JOIN plugin_installations i ON i.id = a.installation_id AND i.org = a.org
              WHERE a.org = $1 AND a.label = $2 AND a.stopped_at IS NULL",
        )
        .bind(org)
        .bind(label)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        Ok(
            row.map(|(installation_id, endpoint_path)| PluginEndpointTarget {
                installation_id,
                endpoint_path,
            }),
        )
    }

    async fn addresses(
        &self,
        org: &str,
        url_prefix: &str,
        now_ms: i64,
    ) -> Result<Vec<PluginEndpointAddress>, PluginEndpointAddressError> {
        let rows = sqlx::query(ADDRESSES)
            .bind(org)
            .bind(url_prefix)
            .bind(now_ms)
            .bind(OAUTH_GRANT_IDLE_LIFETIME_MS)
            .fetch_all(self.pool())
            .await
            .map_err(store_err)?;
        Ok(rows
            .iter()
            .map(|r| PluginEndpointAddress {
                label: r.get("label"),
                target: PluginEndpointTarget {
                    installation_id: r.get("installation_id"),
                    endpoint_path: r.get("endpoint_path"),
                },
                installation_name: r.get("installation_name"),
                version: r.get("version"),
                set_by: r.get("set_by"),
                set_at: r.get("set_at"),
                ended_at: r.get("ended_at"),
                people: r.get("people"),
            })
            .collect())
    }

    async fn set_address(
        &self,
        change: PluginEndpointAddressChange<'_>,
        target: &PluginEndpointTarget,
        event: &SecurityEvent,
    ) -> Result<(), PluginEndpointAddressError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let manifest: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT manifest FROM plugin_installations WHERE id = $1 AND org = $2 FOR UPDATE",
        )
        .bind(&target.installation_id)
        .bind(change.org)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let registers = manifest
            .and_then(|m| PluginManifest::from_json(m).ok())
            .is_some_and(|m| m.endpoints().any(|e| e.path == target.endpoint_path));
        if !registers {
            return Err(PluginEndpointAddressError::NoSuchEndpoint);
        }
        lock_address(&mut tx, &change).await?;
        // Every address given to this endpoint waits for the installation's
        // lock above, so this sees the one given last. It may be this address
        // itself: pointing it where it points would only end its grants.
        let has: Option<String> = sqlx::query_scalar(
            "SELECT label FROM plugin_endpoint_addresses
              WHERE installation_id = $1 AND endpoint_path = $2 AND stopped_at IS NULL",
        )
        .bind(&target.installation_id)
        .bind(&target.endpoint_path)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        if let Some(label) = has {
            return Err(PluginEndpointAddressError::EndpointHasOne(label));
        }
        let written = sqlx::query(
            "INSERT INTO plugin_endpoint_addresses
                 (org, label, installation_id, endpoint_path, version, set_by, set_at)
             VALUES ($1, $2, $3, $4, $5 + 1, $6, $7)
             ON CONFLICT (org, label) DO UPDATE SET
                 installation_id = EXCLUDED.installation_id,
                 endpoint_path = EXCLUDED.endpoint_path,
                 version = EXCLUDED.version,
                 set_by = EXCLUDED.set_by,
                 set_at = EXCLUDED.set_at,
                 stopped_at = NULL
              WHERE plugin_endpoint_addresses.version = $5",
        )
        .bind(change.org)
        .bind(change.label)
        .bind(&target.installation_id)
        .bind(&target.endpoint_path)
        .bind(change.expected_version)
        .bind(&event.subject)
        .bind(event.at)
        .execute(&mut *tx)
        .await
        .map_err(write_err)?;
        // Two admins made the same new address: there was no row to lock.
        if written.rows_affected() == 0 {
            return Err(PluginEndpointAddressError::Changed);
        }
        end_grants_and_commit(tx, &change, "plugin address moved", event).await
    }

    async fn stop_address(
        &self,
        change: PluginEndpointAddressChange<'_>,
        event: &SecurityEvent,
    ) -> Result<(), PluginEndpointAddressError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        if lock_address(&mut tx, &change).await? != Some(false) {
            return Err(PluginEndpointAddressError::NotInUse);
        }
        sqlx::query(
            "UPDATE plugin_endpoint_addresses SET stopped_at = $3, version = version + 1
              WHERE org = $1 AND label = $2",
        )
        .bind(change.org)
        .bind(change.label)
        .bind(event.at)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        end_grants_and_commit(tx, &change, "plugin address stopped", event).await
    }
}
