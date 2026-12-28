//! [`PluginStore`] on Postgres (ADR-0072, migrations 0055 and 0056): the
//! PluginInstallation registry with its kill switch, its PluginConnections
//! and the broker journal. Migration 0068 adds an installation's storage
//! claim (ADR-0074 §7), and 0124 the last storage each installation had,
//! which a removal keeps; 0091 the manifest's source and the versions
//! upgrades replaced (ADR-0072 §10).
//!
//! **PluginConnections** (ADR-0072 §5, migration 0056; keyed by slot and
//! name since 0146, ADR 0097): a bind takes the installation row
//! `FOR UPDATE` before the connection row, and stores nothing for a slot the
//! manifest it reads there does not declare, a name other than `default` on
//! a slot without `multiple`, or a slot's 33rd connection; an upgrade that
//! drops `multiple` checks the slot's names under the same lock. A remove
//! takes the installation row too, and clears the link bindings made for
//! the connection. Migration 0150 adds a connection's suspension, written
//! under the connection row's lock. Uninstall takes the installation row before deleting
//! the connections (returning their credential keys, which live in the
//! SecretProvider). The broker's journal is append-only and keyed by
//! nothing it locks.
//!
//! [`PluginFrameSessionStore`] (migration 0121): one row per frame session,
//! keyed by the SHA-256 of its token.
//!
//! **Link bindings** (migration 0122; keyed by connection since 0152, ADR
//! 0097 §11): one base URL per (installation, link slot, connection). A bind
//! takes the installation row `FOR UPDATE` first, as a connection bind does,
//! and stores nothing for a slot the manifest it reads there does not
//! declare, nor for a connection that is not bound in a slot bound per
//! connection; the rows go with the installation (CASCADE), and an upgrade
//! deletes those of slots its manifest no longer declares.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::Row;

use scarab_identity::ChangeRecord;
use scarab_plugin::{
    connections_an_upgrade_deletes, link_bindings_an_upgrade_blocks, link_bindings_of_connections,
    validate_connection_name, BoundCredential, BrokerJournalEntry, BrokerJournalFilter,
    BrokerJournalPhase, BrokerJournalRecord, ConnectionSuspension, DelegatedCallJournalEntry,
    DelegatedCallSpend, DelegatedCallStore, DelegatedCallerHandle, InstallationState,
    Installations, LinkKey, LinkSlotState, PluginConnection, PluginConnectionAuthScheme,
    PluginFrameSession, PluginFrameSessionStore, PluginInstallation, PluginInstallationVersion,
    PluginLinkBinding, PluginManifest, PluginStorage, PluginStorageState, PluginStore,
    PluginStoreError, PluginUninstall, PluginUpgrade, PluginUpgraded, RuntimeStatus,
    StoredInstallation, UiExtensionPoint, UnreadableInstallation, UpgradeBase, DEFAULT_CONNECTION,
    FRAME_SESSION_IDLE_MS, MAX_CONNECTIONS_PER_SLOT, PAGE_DEFAULT_LIMIT, PAGE_MAX_LIMIT,
};

use crate::identity::step_up::record_change;
use crate::PostgresDb;

/// SQLSTATE `lock_not_available`: a lock wait passed `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";

/// A sqlx error as the plugin store reports it. No connection free in time
/// and a lock wait past `lock_timeout` are [`PluginStoreError::Busy`] —
/// transient, nothing recorded — so the broker can answer 503 + Retry-After
/// instead of a 500 that reads like a bug.
fn plugin_store_err(e: sqlx::Error) -> PluginStoreError {
    match &e {
        sqlx::Error::PoolTimedOut => {
            PluginStoreError::Busy("no database connection was free in time".into())
        }
        sqlx::Error::Database(d) if d.code().as_deref() == Some(LOCK_NOT_AVAILABLE) => {
            PluginStoreError::Busy("a lock wait passed its timeout".into())
        }
        _ => PluginStoreError::Store(e.to_string()),
    }
}

/// A page size as the store applies it: 0 = the default, never more than
/// the maximum.
fn page_limit(limit: usize) -> i64 {
    let limit = if limit == 0 {
        PAGE_DEFAULT_LIMIT
    } else {
        limit.min(PAGE_MAX_LIMIT)
    };
    limit as i64
}

fn saturating_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

const INSTALLATION_COLUMNS: &str = "id, org, name, plugin, image, manifest, manifest_sha256, \
     config, state, state_version, runtime_status, runtime_message, probe_passed_at, approved_by, \
     approved_at, killed_by, killed_at, storage_claim, storage_mount_path, manifest_source, \
     manifest_connection";

/// One `plugin_installations` row back into the domain, or the columns of it
/// this binary can read. A row whose manifest, config, state or storage it
/// cannot read is reported, never defaulted: a guessed manifest would be an
/// approval nobody gave.
fn installation_from_row(
    r: &sqlx::postgres::PgRow,
) -> Result<PluginInstallation, Box<UnreadableInstallation>> {
    let manifest: Value = r.get("manifest");
    let state: String = r.get("state");
    let runtime_status: String = r.get("runtime_status");
    let read = read_parts(r, &manifest, &state, &runtime_status);
    let (state, runtime_status) = (
        InstallationState::parse(&state),
        RuntimeStatus::parse(&runtime_status),
    );
    match (read, state, runtime_status) {
        (Ok((manifest, config, storage)), Some(state), Some(runtime_status)) => {
            Ok(PluginInstallation {
                id: r.get("id"),
                org: r.get("org"),
                name: r.get("name"),
                plugin: r.get("plugin"),
                image: r.get("image"),
                manifest,
                manifest_sha256: r.get("manifest_sha256"),
                source: r.get("manifest_source"),
                source_connection: r.get("manifest_connection"),
                config,
                state,
                state_version: r.get("state_version"),
                runtime_status,
                runtime_message: r.get("runtime_message"),
                probe_passed_at: r.get("probe_passed_at"),
                approved_by: r.get("approved_by"),
                approved_at: r.get("approved_at"),
                killed_by: r.get("killed_by"),
                killed_at: r.get("killed_at"),
                storage,
            })
        }
        (read, state, runtime_status) => Err(Box::new(UnreadableInstallation {
            id: r.get("id"),
            org: r.get("org"),
            name: r.get("name"),
            plugin: r.get("plugin"),
            image: r.get("image"),
            manifest_sha256: r.get("manifest_sha256"),
            source: r.get("manifest_source"),
            source_connection: r.get("manifest_connection"),
            state,
            state_version: r.get("state_version"),
            runtime_status,
            runtime_message: r.get("runtime_message"),
            probe_passed_at: r.get("probe_passed_at"),
            approved_by: r.get("approved_by"),
            approved_at: r.get("approved_at"),
            killed_by: r.get("killed_by"),
            killed_at: r.get("killed_at"),
            minimum_scarab_version: scarab_plugin::stated_minimum_version(&manifest),
            detail: read.err().unwrap_or_default(),
        })),
    }
}

type InstallationParts = (
    PluginManifest,
    BTreeMap<String, String>,
    Option<PluginStorage>,
);

/// The parts of a `plugin_installations` row a newer server may have written
/// in a way this binary does not know, or which of them it cannot read and
/// why.
fn read_parts(
    r: &sqlx::postgres::PgRow,
    manifest: &Value,
    state: &str,
    runtime_status: &str,
) -> Result<InstallationParts, String> {
    let manifest =
        PluginManifest::from_json(manifest.clone()).map_err(|e| format!("manifest: {e}"))?;
    let config =
        serde_json::from_value(r.get::<Value, _>("config")).map_err(|e| format!("config: {e}"))?;
    if InstallationState::parse(state).is_none() {
        return Err(format!("state: {state:?}"));
    }
    if RuntimeStatus::parse(runtime_status).is_none() {
        return Err(format!("runtime status: {runtime_status:?}"));
    }
    let storage = match (
        r.get::<Option<String>, _>("storage_claim"),
        r.get::<Option<String>, _>("storage_mount_path"),
    ) {
        (Some(claim), Some(mount_path)) => {
            let storage = PluginStorage { claim, mount_path };
            storage.validate().map_err(|e| format!("storage: {e}"))?;
            Some(storage)
        }
        (None, None) => None,
        (claim, path) => {
            return Err(format!(
                "storage: claim {claim:?} without mount path {path:?} or the reverse"
            ))
        }
    };
    Ok((manifest, config, storage))
}

/// A row for a caller that keeps the unreadable ones.
fn stored_from_row(r: &sqlx::postgres::PgRow) -> StoredInstallation {
    match installation_from_row(r) {
        Ok(i) => StoredInstallation::Readable(Box::new(i)),
        Err(u) => StoredInstallation::Unreadable(u),
    }
}

const LINK_BINDING_COLUMNS: &str =
    "installation_id, slot, connection, base_url, updated_by, updated_at";

/// After a `gone` CTE of deleted link bindings: keep each one's base URL as
/// its last (`plugin_link_last_base_urls`), so it stands as cleared. The
/// caller holds the installation row's lock (the module's lock order): the
/// foreign key check takes a share of it.
const REMEMBER_GONE_LINKS: &str =
    "INSERT INTO plugin_link_last_base_urls (installation_id, slot, connection, base_url)
     SELECT installation_id, slot, connection, base_url FROM gone
     ON CONFLICT (installation_id, slot, connection) DO UPDATE SET base_url = EXCLUDED.base_url";

/// Forget the link bindings `(slot, connection)` of `$1` in `$2`/`$3`, and
/// their last base URLs: the links made for connections that are gone (ADR
/// 0097 §11). Not kept as cleared: names are fixed once bound, so a new
/// connection bound later under the same name is another connection, and
/// its first link asks for a step-up as any never set does. Under the
/// installation row's lock.
const FORGET_LINKS_OF_GONE_CONNECTIONS: &str = "WITH k AS (
         SELECT * FROM unnest($2::text[], $3::text[]) AS k(slot, connection)
     ), gone AS (
         DELETE FROM plugin_link_bindings b USING k
          WHERE b.installation_id = $1 AND b.slot = k.slot AND b.connection = k.connection
     )
     DELETE FROM plugin_link_last_base_urls l USING k
      WHERE l.installation_id = $1 AND l.slot = k.slot AND l.connection = k.connection";

/// [`FORGET_LINKS_OF_GONE_CONNECTIONS`] for `keys` (link slot, connection).
async fn forget_links_of_gone_connections(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    installation_id: &str,
    keys: Vec<LinkKey>,
) -> Result<(), PluginStoreError> {
    if keys.is_empty() {
        return Ok(());
    }
    let (slots, connections): (Vec<String>, Vec<String>) = keys.into_iter().unzip();
    sqlx::query(FORGET_LINKS_OF_GONE_CONNECTIONS)
        .bind(installation_id)
        .bind(&slots)
        .bind(&connections)
        .execute(&mut **tx)
        .await
        .map_err(plugin_store_err)?;
    Ok(())
}

/// One `plugin_link_bindings` row back into the domain.
fn link_binding_from_row(r: &sqlx::postgres::PgRow) -> PluginLinkBinding {
    PluginLinkBinding {
        installation_id: r.get("installation_id"),
        slot: r.get("slot"),
        connection: r.get("connection"),
        base_url: r.get("base_url"),
        updated_by: r.get("updated_by"),
        updated_at: r.get("updated_at"),
    }
}

/// Where one link slot stands for one connection, its rows locked to the
/// end of `tx`.
async fn link_slot_state(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    installation_id: &str,
    slot: &str,
    connection: &str,
) -> Result<LinkSlotState, PluginStoreError> {
    let sql = format!(
        "SELECT {LINK_BINDING_COLUMNS} FROM plugin_link_bindings
          WHERE installation_id = $1 AND slot = $2 AND connection = $3 FOR UPDATE"
    );
    let binding = sqlx::query(&sql)
        .bind(installation_id)
        .bind(slot)
        .bind(connection)
        .fetch_optional(&mut **tx)
        .await
        .map_err(plugin_store_err)?
        .as_ref()
        .map(link_binding_from_row);
    let last: Option<String> = sqlx::query_scalar(
        "SELECT base_url FROM plugin_link_last_base_urls
          WHERE installation_id = $1 AND slot = $2 AND connection = $3 FOR UPDATE",
    )
    .bind(installation_id)
    .bind(slot)
    .bind(connection)
    .fetch_optional(&mut **tx)
    .await
    .map_err(plugin_store_err)?;
    Ok(LinkSlotState::of(binding, last))
}

/// The id of the installation `name` in `org` and where its storage stands,
/// read in one statement. The current storage is read first, so storage a
/// server before 0124 set (it writes no last storage) stands as set.
///
/// A writer takes the installation row's lock in a statement of its own
/// first, then calls this: under READ COMMITTED a `FOR UPDATE` that waited
/// re-reads only the row it locked, not the joined last storage, so one
/// statement that locked and joined would miss a last storage written while
/// it waited.
async fn storage_state(
    conn: &mut sqlx::PgConnection,
    org: &str,
    name: &str,
) -> Result<Option<(String, PluginStorageState)>, PluginStoreError> {
    let Some(r) = sqlx::query(
        "SELECT i.id, i.storage_claim, i.storage_mount_path,
                l.claim AS last_claim, l.mount_path AS last_mount_path
           FROM plugin_installations i
           LEFT JOIN plugin_last_storages l ON l.installation_id = i.id
          WHERE i.org = $1 AND i.name = $2",
    )
    .bind(org)
    .bind(name)
    .fetch_optional(conn)
    .await
    .map_err(plugin_store_err)?
    else {
        return Ok(None);
    };
    let storage = |claim: &str, mount_path: &str| -> Option<PluginStorage> {
        Some(PluginStorage {
            claim: r.get::<Option<String>, _>(claim)?,
            mount_path: r.get::<Option<String>, _>(mount_path)?,
        })
    };
    let state = match (
        storage("storage_claim", "storage_mount_path"),
        storage("last_claim", "last_mount_path"),
    ) {
        (Some(current), _) => PluginStorageState::Set(current),
        (None, Some(last)) => PluginStorageState::Removed { last },
        (None, None) => PluginStorageState::NeverSet,
    };
    Ok(Some((r.get("id"), state)))
}

const CONNECTION_COLUMNS: &str = "installation_id, slot, name, base_url, auth_scheme, \
     credential_ref, ca_pem, updated_by, updated_at, suspended_at, suspended_by";

/// One `plugin_slot_connections` row back into the domain. An auth scheme this
/// binary does not know is reported, never defaulted: injecting a credential
/// the wrong way is not a safe guess.
fn connection_from_row(r: &sqlx::postgres::PgRow) -> Result<PluginConnection, PluginStoreError> {
    let scheme: String = r.get("auth_scheme");
    let auth_scheme = PluginConnectionAuthScheme::parse(&scheme).ok_or_else(|| {
        PluginStoreError::UnreadableConnection {
            slot: r.get("slot"),
            name: r.get("name"),
            auth_scheme: scheme.clone(),
        }
    })?;
    Ok(PluginConnection {
        installation_id: r.get("installation_id"),
        slot: r.get("slot"),
        name: r.get("name"),
        base_url: r.get("base_url"),
        auth_scheme,
        credential_ref: r.get("credential_ref"),
        ca_pem: r.get("ca_pem"),
        updated_by: r.get("updated_by"),
        updated_at: r.get("updated_at"),
        // Both or neither (the table's CHECK).
        suspended: match (
            r.get::<Option<String>, _>("suspended_by"),
            r.get::<Option<i64>, _>("suspended_at"),
        ) {
            (Some(by), Some(at)) => Some(ConnectionSuspension { by, at }),
            _ => None,
        },
    })
}

/// The manifest of installation `id`, its row locked to the end of `tx`
/// (the module's lock order: the installation row first). `None` if it is
/// gone.
async fn locked_manifest(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
) -> Result<Option<PluginManifest>, PluginStoreError> {
    let sql =
        format!("SELECT {INSTALLATION_COLUMNS} FROM plugin_installations WHERE id = $1 FOR UPDATE");
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(plugin_store_err)?;
    Ok(row
        .as_ref()
        .map(installation_from_row)
        .transpose()?
        .map(|i| i.manifest))
}

#[async_trait]
impl PluginStore for PostgresDb {
    async fn install(
        &self,
        installation: &PluginInstallation,
    ) -> Result<PluginInstallation, PluginStoreError> {
        installation
            .validate()
            .map_err(|e| PluginStoreError::Invalid(e.to_string()))?;
        let manifest = serde_json::to_value(&installation.manifest)
            .map_err(|e| PluginStoreError::Store(e.to_string()))?;
        let config = serde_json::to_value(&installation.config)
            .map_err(|e| PluginStoreError::Store(e.to_string()))?;
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // Claim the name in the ledger first: its PRIMARY KEY is what makes a
        // name single-use per Org for good, live or retired. `DO NOTHING`
        // covers both the name and the id constraint; which one hit is read
        // back below.
        let claimed = sqlx::query(
            "INSERT INTO plugin_installation_names (org, name, installation_id, installed_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT DO NOTHING",
        )
        .bind(&installation.org)
        .bind(&installation.name)
        .bind(&installation.id)
        .bind(installation.approved_at)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?
        .rows_affected();
        if claimed == 0 {
            let retired: Option<Option<i64>> = sqlx::query_scalar(
                "SELECT retired_at FROM plugin_installation_names WHERE org = $1 AND name = $2",
            )
            .bind(&installation.org)
            .bind(&installation.name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
            return Err(match retired {
                Some(Some(_)) => PluginStoreError::NameRetired(installation.name.clone()),
                Some(None) => PluginStoreError::NameTaken(installation.name.clone()),
                None => PluginStoreError::IdTaken,
            });
        }
        sqlx::query(
            "INSERT INTO plugin_installations
                 (org, name, id, plugin, image, manifest, manifest_sha256, config, state,
                  runtime_status, runtime_message, probe_passed_at, approved_by, approved_at,
                  killed_by, killed_at, storage_claim, storage_mount_path, manifest_source,
                  manifest_connection)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                     $17, $18, $19, $20)",
        )
        .bind(&installation.org)
        .bind(&installation.name)
        .bind(&installation.id)
        .bind(&installation.plugin)
        .bind(&installation.image)
        .bind(manifest)
        .bind(&installation.manifest_sha256)
        .bind(config)
        .bind(installation.state.as_str())
        .bind(installation.runtime_status.as_str())
        .bind(&installation.runtime_message)
        .bind(installation.probe_passed_at)
        .bind(&installation.approved_by)
        .bind(installation.approved_at)
        .bind(&installation.killed_by)
        .bind(installation.killed_at)
        .bind(installation.storage.as_ref().map(|s| s.claim.as_str()))
        .bind(installation.storage.as_ref().map(|s| s.mount_path.as_str()))
        .bind(&installation.source)
        .bind(&installation.source_connection)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(installation.clone())
    }

    async fn installation(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<PluginInstallation>, PluginStoreError> {
        let sql = format!(
            "SELECT {INSTALLATION_COLUMNS} FROM plugin_installations WHERE org = $1 AND name = $2"
        );
        let row = sqlx::query(&sql)
            .bind(org)
            .bind(name)
            .fetch_optional(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(row.as_ref().map(installation_from_row).transpose()?)
    }

    async fn installation_by_id(
        &self,
        id: &str,
    ) -> Result<Option<PluginInstallation>, PluginStoreError> {
        let sql = format!("SELECT {INSTALLATION_COLUMNS} FROM plugin_installations WHERE id = $1");
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(row.as_ref().map(installation_from_row).transpose()?)
    }

    async fn installations(&self, org: &str) -> Result<Installations, PluginStoreError> {
        let sql = format!(
            "SELECT {INSTALLATION_COLUMNS} FROM plugin_installations WHERE org = $1 ORDER BY name"
        );
        let rows = sqlx::query(&sql)
            .bind(org)
            .fetch_all(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(rows.iter().map(stored_from_row).collect())
    }

    async fn all_installations(&self) -> Result<Installations, PluginStoreError> {
        let sql = format!("SELECT {INSTALLATION_COLUMNS} FROM plugin_installations ORDER BY id");
        let rows = sqlx::query(&sql)
            .fetch_all(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(rows.iter().map(stored_from_row).collect())
    }

    async fn set_installation_storage(
        &self,
        org: &str,
        name: &str,
        storage: Option<&PluginStorage>,
        expected: &PluginStorageState,
    ) -> Result<Option<PluginInstallation>, PluginStoreError> {
        if let Some(storage) = storage {
            storage
                .validate()
                .map_err(|e| PluginStoreError::Invalid(e.to_string()))?;
        }
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row first (the module's lock order), held to
        // commit: a concurrent set, removal or uninstall waits for it. The
        // state is read after, in a statement of its own, so it sees what a
        // writer that held the lock committed.
        let locked: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM plugin_installations WHERE org = $1 AND name = $2 FOR UPDATE",
        )
        .bind(org)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        if locked.is_none() {
            return Ok(None);
        }
        let Some((id, current)) = storage_state(&mut tx, org, name).await? else {
            return Ok(None);
        };
        // Conditional on where the storage stood when the caller judged the
        // change, current and last alike: whether it needed a step-up was
        // decided from that (ADR-0073 §3). A set and a removal between that
        // read and this one leave the current storage as it was, but not
        // the last.
        if current != *expected {
            return Err(PluginStoreError::Changed(name.to_string()));
        }
        let sql = format!(
            "UPDATE plugin_installations
                SET storage_claim = $2, storage_mount_path = $3
              WHERE id = $1
             RETURNING {INSTALLATION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(&id)
            .bind(storage.map(|s| s.claim.as_str()))
            .bind(storage.map(|s| s.mount_path.as_str()))
            .fetch_one(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        // The storage set, or the storage removed, is the last from now on.
        // A removal writes it too: storage a server before 0124 set has no
        // row, or an older one.
        let removed = match &current {
            PluginStorageState::Set(s) => Some(s),
            PluginStorageState::NeverSet | PluginStorageState::Removed { .. } => None,
        };
        if let Some(last) = storage.or(removed) {
            sqlx::query(
                "INSERT INTO plugin_last_storages (installation_id, claim, mount_path)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (installation_id) DO UPDATE SET
                     claim = EXCLUDED.claim,
                     mount_path = EXCLUDED.mount_path",
            )
            .bind(&id)
            .bind(&last.claim)
            .bind(&last.mount_path)
            .execute(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        }
        let updated = installation_from_row(&row)?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(Some(updated))
    }

    async fn storage_state(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<PluginStorageState>, PluginStoreError> {
        let mut conn = self.pool().acquire().await.map_err(plugin_store_err)?;
        Ok(storage_state(&mut conn, org, name)
            .await?
            .map(|(_, state)| state))
    }

    async fn upgrade_installation(
        &self,
        org: &str,
        name: &str,
        expected: &UpgradeBase,
        upgrade: &PluginUpgrade,
    ) -> Result<Option<PluginUpgraded>, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row's lock FIRST (the module's lock order), held
        // to commit: a connection bind waits for it, so it cannot bind a slot
        // this upgrade is about to drop.
        let sql = format!(
            "SELECT {INSTALLATION_COLUMNS} FROM plugin_installations
              WHERE org = $1 AND name = $2 FOR UPDATE"
        );
        let Some(row) = sqlx::query(&sql)
            .bind(org)
            .bind(name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(plugin_store_err)?
        else {
            return Ok(None);
        };
        let current = installation_from_row(&row)?;
        // Conditional on the manifest and image the caller judged the
        // upgrade against: whether it needed a step-up was decided from both
        // (ADR-0073 §3). Read under the installation's lock, which every
        // upgrade takes, so an upgrade that landed after the caller's read
        // is never undone by this one.
        if UpgradeBase::of(&current) != *expected {
            return Err(PluginStoreError::Changed(name.to_string()));
        }
        // The version installed: nothing is replaced, approved or restarted.
        // Only where it was read is recorded, when that changed.
        if current.image == upgrade.image && current.manifest_sha256 == upgrade.manifest_sha256 {
            let mut installation = current;
            if installation.source.as_deref() != Some(upgrade.source.as_str())
                || installation.source_connection != upgrade.source_connection
            {
                let sql = format!(
                    "UPDATE plugin_installations
                        SET manifest_source = $2, manifest_connection = $3
                      WHERE id = $1
                     RETURNING {INSTALLATION_COLUMNS}"
                );
                let row = sqlx::query(&sql)
                    .bind(&installation.id)
                    .bind(&upgrade.source)
                    .bind(&upgrade.source_connection)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(plugin_store_err)?;
                installation = installation_from_row(&row)?;
            }
            tx.commit().await.map_err(plugin_store_err)?;
            return Ok(Some(PluginUpgraded {
                installation,
                replaced: false,
                connection_credential_refs: Vec::new(),
            }));
        }
        let mut next = current.clone();
        next.image = upgrade.image.clone();
        next.manifest = upgrade.manifest.clone();
        next.manifest_sha256 = upgrade.manifest_sha256.clone();
        next.source = Some(upgrade.source.clone());
        next.source_connection = upgrade.source_connection.clone();
        // A key the new manifest no longer declares is configuration nobody
        // approved for it.
        next.config
            .retain(|k, _| upgrade.manifest.config_keys.iter().any(|d| d == k));
        next.approved_by = upgrade.approved_by.clone();
        next.approved_at = upgrade.approved_at;
        next.validate()
            .map_err(|e| PluginStoreError::Invalid(e.to_string()))?;

        // What the upgrade deletes, decided from the rows read under the
        // installation's lock (which every bind takes first, so none lands
        // between this read and the delete) by the function the upgrade
        // review uses: a slot dropped, or a scheme its slot no longer lists.
        // Refused, writing nothing, while a slot kept without `multiple`
        // holds another name than `default`.
        let sql = format!(
            "SELECT {CONNECTION_COLUMNS} FROM plugin_slot_connections
              WHERE installation_id = $1 ORDER BY slot, name FOR UPDATE"
        );
        let bound = sqlx::query(&sql)
            .bind(&current.id)
            .fetch_all(&mut *tx)
            .await
            .map_err(plugin_store_err)?
            .iter()
            .map(connection_from_row)
            .collect::<Result<Vec<_>, _>>()?;
        let gone = connections_an_upgrade_deletes(&upgrade.manifest, &bound)
            .map_err(PluginStoreError::Conflict)?;
        // Refused, writing nothing, while a link slot kept bound per
        // connection of another slot, or of none, holds a link for a name
        // other than `default` (ADR 0097 §11), from the rows read under the
        // same lock.
        let sql = format!(
            "SELECT {LINK_BINDING_COLUMNS} FROM plugin_link_bindings
              WHERE installation_id = $1 ORDER BY slot, connection FOR UPDATE"
        );
        let links: Vec<PluginLinkBinding> = sqlx::query(&sql)
            .bind(&current.id)
            .fetch_all(&mut *tx)
            .await
            .map_err(plugin_store_err)?
            .iter()
            .map(link_binding_from_row)
            .collect();
        link_bindings_an_upgrade_blocks(&current.manifest, &upgrade.manifest, &links)
            .map_err(PluginStoreError::Conflict)?;
        // The links made for them, under either manifest: a link slot the
        // upgrade drops with its connection slot is in the installed one
        // only.
        let mut gone_links = link_bindings_of_connections(&current.manifest, &gone);
        gone_links.extend(link_bindings_of_connections(&upgrade.manifest, &gone));
        gone_links.sort();
        gone_links.dedup();
        let (gone_slots, gone_names): (Vec<String>, Vec<String>) = gone.into_iter().unzip();

        let manifest = |m: &PluginManifest| {
            serde_json::to_value(m).map_err(|e| PluginStoreError::Store(e.to_string()))
        };
        sqlx::query(
            "INSERT INTO plugin_installation_versions
                 (installation_id, image, manifest, manifest_sha256, manifest_source,
                  manifest_connection, approved_by, approved_at, replaced_by, replaced_at,
                  step_up_ref)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&current.id)
        .bind(&current.image)
        .bind(manifest(&current.manifest)?)
        .bind(&current.manifest_sha256)
        .bind(&current.source)
        .bind(&current.source_connection)
        .bind(&current.approved_by)
        .bind(current.approved_at)
        .bind(&upgrade.approved_by)
        .bind(upgrade.approved_at)
        .bind(&upgrade.step_up_ref)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;

        // The connections decided above go; their secrets are the caller's to
        // delete.
        let mut connection_credential_refs: Vec<String> = sqlx::query_scalar(
            "DELETE FROM plugin_slot_connections c
              USING unnest($2::text[], $3::text[]) AS k(slot, name)
              WHERE c.installation_id = $1 AND c.slot = k.slot AND c.name = k.name
             RETURNING c.credential_ref",
        )
        .bind(&current.id)
        .bind(&gone_slots)
        .bind(&gone_names)
        .fetch_all(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        connection_credential_refs.sort();
        // A dropped link slot keeps its last base URL, as a clear does: a
        // later manifest that declares it again finds it cleared, not never
        // set, so setting it to another URL still needs a step-up.
        let links: Vec<String> = upgrade.manifest.links.keys().cloned().collect();
        sqlx::query(&format!(
            "WITH gone AS (
                 DELETE FROM plugin_link_bindings
                  WHERE installation_id = $1 AND NOT (slot = ANY($2))
                 RETURNING installation_id, slot, connection, base_url
             )
             {REMEMBER_GONE_LINKS}"
        ))
        .bind(&current.id)
        .bind(&links)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        // The links of the connections that went go with them, last base
        // URLs and all: after the statement above, which would otherwise
        // keep those of a dropped link slot, so a connection bound later
        // under the same name never inherits one.
        forget_links_of_gone_connections(&mut tx, &current.id, gone_links).await?;

        // A new image is new code: the runtime proves isolation again before
        // it starts (ADR-0072 §9), and the state version moves so a status
        // the runtime decided for the old image is refused.
        let config = serde_json::to_value(&next.config)
            .map_err(|e| PluginStoreError::Store(e.to_string()))?;
        let sql = format!(
            "UPDATE plugin_installations SET
                 image = $3, manifest = $4, manifest_sha256 = $5, config = $6,
                 manifest_source = $7, manifest_connection = $8,
                 approved_by = $9, approved_at = $10,
                 state_version = state_version + 1,
                 runtime_status = 'pending', runtime_message = '', probe_passed_at = NULL
             WHERE org = $1 AND name = $2
             RETURNING {INSTALLATION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(org)
            .bind(name)
            .bind(&next.image)
            .bind(manifest(&next.manifest)?)
            .bind(&next.manifest_sha256)
            .bind(config)
            .bind(&next.source)
            .bind(&next.source_connection)
            .bind(&next.approved_by)
            .bind(next.approved_at)
            .fetch_one(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        let installation = installation_from_row(&row)?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(Some(PluginUpgraded {
            installation,
            replaced: true,
            connection_credential_refs,
        }))
    }

    async fn installation_versions(
        &self,
        installation_id: &str,
    ) -> Result<Vec<PluginInstallationVersion>, PluginStoreError> {
        let rows = sqlx::query(
            "SELECT installation_id, image, manifest, manifest_sha256, manifest_source,
                    manifest_connection, approved_by, approved_at, replaced_by, replaced_at,
                    step_up_ref
               FROM plugin_installation_versions
              WHERE installation_id = $1
              ORDER BY id",
        )
        .bind(installation_id)
        .fetch_all(self.pool())
        .await
        .map_err(plugin_store_err)?;
        rows.iter()
            .map(|r| {
                let manifest: PluginManifest =
                    PluginManifest::from_json(r.get::<Value, _>("manifest")).map_err(|e| {
                        PluginStoreError::Store(format!(
                            "plugin installation {installation_id}: unreadable earlier \
                             manifest: {e}"
                        ))
                    })?;
                Ok(PluginInstallationVersion {
                    installation_id: r.get("installation_id"),
                    image: r.get("image"),
                    manifest,
                    manifest_sha256: r.get("manifest_sha256"),
                    source: r.get("manifest_source"),
                    source_connection: r.get("manifest_connection"),
                    approved_by: r.get("approved_by"),
                    approved_at: r.get("approved_at"),
                    replaced_by: r.get("replaced_by"),
                    replaced_at: r.get("replaced_at"),
                    step_up_ref: r.get("step_up_ref"),
                })
            })
            .collect()
    }

    async fn set_runtime_status(
        &self,
        id: &str,
        decided_in: InstallationState,
        decided_at_version: i64,
        status: RuntimeStatus,
        message: &str,
        probe_passed_at: Option<i64>,
    ) -> Result<bool, PluginStoreError> {
        // Guarded by the state and state version the runtime decided in: a
        // kill or enable that committed meanwhile wins, and the runtime
        // decides again next pass.
        let written = sqlx::query(
            "UPDATE plugin_installations
                SET runtime_status = $3, runtime_message = $4, probe_passed_at = $5
              WHERE id = $1 AND state = $2 AND state_version = $6",
        )
        .bind(id)
        .bind(decided_in.as_str())
        .bind(status.as_str())
        .bind(message)
        .bind(probe_passed_at)
        .bind(decided_at_version)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?
        .rows_affected();
        Ok(written == 1)
    }

    async fn set_installation_state(
        &self,
        org: &str,
        name: &str,
        state: InstallationState,
        by: &str,
        at: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<StoredInstallation>, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        let before: Option<String> = sqlx::query_scalar(
            "SELECT state FROM plugin_installations WHERE org = $1 AND name = $2 FOR UPDATE",
        )
        .bind(org)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        let Some(before) = before else {
            return Ok(None);
        };
        // A repeat kill keeps the first `killed_by`/`killed_at`: who stopped
        // it is the fact worth keeping. Enabling clears both.
        //
        // Enabling a KILLED installation also forgets its last probe: the
        // runtime must prove isolation again before the workload starts
        // (ADR-0072 §9, "at every start"). An enable of one already enabled
        // changes nothing. (Every SET expression reads the row as it was.)
        let sql = format!(
            "UPDATE plugin_installations SET
                 state = $3,
                 state_version = state_version + CASE WHEN state = $3 THEN 0 ELSE 1 END,
                 killed_by = CASE WHEN $3 = 'killed' THEN COALESCE(killed_by, $4) END,
                 killed_at = CASE WHEN $3 = 'killed' THEN COALESCE(killed_at, $5) END,
                 runtime_status = CASE WHEN $3 = 'enabled' AND state = 'killed'
                                       THEN 'pending' ELSE runtime_status END,
                 runtime_message = CASE WHEN $3 = 'enabled' AND state = 'killed'
                                        THEN '' ELSE runtime_message END,
                 probe_passed_at = CASE WHEN $3 = 'enabled' AND state = 'killed'
                                        THEN NULL ELSE probe_passed_at END
             WHERE org = $1 AND name = $2
             RETURNING {INSTALLATION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(org)
            .bind(name)
            .bind(state.as_str())
            .bind(by)
            .bind(at)
            .fetch_one(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        if before != state.as_str() {
            record_change(&mut tx, record)
                .await
                .map_err(plugin_store_err)?;
        }
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(Some(stored_from_row(&row)))
    }

    async fn uninstall(
        &self,
        org: &str,
        name: &str,
        by: &str,
        at: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<PluginUninstall>, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row's lock FIRST, so a connection bind (which
        // takes it before any connection row) cannot slip a credential in
        // between.
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM plugin_installations WHERE org = $1 AND name = $2 FOR UPDATE",
        )
        .bind(org)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        let Some(id) = id else {
            return Ok(None);
        };
        // The connections' secret keys, read as the rows go: the secrets live
        // in another store, so the caller deletes them (ADR-0072 §5).
        let mut connection_credential_refs: Vec<String> = sqlx::query_scalar(
            "DELETE FROM plugin_slot_connections WHERE installation_id = $1
             RETURNING credential_ref",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        connection_credential_refs.sort();
        crate::identity::oauth::revoke_installation_grants(&mut tx, &id, at)
            .await
            .map_err(plugin_store_err)?;
        sqlx::query("DELETE FROM plugin_installations WHERE id = $1")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        sqlx::query(
            "UPDATE plugin_installation_names SET retired_at = $3, retired_by = $4
             WHERE org = $1 AND name = $2",
        )
        .bind(org)
        .bind(name)
        .bind(at)
        .bind(by)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        record_change(&mut tx, record)
            .await
            .map_err(plugin_store_err)?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(Some(PluginUninstall {
            connection_credential_refs,
        }))
    }

    async fn put_connection(
        &self,
        connection: &PluginConnection,
    ) -> Result<Option<String>, PluginStoreError> {
        let c = connection;
        if c.slot.is_empty()
            || c.credential_ref.is_empty()
            || !(c.base_url.starts_with("http://") || c.base_url.starts_with("https://"))
        {
            return Err(PluginStoreError::Invalid(
                "a plugin connection needs a slot, an http(s) base URL and a credential".into(),
            ));
        }
        validate_connection_name(&c.name).map_err(|e| PluginStoreError::Invalid(e.to_string()))?;
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row first (the module's lock order), held to
        // commit: an uninstall that holds it wins and this finds nothing, and
        // one that comes later sees — and deletes — the binding written here.
        // The slot, and whether it may hold this name, are read from the
        // manifest under that lock, as a link bind checks: a bind that raced
        // an upgrade dropping the slot or its `multiple` stores nothing, and
        // two binds of new names count the slot's connections one at a time.
        let Some(manifest) = locked_manifest(&mut tx, &c.installation_id).await? else {
            return Err(PluginStoreError::NotFound);
        };
        let Some(slot) = manifest.connections.iter().find(|s| s.name == c.slot) else {
            return Err(PluginStoreError::NotFound);
        };
        if c.name != DEFAULT_CONNECTION && !slot.multiple {
            return Err(PluginStoreError::Invalid(format!(
                "connection slot `{}` holds only `{DEFAULT_CONNECTION}`: its manifest does not \
                 declare `multiple`",
                c.slot
            )));
        }
        let previous: Option<String> = sqlx::query_scalar(
            "SELECT credential_ref FROM plugin_slot_connections
              WHERE installation_id = $1 AND slot = $2 AND name = $3 FOR UPDATE",
        )
        .bind(&c.installation_id)
        .bind(&c.slot)
        .bind(&c.name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        if previous.is_none() {
            let held: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM plugin_slot_connections
                  WHERE installation_id = $1 AND slot = $2",
            )
            .bind(&c.installation_id)
            .bind(&c.slot)
            .fetch_one(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
            if held >= MAX_CONNECTIONS_PER_SLOT as i64 {
                return Err(PluginStoreError::Conflict(format!(
                    "connection slot `{}` holds {MAX_CONNECTIONS_PER_SLOT} connections, the most \
                     a slot may hold: remove one before binding `{}`",
                    c.slot, c.name
                )));
            }
        }
        // Replaced whole: destination, credential handle and CA move together
        // (ADR-0072 §5 — the destination is part of the authority).
        sqlx::query(
            "INSERT INTO plugin_slot_connections
                 (installation_id, slot, name, base_url, auth_scheme, credential_ref, ca_pem,
                  updated_by, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (installation_id, slot, name) DO UPDATE SET
                 base_url = EXCLUDED.base_url,
                 auth_scheme = EXCLUDED.auth_scheme,
                 credential_ref = EXCLUDED.credential_ref,
                 ca_pem = EXCLUDED.ca_pem,
                 updated_by = EXCLUDED.updated_by,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(&c.installation_id)
        .bind(&c.slot)
        .bind(&c.name)
        .bind(&c.base_url)
        .bind(c.auth_scheme.as_str())
        .bind(&c.credential_ref)
        .bind(&c.ca_pem)
        .bind(&c.updated_by)
        .bind(c.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(previous)
    }

    async fn bound_credentials(
        &self,
        org: Option<&str>,
    ) -> Result<Vec<BoundCredential>, PluginStoreError> {
        let rows = sqlx::query(
            "SELECT c.installation_id, i.name AS installation, c.slot, c.name, c.base_url,
                    c.credential_ref
               FROM plugin_slot_connections c
               JOIN plugin_installations i ON i.id = c.installation_id
              WHERE $1::text IS NULL OR i.org = $1
              ORDER BY i.org, i.name, c.slot, c.name",
        )
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(rows
            .iter()
            .map(|r| BoundCredential {
                installation_id: r.get("installation_id"),
                installation: r.get("installation"),
                slot: r.get("slot"),
                name: r.get("name"),
                base_url: r.get("base_url"),
                credential_ref: r.get("credential_ref"),
            })
            .collect())
    }

    async fn connections(
        &self,
        installation_id: &str,
    ) -> Result<Vec<PluginConnection>, PluginStoreError> {
        let sql = format!(
            "SELECT {CONNECTION_COLUMNS} FROM plugin_slot_connections
              WHERE installation_id = $1 ORDER BY slot, name"
        );
        sqlx::query(&sql)
            .bind(installation_id)
            .fetch_all(self.pool())
            .await
            .map_err(plugin_store_err)?
            .iter()
            .map(connection_from_row)
            .collect()
    }

    async fn connection(
        &self,
        installation_id: &str,
        slot: &str,
        name: &str,
    ) -> Result<Option<PluginConnection>, PluginStoreError> {
        let sql = format!(
            "SELECT {CONNECTION_COLUMNS} FROM plugin_slot_connections
              WHERE installation_id = $1 AND slot = $2 AND name = $3"
        );
        sqlx::query(&sql)
            .bind(installation_id)
            .bind(slot)
            .bind(name)
            .fetch_optional(self.pool())
            .await
            .map_err(plugin_store_err)?
            .as_ref()
            .map(connection_from_row)
            .transpose()
    }

    async fn delete_connection(
        &self,
        installation_id: &str,
        slot: &str,
        name: &str,
    ) -> Result<Option<PluginConnection>, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row first (the module's lock order), as a link
        // bind takes it: no link can be bound for this connection between
        // its delete and the forgetting of its links below.
        let Some(manifest) = locked_manifest(&mut tx, installation_id).await? else {
            return Ok(None);
        };
        let sql = format!(
            "DELETE FROM plugin_slot_connections
              WHERE installation_id = $1 AND slot = $2 AND name = $3
             RETURNING {CONNECTION_COLUMNS}"
        );
        let Some(removed) = sqlx::query(&sql)
            .bind(installation_id)
            .bind(slot)
            .bind(name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(plugin_store_err)?
            .as_ref()
            .map(connection_from_row)
            .transpose()?
        else {
            return Ok(None);
        };
        let gone = [(slot.to_string(), name.to_string())];
        forget_links_of_gone_connections(
            &mut tx,
            installation_id,
            link_bindings_of_connections(&manifest, &gone),
        )
        .await?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(Some(removed))
    }

    async fn set_connection_suspended(
        &self,
        installation_id: &str,
        slot: &str,
        name: &str,
        suspended: Option<&ConnectionSuspension>,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<PluginConnection>, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        let before: Option<bool> = sqlx::query_scalar(
            "SELECT suspended_at IS NOT NULL FROM plugin_slot_connections
              WHERE installation_id = $1 AND slot = $2 AND name = $3 FOR UPDATE",
        )
        .bind(installation_id)
        .bind(slot)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        let Some(before) = before else {
            return Ok(None);
        };
        // A second suspend keeps the first who and when; a resume clears
        // both. Nothing else on the row changes, so a re-bind racing it
        // keeps whichever lands last of the two writes' own columns.
        let sql = format!(
            "UPDATE plugin_slot_connections SET
                 suspended_at = CASE WHEN $4::bigint IS NULL THEN NULL
                                     ELSE COALESCE(suspended_at, $4) END,
                 suspended_by = CASE WHEN $4::bigint IS NULL THEN NULL
                                     ELSE COALESCE(suspended_by, $5) END
              WHERE installation_id = $1 AND slot = $2 AND name = $3
             RETURNING {CONNECTION_COLUMNS}"
        );
        let row = sqlx::query(&sql)
            .bind(installation_id)
            .bind(slot)
            .bind(name)
            .bind(suspended.map(|s| s.at))
            .bind(suspended.map(|s| s.by.as_str()))
            .fetch_one(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        if before != suspended.is_some() {
            record_change(&mut tx, record)
                .await
                .map_err(plugin_store_err)?;
        }
        tx.commit().await.map_err(plugin_store_err)?;
        connection_from_row(&row).map(Some)
    }

    async fn connection_last_calls(
        &self,
        installation_id: &str,
    ) -> Result<BTreeMap<(String, String), i64>, PluginStoreError> {
        // Per bound connection, its newest `head` row (a forwarded call; a
        // refusal never reached it): one probe down 0148's
        // (installation_id, slot, connection, id DESC) index.
        let rows = sqlx::query(
            "SELECT c.slot, c.name,
                    (SELECT j.started_at FROM plugin_broker_journal j
                      WHERE j.installation_id = c.installation_id AND j.slot = c.slot
                        AND j.connection = c.name AND j.phase = 'head'
                      ORDER BY j.id DESC LIMIT 1) AS last_call_at
               FROM plugin_slot_connections c
              WHERE c.installation_id = $1",
        )
        .bind(installation_id)
        .fetch_all(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let at: Option<i64> = r.get("last_call_at");
                Some(((r.get("slot"), r.get("name")), at?))
            })
            .collect())
    }

    async fn put_link_binding(
        &self,
        binding: &PluginLinkBinding,
        expected: &LinkSlotState,
    ) -> Result<(), PluginStoreError> {
        let b = binding;
        if b.slot.is_empty()
            || !(b.base_url.starts_with("http://") || b.base_url.starts_with("https://"))
        {
            return Err(PluginStoreError::Invalid(
                "a plugin link binding needs a slot and an http(s) base URL".into(),
            ));
        }
        validate_connection_name(&b.connection)
            .map_err(|e| PluginStoreError::Invalid(e.to_string()))?;
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row first (the module's lock order): an uninstall,
        // an upgrade or a connection remove that holds it wins, and this
        // reads what it left. The slot must be declared in that manifest, so
        // a bind that raced an upgrade dropping its slot stores nothing; and
        // a slot bound per connection is bound only for a connection that
        // is, so no link outlives its connection (ADR 0097 §11).
        let Some(manifest) = locked_manifest(&mut tx, &b.installation_id).await? else {
            return Err(PluginStoreError::NotFound);
        };
        let Some(slot) = manifest.links.get(&b.slot) else {
            return Err(PluginStoreError::NotFound);
        };
        match &slot.per_connection_of {
            None if b.connection != DEFAULT_CONNECTION => {
                return Err(PluginStoreError::Invalid(format!(
                    "link slot `{}` is bound for `{DEFAULT_CONNECTION}` only: its manifest names \
                     no `per_connection_of`",
                    b.slot
                )))
            }
            None => {}
            Some(of) => {
                let bound: Option<i32> = sqlx::query_scalar(
                    "SELECT 1 FROM plugin_slot_connections
                      WHERE installation_id = $1 AND slot = $2 AND name = $3",
                )
                .bind(&b.installation_id)
                .bind(of)
                .bind(&b.connection)
                .fetch_optional(&mut *tx)
                .await
                .map_err(plugin_store_err)?;
                if bound.is_none() {
                    return Err(PluginStoreError::NotFound);
                }
            }
        }
        // Conditional on where the binding stood when the caller judged the
        // change: whether it needed a step-up was decided from that. Read
        // under the installation's lock, which a clear and an upgrade take
        // too, so nothing moves it before the commit.
        let current = link_slot_state(&mut tx, &b.installation_id, &b.slot, &b.connection).await?;
        if !current.same_as(expected) {
            return Err(PluginStoreError::Changed(b.installation_id.clone()));
        }
        sqlx::query(
            "INSERT INTO plugin_link_bindings
                 (installation_id, slot, connection, base_url, updated_by, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (installation_id, slot, connection) DO UPDATE SET
                 base_url = EXCLUDED.base_url,
                 updated_by = EXCLUDED.updated_by,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(&b.installation_id)
        .bind(&b.slot)
        .bind(&b.connection)
        .bind(&b.base_url)
        .bind(&b.updated_by)
        .bind(b.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        sqlx::query(
            "INSERT INTO plugin_link_last_base_urls (installation_id, slot, connection, base_url)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (installation_id, slot, connection)
             DO UPDATE SET base_url = EXCLUDED.base_url",
        )
        .bind(&b.installation_id)
        .bind(&b.slot)
        .bind(&b.connection)
        .bind(&b.base_url)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        tx.commit().await.map_err(plugin_store_err)
    }

    async fn link_slot_states(
        &self,
        installation_id: &str,
    ) -> Result<BTreeMap<LinkKey, LinkSlotState>, PluginStoreError> {
        // Every (slot, connection) with a binding, a last base URL, or both.
        // The binding is read first, so a slot a server before 0123 set (it
        // writes no last base URL) stands as set.
        let rows = sqlx::query(
            "SELECT COALESCE(b.slot, l.slot) AS slot,
                    COALESCE(b.connection, l.connection) AS connection,
                    b.base_url, b.updated_by, b.updated_at, l.base_url AS last_base_url
               FROM (SELECT * FROM plugin_link_bindings WHERE installation_id = $1) b
               FULL JOIN (SELECT * FROM plugin_link_last_base_urls WHERE installation_id = $1) l
                 ON b.slot = l.slot AND b.connection = l.connection",
        )
        .bind(installation_id)
        .fetch_all(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(rows
            .iter()
            .map(|r| {
                let slot: String = r.get("slot");
                let connection: String = r.get("connection");
                let base_url: Option<String> = r.get("base_url");
                let binding = base_url.map(|base_url| PluginLinkBinding {
                    installation_id: installation_id.to_string(),
                    slot: slot.clone(),
                    connection: connection.clone(),
                    base_url,
                    updated_by: r.get("updated_by"),
                    updated_at: r.get("updated_at"),
                });
                (
                    (slot, connection),
                    LinkSlotState::of(binding, r.get("last_base_url")),
                )
            })
            .collect())
    }

    async fn link_bindings(
        &self,
        installation_id: &str,
    ) -> Result<Vec<PluginLinkBinding>, PluginStoreError> {
        let sql = format!(
            "SELECT {LINK_BINDING_COLUMNS} FROM plugin_link_bindings
              WHERE installation_id = $1 ORDER BY slot, connection"
        );
        Ok(sqlx::query(&sql)
            .bind(installation_id)
            .fetch_all(self.pool())
            .await
            .map_err(plugin_store_err)?
            .iter()
            .map(link_binding_from_row)
            .collect())
    }

    async fn delete_link_binding(
        &self,
        installation_id: &str,
        slot: &str,
        connection: &str,
    ) -> Result<Option<PluginLinkBinding>, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // The installation row first (the module's lock order), as a bind
        // and an upgrade take it: the slot's last base URL is kept under it.
        let exists: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM plugin_installations WHERE id = $1 FOR UPDATE")
                .bind(installation_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(plugin_store_err)?;
        if exists.is_none() {
            return Ok(None);
        }
        let sql = format!(
            "WITH gone AS (
                 DELETE FROM plugin_link_bindings
                  WHERE installation_id = $1 AND slot = $2 AND connection = $3
                 RETURNING {LINK_BINDING_COLUMNS}
             ),
             kept AS ({REMEMBER_GONE_LINKS})
             SELECT {LINK_BINDING_COLUMNS} FROM gone"
        );
        let removed = sqlx::query(&sql)
            .bind(installation_id)
            .bind(slot)
            .bind(connection)
            .fetch_optional(&mut *tx)
            .await
            .map_err(plugin_store_err)?
            .as_ref()
            .map(link_binding_from_row);
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(removed)
    }

    async fn append_broker_journal(
        &self,
        entries: &[BrokerJournalEntry],
    ) -> Result<(), PluginStoreError> {
        if entries.is_empty() {
            return Ok(());
        }
        // One round trip per batch: the journal writer drains its queue in
        // batches so a busy broker costs the pool a statement, not a row.
        let col = |f: fn(&BrokerJournalEntry) -> String| entries.iter().map(f).collect::<Vec<_>>();
        let opt = |f: fn(&BrokerJournalEntry) -> Option<String>| {
            entries.iter().map(f).collect::<Vec<_>>()
        };
        let num =
            |f: fn(&BrokerJournalEntry) -> Option<i64>| entries.iter().map(f).collect::<Vec<_>>();
        sqlx::query(
            "INSERT INTO plugin_broker_journal
                 (installation_id, slot, method, path, rule, status, bytes, started_at,
                  duration_ms, denied_reason, request_id, phase, upstream_path, query,
                  connection)
             SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[],
                                  $6::int[], $7::bigint[], $8::bigint[], $9::bigint[],
                                  $10::text[], $11::text[], $12::text[], $13::text[],
                                  $14::text[], $15::text[])",
        )
        .bind(col(|e| e.installation_id.clone()))
        .bind(col(|e| e.slot.clone()))
        .bind(col(|e| e.method.clone()))
        .bind(col(|e| e.path.clone()))
        .bind(opt(|e| e.rule.clone()))
        .bind(
            entries
                .iter()
                .map(|e| e.status.map(i32::from))
                .collect::<Vec<_>>(),
        )
        .bind(num(|e| e.bytes.map(saturating_i64)))
        .bind(entries.iter().map(|e| e.started_at).collect::<Vec<_>>())
        .bind(num(|e| e.duration_ms.map(saturating_i64)))
        .bind(opt(|e| e.denied_reason.clone()))
        .bind(col(|e| e.request_id.clone()))
        .bind(col(|e| e.phase.as_str().to_string()))
        .bind(opt(|e| e.upstream_path.clone()))
        .bind(opt(|e| e.query.clone()))
        .bind(col(|e| e.connection.clone()))
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(())
    }

    async fn broker_journal(
        &self,
        installation_id: &str,
        filter: &BrokerJournalFilter,
    ) -> Result<Vec<BrokerJournalRecord>, PluginStoreError> {
        // One read down (installation_id, id DESC), or down 0148's
        // (installation_id, slot, connection, id DESC) when a connection is
        // named; the other filters are applied to the rows that index walk
        // yields. A connection is its slot and its name: one alone could
        // read two connections as one.
        if filter.slot.is_some() != filter.connection.is_some() {
            return Err(PluginStoreError::Invalid(
                "a broker journal read names a connection by its slot and its name, both or \
                 neither"
                    .into(),
            ));
        }
        sqlx::query(
            "SELECT id, installation_id, slot, connection, method, path, rule, status, bytes,
                    started_at, duration_ms, denied_reason, request_id, phase, upstream_path,
                    query
               FROM plugin_broker_journal
              WHERE installation_id = $1
                AND ($2::bigint IS NULL OR id < $2)
                AND ($3::text IS NULL OR phase = $3)
                AND (NOT $4 OR denied_reason IS NOT NULL)
                AND ($6::text IS NULL OR (slot = $6 AND connection = $7))
              ORDER BY id DESC
              LIMIT $5",
        )
        .bind(installation_id)
        .bind(filter.before)
        .bind(filter.phase.map(BrokerJournalPhase::as_str))
        .bind(filter.denied_only)
        .bind(page_limit(filter.limit))
        .bind(&filter.slot)
        .bind(&filter.connection)
        .fetch_all(self.pool())
        .await
        .map_err(plugin_store_err)?
        .iter()
        .map(|r| {
            let phase: String = r.get("phase");
            let entry = BrokerJournalEntry {
                request_id: r.get("request_id"),
                phase: BrokerJournalPhase::parse(&phase).ok_or_else(|| {
                    PluginStoreError::Store(format!("broker journal: unreadable phase {phase:?}"))
                })?,
                installation_id: r.get("installation_id"),
                slot: r.get("slot"),
                connection: r.get("connection"),
                method: r.get("method"),
                path: r.get("path"),
                upstream_path: r.get("upstream_path"),
                query: r.get("query"),
                rule: r.get("rule"),
                status: r
                    .get::<Option<i32>, _>("status")
                    .and_then(|s| u16::try_from(s).ok()),
                bytes: r.get::<Option<i64>, _>("bytes").map(|b| b.max(0) as u64),
                started_at: r.get("started_at"),
                duration_ms: r
                    .get::<Option<i64>, _>("duration_ms")
                    .map(|d| d.max(0) as u64),
                denied_reason: r.get("denied_reason"),
            };
            Ok(BrokerJournalRecord {
                id: r.get("id"),
                entry,
            })
        })
        .collect()
    }

    async fn prune_broker_journal(&self, started_before: i64) -> Result<u64, PluginStoreError> {
        Ok(
            sqlx::query("DELETE FROM plugin_broker_journal WHERE started_at < $1")
                .bind(started_before)
                .execute(self.pool())
                .await
                .map_err(plugin_store_err)?
                .rows_affected(),
        )
    }
}

// ---------------------------------------------------------------------------
// DelegatedCallStore (ADR-0086 §3, §4; migration 0112): PluginApi's handles
// and its journal of delegated calls.
// ---------------------------------------------------------------------------

const HANDLE_COLUMNS: &str = "id, installation_id, org, token_id, operations, writes_left, \
     calls_left, created_at, heartbeat_at, expires_at";

fn handle_from_row(r: &sqlx::postgres::PgRow) -> DelegatedCallerHandle {
    // Both counters have a CHECK (>= 0), so the conversion cannot fail on a
    // row the migration admitted; a negative one reads as nothing left.
    let counter = |c: &str| u32::try_from(r.get::<i32, _>(c)).unwrap_or(0);
    DelegatedCallerHandle {
        id: r.get("id"),
        installation_id: r.get("installation_id"),
        org: r.get("org"),
        token_id: r.get("token_id"),
        operations: r.get::<Vec<String>, _>("operations"),
        writes_left: counter("writes_left"),
        calls_left: counter("calls_left"),
        created_at: r.get("created_at"),
        heartbeat_at: r.get("heartbeat_at"),
        expires_at: r.get("expires_at"),
    }
}

fn counter_i32(n: u32) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

#[async_trait]
impl DelegatedCallStore for PostgresDb {
    async fn put_delegated_caller_handle(
        &self,
        handle: &DelegatedCallerHandle,
        hash: &str,
    ) -> Result<(), PluginStoreError> {
        // No upsert: an id and a hash are minted fresh, so a conflict is a
        // CSPRNG collision or a bug, and overwriting a live handle is never
        // the answer.
        sqlx::query(
            "INSERT INTO delegated_caller_handles
                 (id, handle_hash, installation_id, org, token_id, operations, writes_left,
                  calls_left, created_at, heartbeat_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(&handle.id)
        .bind(hash)
        .bind(&handle.installation_id)
        .bind(&handle.org)
        .bind(&handle.token_id)
        .bind(&handle.operations)
        .bind(counter_i32(handle.writes_left))
        .bind(counter_i32(handle.calls_left))
        .bind(handle.created_at)
        .bind(handle.heartbeat_at)
        .bind(handle.expires_at)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(())
    }

    async fn delegated_caller_handle_by_hash(
        &self,
        hash: &str,
    ) -> Result<Option<DelegatedCallerHandle>, PluginStoreError> {
        let row = sqlx::query(&format!(
            "SELECT {HANDLE_COLUMNS} FROM delegated_caller_handles WHERE handle_hash = $1"
        ))
        .bind(hash)
        .fetch_optional(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(row.as_ref().map(handle_from_row))
    }

    async fn spend_delegated_caller_handle(
        &self,
        id: &str,
        write: bool,
        now_ms: i64,
    ) -> Result<DelegatedCallSpend, PluginStoreError> {
        // One statement: two replicas spending the same handle at once can
        // never both take its last call or its last write.
        let spent = sqlx::query(
            "UPDATE delegated_caller_handles
                SET calls_left = calls_left - 1,
                    writes_left = writes_left - CASE WHEN $2 THEN 1 ELSE 0 END
              WHERE id = $1
                AND expires_at > $3
                AND calls_left > 0
                AND (NOT $2 OR writes_left > 0)",
        )
        .bind(id)
        .bind(write)
        .bind(now_ms)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        if spent.rows_affected() > 0 {
            return Ok(DelegatedCallSpend::Spent);
        }
        // Nothing taken: tell a spent handle from one that is gone.
        let live: Option<i64> = sqlx::query_scalar(
            "SELECT expires_at FROM delegated_caller_handles WHERE id = $1 AND expires_at > $2",
        )
        .bind(id)
        .bind(now_ms)
        .fetch_optional(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(match live {
            Some(_) => DelegatedCallSpend::Exhausted,
            None => DelegatedCallSpend::Gone,
        })
    }

    async fn heartbeat_delegated_caller_handle(
        &self,
        id: &str,
        now_ms: i64,
    ) -> Result<bool, PluginStoreError> {
        let done = sqlx::query(
            "UPDATE delegated_caller_handles
                SET heartbeat_at = GREATEST(heartbeat_at, $2)
              WHERE id = $1 AND expires_at > $2",
        )
        .bind(id)
        .bind(now_ms)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(done.rows_affected() > 0)
    }

    async fn delete_delegated_caller_handle(&self, id: &str) -> Result<(), PluginStoreError> {
        sqlx::query("DELETE FROM delegated_caller_handles WHERE id = $1")
            .bind(id)
            .execute(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(())
    }

    async fn delete_installation_delegated_caller_handles(
        &self,
        installation_id: &str,
    ) -> Result<u64, PluginStoreError> {
        let done = sqlx::query("DELETE FROM delegated_caller_handles WHERE installation_id = $1")
            .bind(installation_id)
            .execute(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }

    async fn delete_expired_delegated_caller_handles(
        &self,
        now_ms: i64,
    ) -> Result<u64, PluginStoreError> {
        let done = sqlx::query("DELETE FROM delegated_caller_handles WHERE expires_at <= $1")
            .bind(now_ms)
            .execute(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }

    async fn journal_delegated_call(
        &self,
        entry: &DelegatedCallJournalEntry,
    ) -> Result<i64, PluginStoreError> {
        sqlx::query_scalar(
            "INSERT INTO delegated_call_journal
                 (installation_id, org, handle_id, caller_subject, token_id, token_kind,
                  oauth_client, operation, method, path, request_id, plugin_request_id,
                  started_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             RETURNING id",
        )
        .bind(&entry.installation_id)
        .bind(&entry.org)
        .bind(&entry.handle_id)
        .bind(&entry.caller_subject)
        .bind(&entry.token_id)
        .bind(&entry.token_kind)
        .bind(&entry.oauth_client)
        .bind(&entry.operation)
        .bind(&entry.method)
        .bind(&entry.path)
        .bind(&entry.request_id)
        .bind(&entry.plugin_request_id)
        .bind(entry.started_at)
        .fetch_one(self.pool())
        .await
        .map_err(plugin_store_err)
    }

    async fn finish_delegated_call(
        &self,
        journal_id: i64,
        status: u16,
        now_ms: i64,
    ) -> Result<(), PluginStoreError> {
        sqlx::query(
            "UPDATE delegated_call_journal SET status = $2, finished_at = $3
              WHERE id = $1 AND status IS NULL",
        )
        .bind(journal_id)
        .bind(i32::from(status))
        .bind(now_ms)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(())
    }

    async fn prune_delegated_call_journal(
        &self,
        started_before: i64,
    ) -> Result<u64, PluginStoreError> {
        let done = sqlx::query("DELETE FROM delegated_call_journal WHERE started_at < $1")
            .bind(started_before)
            .execute(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }
}

// ---------------------------------------------------------------------------
// Frame sessions
// ---------------------------------------------------------------------------

const FRAME_SESSION_COLUMNS: &str = "installation_id, org, run_id, step, point, principal, \
                                     browser_session, created_at, last_used_at, expires_at";

fn session_from_row(r: &sqlx::postgres::PgRow) -> Result<PluginFrameSession, PluginStoreError> {
    let point: String = r.get("point");
    let point = UiExtensionPoint::parse(&point).ok_or_else(|| {
        PluginStoreError::Store(format!(
            "plugin_frame_sessions.point `{point}` is not a point"
        ))
    })?;
    Ok(PluginFrameSession {
        installation_id: r.get("installation_id"),
        org: r.get("org"),
        run_id: r.get("run_id"),
        step: r.get("step"),
        point,
        principal: r.get("principal"),
        browser_session: r.get("browser_session"),
        created_at: r.get("created_at"),
        last_used_at: r.get("last_used_at"),
        expires_at: r.get("expires_at"),
    })
}

#[async_trait]
impl PluginFrameSessionStore for PostgresDb {
    async fn put_frame_session(
        &self,
        session: &PluginFrameSession,
        token_hash: &str,
        max_live: u32,
    ) -> Result<bool, PluginStoreError> {
        let mut tx = self.pool().begin().await.map_err(plugin_store_err)?;
        // Mints of one login session and installation run one after the
        // other, so the count below holds until the insert.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!(
                "scarab:frame-sessions:{}:{}",
                session.browser_session, session.installation_id
            ))
            .execute(&mut *tx)
            .await
            .map_err(plugin_store_err)?;
        let live: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM plugin_frame_sessions
              WHERE browser_session = $1 AND installation_id = $2
                AND expires_at > $3 AND last_used_at > $3 - $4",
        )
        .bind(&session.browser_session)
        .bind(&session.installation_id)
        .bind(session.created_at)
        .bind(FRAME_SESSION_IDLE_MS)
        .fetch_one(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        if live >= i64::from(max_live) {
            return Ok(false);
        }
        // No upsert: a token is minted fresh, so a conflict is a CSPRNG
        // collision or a bug, and overwriting a live session is never the
        // answer.
        sqlx::query(&format!(
            "INSERT INTO plugin_frame_sessions (token_hash, {FRAME_SESSION_COLUMNS})
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)"
        ))
        .bind(token_hash)
        .bind(&session.installation_id)
        .bind(&session.org)
        .bind(&session.run_id)
        .bind(&session.step)
        .bind(session.point.as_str())
        .bind(&session.principal)
        .bind(&session.browser_session)
        .bind(session.created_at)
        .bind(session.last_used_at)
        .bind(session.expires_at)
        .execute(&mut *tx)
        .await
        .map_err(plugin_store_err)?;
        tx.commit().await.map_err(plugin_store_err)?;
        Ok(true)
    }

    async fn frame_session(
        &self,
        token_hash: &str,
    ) -> Result<Option<PluginFrameSession>, PluginStoreError> {
        let row = sqlx::query(&format!(
            "SELECT {FRAME_SESSION_COLUMNS} FROM plugin_frame_sessions WHERE token_hash = $1"
        ))
        .bind(token_hash)
        .fetch_optional(self.pool())
        .await
        .map_err(plugin_store_err)?;
        row.as_ref().map(session_from_row).transpose()
    }

    async fn touch_frame_session(
        &self,
        token_hash: &str,
        now_ms: i64,
    ) -> Result<bool, PluginStoreError> {
        let done = sqlx::query(
            "UPDATE plugin_frame_sessions
                SET last_used_at = GREATEST(last_used_at, $2)
              WHERE token_hash = $1 AND expires_at > $2 AND last_used_at > $2 - $3",
        )
        .bind(token_hash)
        .bind(now_ms)
        .bind(FRAME_SESSION_IDLE_MS)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(done.rows_affected() > 0)
    }

    async fn delete_installation_frame_sessions(
        &self,
        installation_id: &str,
    ) -> Result<u64, PluginStoreError> {
        let done = sqlx::query("DELETE FROM plugin_frame_sessions WHERE installation_id = $1")
            .bind(installation_id)
            .execute(self.pool())
            .await
            .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }

    async fn delete_expired_frame_sessions(&self, now_ms: i64) -> Result<u64, PluginStoreError> {
        let done = sqlx::query(
            "DELETE FROM plugin_frame_sessions
              WHERE expires_at <= $1 OR last_used_at <= $1 - $2",
        )
        .bind(now_ms)
        .bind(FRAME_SESSION_IDLE_MS)
        .execute(self.pool())
        .await
        .map_err(plugin_store_err)?;
        Ok(done.rows_affected())
    }
}
