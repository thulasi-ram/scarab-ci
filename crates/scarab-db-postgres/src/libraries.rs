//! [`LibraryStore`] on Postgres (ADR-0076 §4, §6; migrations 0071, 0072,
//! 0090, 0096, 0097, 0157, 0158).
//!
//! An install takes the installation row `FOR UPDATE` (or finds none),
//! compares it with what the caller expects to replace, and writes in the
//! same transaction. A first install racing another first install meets the
//! primary key; that is [`LibraryStoreError::Conflict`] as well. Lists order
//! by `COLLATE "C"`, bytewise, as the in-memory store does.
//!
//! A first install takes its id from the column's default (migration 0092).
//! The insert names the id index as its conflict target, so an id that is
//! already taken inserts nothing and the insert runs again with a new one;
//! another installation under the same name is still a unique violation.
//!
//! An install that carries its source's trust grants reads them in its own
//! transaction under an advisory lock on (org, source) that every trust and
//! untrust of the source takes too, so a grant made while it runs is either
//! seen by it or made after it commits (git-bug 9c54b46). The grants and
//! cloud identity choices the install itself gives (ADR 0099) are written in
//! that transaction, and a choice made on its own takes the same lock.
//!
//! A grant or a choice applies to a version when the source keys are equal and
//! the repository ids are not distinct (migration 0158). An install locks its
//! version's row before it reads the id, and
//! [`adopt_repository`](LibraryStore::adopt_repository) writes the versions
//! before the grants, so a grant is never stored with an id its version no
//! longer has. A trust and a choice made by hand find the id under the lock
//! the adoption holds (`lock_repository`), for the same reason. A fetch locks
//! the version's row before it looks for an installation of it, so it records
//! no id on a version an install in flight installs.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use sqlx::postgres::PgRow;
use sqlx::Row;

use scarab_identity::ChangeRecord;
use scarab_pipeline::InstalledLibrary;
use scarab_policy::library::{
    pinned_at, pinned_commit, repository_given_to, repository_match_key, trust_key,
    trust_match_key, untrust_record, InstallGives, LibraryIdentityChoice, LibraryInstallation,
    LibraryStore, LibraryStoreError, LibraryVersion, LibraryYank, NewInstallation, Replaces,
    RepositoryRead, StoredRepository, StoredVersion, TrustGrant, TrustedSource, VersionHolds,
    CREATED_AFTER_SLACK_MS,
};

use crate::identity::step_up::record_change;
use crate::PostgresDb;

/// SQLSTATE `unique_violation`.
const UNIQUE_VIOLATION: &str = "23505";
/// SQLSTATE `foreign_key_violation`.
const FOREIGN_KEY_VIOLATION: &str = "23503";

fn store_err(e: sqlx::Error) -> LibraryStoreError {
    LibraryStoreError::Store(e.to_string())
}

fn sqlstate(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Database(d) => d.code().map(|c| c.to_string()),
        _ => None,
    }
}

const VERSION_COLUMNS: &str = "org, content_hash, content, source, name, fetched_by, fetched_at, \
     requested_ref, resolved_commit, repository_id";

/// The trust key of a stored version `v`: its source without the commit.
const VERSION_KEY: &str = "scarab_library_trust_key(regexp_replace(v.source, '@[^@/]*$', ''))";

/// The [`repository_match_key`] of a row's `source`, with a commit or not.
const REPOSITORY_KEY: &str =
    "substring(scarab_library_trust_key(source) FROM '^[^/]*/[^/]*/[^/]*/')";

/// A forge's repository id as the column holds it.
fn id_column(id: Option<u64>) -> Result<Option<i64>, LibraryStoreError> {
    id.map(|id| {
        i64::try_from(id).map_err(|_| {
            LibraryStoreError::Invalid(format!("the forge's repository id {id} is too large"))
        })
    })
    .transpose()
}

fn repository_id(r: &PgRow) -> Option<u64> {
    r.get::<Option<i64>, _>("repository_id")
        .and_then(|id| u64::try_from(id).ok())
}

/// The commit in `source` when `resolved_commit` is NULL: a row written by a
/// binary from before migration 0097.
fn commit_or_source(resolved_commit: Option<String>, source: &str) -> String {
    resolved_commit.unwrap_or_else(|| pinned_commit(source).to_string())
}

fn version_from_row(r: &PgRow) -> LibraryVersion {
    let source: String = r.get("source");
    LibraryVersion {
        org: r.get("org"),
        content_hash: r.get("content_hash"),
        content: r.get("content"),
        name: r.get("name"),
        fetched_by: r.get("fetched_by"),
        fetched_at: r.get("fetched_at"),
        requested_ref: r.get("requested_ref"),
        resolved_commit: commit_or_source(r.get("resolved_commit"), &source),
        source,
        repository_id: repository_id(r),
    }
}

/// An installation joined with its version. Its ref and commit are its own,
/// copied at install, and read only while `ref_for_hash` names its
/// content: an install or upgrade by a binary from before migration 0097
/// writes none of them, and reads as no ref and the commit in its version's
/// source. Its source is the version's file pinned to its own commit.
const INSTALLATION_SELECT: &str = "SELECT i.id, i.org, i.name, i.content_hash, \
     v.source, i.installed_by, i.installed_at, i.step_up_ref, \
     CASE WHEN i.ref_for_hash = i.content_hash THEN i.requested_ref END AS requested_ref, \
     CASE WHEN i.ref_for_hash = i.content_hash THEN i.resolved_commit END AS resolved_commit \
     FROM library_installations i \
     JOIN library_versions v ON v.org = i.org AND v.content_hash = i.content_hash";

fn installation_from_row(r: &PgRow) -> LibraryInstallation {
    let version_source: String = r.get("source");
    let resolved_commit = commit_or_source(r.get("resolved_commit"), &version_source);
    LibraryInstallation {
        id: r.get("id"),
        org: r.get("org"),
        name: r.get("name"),
        content_hash: r.get("content_hash"),
        installed_by: r.get("installed_by"),
        installed_at: r.get("installed_at"),
        step_up_ref: r.get("step_up_ref"),
        requested_ref: r.get("requested_ref"),
        source: pinned_at(&version_source, &resolved_commit),
        resolved_commit,
    }
}

const YANK_COLUMNS: &str = "org, content_hash, reason, yanked_by, yanked_at";

fn yank_from_row(r: &PgRow) -> LibraryYank {
    LibraryYank {
        org: r.get("org"),
        content_hash: r.get("content_hash"),
        reason: r.get("reason"),
        yanked_by: r.get("yanked_by"),
        yanked_at: r.get("yanked_at"),
    }
}

#[async_trait]
impl LibraryStore for PostgresDb {
    async fn put_version(&self, v: &LibraryVersion) -> Result<LibraryVersion, LibraryStoreError> {
        let write_err = |e: sqlx::Error| match sqlstate(&e).as_deref() {
            Some("23514") => LibraryStoreError::Invalid(e.to_string()),
            _ => store_err(e),
        };
        let repository_id = id_column(v.repository_id)?;
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let first = sqlx::query(&format!(
            "INSERT INTO library_versions ({VERSION_COLUMNS}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (org, content_hash) DO NOTHING \
             RETURNING {VERSION_COLUMNS}"
        ))
        .bind(&v.org)
        .bind(&v.content_hash)
        .bind(&v.content)
        .bind(&v.source)
        .bind(&v.name)
        .bind(&v.fetched_by)
        .bind(v.fetched_at)
        .bind(&v.requested_ref)
        .bind(v.commit())
        .bind(repository_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(write_err)?;
        if let Some(row) = first {
            tx.commit().await.map_err(store_err)?;
            return Ok(version_from_row(&row));
        }
        // Locked in a statement of its own, as an install locks it: the next
        // statement then sees the installation of an install it waited for.
        sqlx::query(
            "SELECT 1 FROM library_versions WHERE org = $1 AND content_hash = $2 \
             FOR NO KEY UPDATE",
        )
        .bind(&v.org)
        .bind(&v.content_hash)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        // A fetch of stored content keeps the first fetch's record; one from
        // the same file and repository records its own ref and commit, and
        // one of a version with no id that is not installed its repository's
        // id. `$3` is the trust key of the fetched source: the stored source
        // is that and `@` and a commit.
        let written = sqlx::query(&format!(
            "UPDATE library_versions v \
             SET requested_ref = $4, resolved_commit = $5, repository_id = $6 \
             WHERE org = $1 AND content_hash = $2 \
               AND left(source, length($3::text) + 1) = $3::text || '@' \
               AND strpos(substr(source, length($3::text) + 2), '/') = 0 \
               AND (repository_id IS NOT DISTINCT FROM $6 \
                 OR (repository_id IS NULL \
                   AND NOT EXISTS (SELECT 1 FROM library_installations i \
                                   WHERE i.org = v.org AND i.content_hash = v.content_hash))) \
             RETURNING {VERSION_COLUMNS}"
        ))
        .bind(&v.org)
        .bind(&v.content_hash)
        .bind(trust_key(&v.source))
        .bind(&v.requested_ref)
        .bind(v.commit())
        .bind(repository_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(write_err)?;
        tx.commit().await.map_err(store_err)?;
        // The row this statement wrote, so a fetch answers its own ref and
        // commit even when another fetch of the same content follows it.
        // Nothing returned: stored before from another file or repository,
        // and kept.
        if let Some(row) = written {
            return Ok(version_from_row(&row));
        }
        self.version(&v.org, &v.content_hash)
            .await?
            .ok_or_else(|| LibraryStoreError::Store("a stored version vanished".into()))
    }

    async fn version(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<Option<LibraryVersion>, LibraryStoreError> {
        let row = sqlx::query(&format!(
            "SELECT {VERSION_COLUMNS} FROM library_versions WHERE org = $1 AND content_hash = $2"
        ))
        .bind(org)
        .bind(content_hash)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        Ok(row.as_ref().map(version_from_row))
    }

    async fn adopt_repository(
        &self,
        org: &str,
        source: &str,
        repository: &RepositoryRead,
    ) -> Result<u64, LibraryStoreError> {
        let id = id_column(Some(repository.id))?;
        let key = repository_match_key(source);
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        lock_repository(&mut tx, org, source).await?;
        let known = stored_repository_rows(&mut *tx, org, source).await?;
        if known
            .iter()
            .any(|r| r.repository_id.is_some_and(|k| k != repository.id))
        {
            return Ok(0);
        }
        let mut adopted = 0;
        for (table, written_at) in [
            ("library_versions", "fetched_at"),
            ("library_trusted_sources", "trusted_at"),
            ("library_source_grants", "trusted_at"),
            ("library_cloud_identities", "chosen_at"),
        ] {
            adopted += sqlx::query(&format!(
                "UPDATE {table} SET repository_id = $3 \
                 WHERE org = $1 AND {REPOSITORY_KEY} = $2 AND repository_id IS NULL \
                   AND $4::bigint <= {written_at} + $5"
            ))
            .bind(org)
            .bind(&key)
            .bind(id)
            .bind(repository.created_at)
            .bind(CREATED_AFTER_SLACK_MS)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?
            .rows_affected();
        }
        tx.commit().await.map_err(store_err)?;
        Ok(adopted)
    }

    async fn stored_repositories(
        &self,
        org: &str,
        source: &str,
    ) -> Result<Vec<StoredRepository>, LibraryStoreError> {
        stored_repository_rows(self.pool(), org, source).await
    }

    async fn held_by_versions(
        &self,
        org: &str,
        content_hashes: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, VersionHolds>, LibraryStoreError> {
        if content_hashes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let hashes: Vec<&str> = content_hashes.iter().map(String::as_str).collect();
        held_rows(self.pool(), org, &hashes).await
    }

    async fn install(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        self.install_tx(new, replaces, None).await
    }

    async fn install_giving(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
        carry_grants: &BTreeSet<TrustGrant>,
        gives: &InstallGives,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        self.install_tx(new, replaces, Some((carry_grants, gives)))
            .await
    }

    async fn identity_choices(
        &self,
        org: &str,
        source: &str,
    ) -> Result<BTreeMap<String, LibraryIdentityChoice>, LibraryStoreError> {
        choice_rows(self.pool(), org, trust_key(source)).await
    }

    async fn choose_identity(
        &self,
        choice: &LibraryIdentityChoice,
    ) -> Result<LibraryIdentityChoice, LibraryStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        lock_repository(&mut tx, &choice.org, &choice.source).await?;
        lock_trust(&mut tx, &choice.org, &choice.source).await?;
        let stored = stored_repository_rows(&mut *tx, &choice.org, &choice.source).await?;
        let choice = &LibraryIdentityChoice {
            repository_id: repository_given_to(&choice.source, &stored, choice.repository_id)?,
            ..choice.clone()
        };
        write_choice(&mut tx, choice).await?;
        let row = sqlx::query(&format!(
            "SELECT {CHOICE_COLUMNS} FROM library_cloud_identities \
             WHERE org = $1 AND scarab_library_trust_key(source) = scarab_library_trust_key($2) \
               AND request = $3"
        ))
        .bind(&choice.org)
        .bind(&choice.source)
        .bind(&choice.request)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(choice_from_row(&row))
    }

    async fn clear_identity(
        &self,
        org: &str,
        source: &str,
        request: &str,
    ) -> Result<Option<LibraryIdentityChoice>, LibraryStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        lock_trust(&mut tx, org, source).await?;
        let cleared = delete_choice(&mut tx, org, source, request).await?;
        tx.commit().await.map_err(store_err)?;
        Ok(cleared)
    }

    async fn installation(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        let row = sqlx::query(&format!(
            "{INSTALLATION_SELECT} WHERE i.org = $1 AND i.name = $2"
        ))
        .bind(org)
        .bind(name)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        Ok(row.as_ref().map(installation_from_row))
    }

    async fn installation_by_id(
        &self,
        org: &str,
        id: &str,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        let row = sqlx::query(&format!(
            "{INSTALLATION_SELECT} WHERE i.org = $1 AND i.id = $2"
        ))
        .bind(org)
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        Ok(row.as_ref().map(installation_from_row))
    }

    async fn installations(
        &self,
        org: &str,
    ) -> Result<Vec<LibraryInstallation>, LibraryStoreError> {
        let rows = sqlx::query(&format!(
            "{INSTALLATION_SELECT} WHERE i.org = $1 \
             ORDER BY i.name COLLATE \"C\""
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        Ok(rows.iter().map(installation_from_row).collect())
    }

    async fn installed_for_compile(
        &self,
        org: &str,
    ) -> Result<BTreeMap<String, InstalledLibrary>, LibraryStoreError> {
        // The source is the installation's: the version's file pinned to
        // the commit the installation names. The org's identity choices for
        // it are kept against the source without a commit, and its
        // repository's id.
        let rows = sqlx::query(
            "SELECT i.name, v.content, v.source, \
               (SELECT jsonb_object_agg(c.request, c.identity_name) \
                FROM library_cloud_identities c \
                WHERE c.org = i.org AND scarab_library_trust_key(c.source) \
                  = scarab_library_trust_key(regexp_replace(v.source, '@[^@/]*$', '')) \
                  AND c.repository_id IS NOT DISTINCT FROM v.repository_id) \
                 AS cloud_identities, \
               CASE WHEN i.ref_for_hash = i.content_hash THEN i.resolved_commit END \
                 AS resolved_commit \
             FROM library_installations i \
             JOIN library_versions v ON v.org = i.org AND v.content_hash = i.content_hash \
             WHERE i.org = $1",
        )
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter()
            .map(|r| {
                let source: String = r.get("source");
                let commit = commit_or_source(r.get("resolved_commit"), &source);
                let cloud_identities = r
                    .get::<Option<serde_json::Value>, _>("cloud_identities")
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| LibraryStoreError::Store(e.to_string()))?
                    .unwrap_or_default();
                Ok((
                    r.get::<String, _>("name"),
                    InstalledLibrary {
                        content: r.get("content"),
                        source: pinned_at(&source, &commit),
                        cloud_identities,
                    },
                ))
            })
            .collect()
    }

    async fn remove(
        &self,
        org: &str,
        id: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let row = sqlx::query(&format!(
            "{INSTALLATION_SELECT} WHERE i.org = $1 AND i.id = $2 FOR UPDATE OF i"
        ))
        .bind(org)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        sqlx::query("DELETE FROM library_installations WHERE org = $1 AND id = $2")
            .bind(org)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(store_err)?;
        let removed = installation_from_row(&row);
        let record = record.map(|r| r.noting("library", removed.name.as_str().into()));
        record_change(&mut tx, record.as_ref())
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(Some(removed))
    }

    async fn prune_never_installed(
        &self,
        org: &str,
        keep: usize,
        except: &str,
    ) -> Result<u64, LibraryStoreError> {
        // An install racing this marks its version `installed_once` before
        // it commits; the DELETE waits on that row and re-checks it, so it
        // skips the version (READ COMMITTED re-evaluates a locked row). The
        // installations check is a second guard: a version an installation
        // points at is never deleted, whatever `installed_once` says.
        let deleted = sqlx::query(
            "DELETE FROM library_versions v \
             WHERE v.org = $1 AND NOT v.installed_once AND v.content_hash <> $3 \
               AND NOT EXISTS (SELECT 1 FROM library_yanks y \
                               WHERE y.org = v.org AND y.content_hash = v.content_hash) \
               AND NOT EXISTS (SELECT 1 FROM library_installations i \
                               WHERE i.org = v.org AND i.content_hash = v.content_hash) \
               AND v.content_hash NOT IN ( \
                 SELECT k.content_hash FROM library_versions k \
                 WHERE k.org = $1 AND NOT k.installed_once AND k.content_hash <> $3 \
                   AND NOT EXISTS (SELECT 1 FROM library_yanks y \
                                   WHERE y.org = k.org AND y.content_hash = k.content_hash) \
                   AND NOT EXISTS (SELECT 1 FROM library_installations i \
                                   WHERE i.org = k.org AND i.content_hash = k.content_hash) \
                 ORDER BY k.fetched_at DESC, k.content_hash DESC LIMIT $2)",
        )
        .bind(org)
        .bind(i64::try_from(keep).unwrap_or(i64::MAX))
        .bind(except)
        .execute(self.pool())
        .await
        .map_err(|e| match sqlstate(&e).as_deref() {
            // A yank or an install committed between the read and the
            // delete: nothing is lost by pruning on the next fetch instead.
            Some(FOREIGN_KEY_VIOLATION) => LibraryStoreError::Conflict,
            _ => store_err(e),
        })?;
        Ok(deleted.rows_affected())
    }

    async fn yank(
        &self,
        yank: &LibraryYank,
        record: Option<&ChangeRecord>,
    ) -> Result<LibraryYank, LibraryStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        let yanked = sqlx::query(&format!(
            "INSERT INTO library_yanks ({YANK_COLUMNS}) VALUES ($1, $2, $3, $4, $5) \
             ON CONFLICT (org, content_hash) DO NOTHING"
        ))
        .bind(&yank.org)
        .bind(&yank.content_hash)
        .bind(&yank.reason)
        .bind(&yank.yanked_by)
        .bind(yank.yanked_at)
        .execute(&mut *tx)
        .await
        .map_err(|e| match sqlstate(&e).as_deref() {
            Some(FOREIGN_KEY_VIOLATION) => {
                LibraryStoreError::UnknownVersion(yank.content_hash.clone())
            }
            _ => store_err(e),
        })?
        .rows_affected();
        if yanked == 1 {
            record_change(&mut tx, record).await.map_err(store_err)?;
        }
        let row = sqlx::query(&format!(
            "SELECT {YANK_COLUMNS} FROM library_yanks WHERE org = $1 AND content_hash = $2"
        ))
        .bind(&yank.org)
        .bind(&yank.content_hash)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(yank_from_row(&row))
    }

    async fn unyank(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<Option<LibraryYank>, LibraryStoreError> {
        let row = sqlx::query(&format!(
            "DELETE FROM library_yanks WHERE org = $1 AND content_hash = $2 \
             RETURNING {YANK_COLUMNS}"
        ))
        .bind(org)
        .bind(content_hash)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        Ok(row.as_ref().map(yank_from_row))
    }

    async fn yanks(&self, org: &str) -> Result<Vec<LibraryYank>, LibraryStoreError> {
        let rows = sqlx::query(&format!(
            "SELECT {YANK_COLUMNS} FROM library_yanks WHERE org = $1 \
             ORDER BY yanked_at DESC, content_hash COLLATE \"C\""
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        Ok(rows.iter().map(yank_from_row).collect())
    }

    async fn yanked(
        &self,
        org: &str,
        content_hashes: &[String],
    ) -> Result<Vec<LibraryYank>, LibraryStoreError> {
        if content_hashes.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(&format!(
            "SELECT {YANK_COLUMNS} FROM library_yanks \
             WHERE org = $1 AND content_hash = ANY($2) ORDER BY content_hash COLLATE \"C\""
        ))
        .bind(org)
        .bind(content_hashes)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        Ok(rows.iter().map(yank_from_row).collect())
    }

    async fn trusted_sources(&self, org: &str) -> Result<Vec<TrustedSource>, LibraryStoreError> {
        trusted_rows(self.pool(), org).await
    }

    async fn trust_source(&self, t: &TrustedSource) -> Result<TrustedSource, LibraryStoreError> {
        // Under the source's trust lock: an install carrying its grants
        // reads them and installs in one transaction (git-bug 9c54b46).
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        lock_repository(&mut tx, &t.org, &t.source).await?;
        lock_trust(&mut tx, &t.org, &t.source).await?;
        let stored = stored_repository_rows(&mut *tx, &t.org, &t.source).await?;
        let t = &TrustedSource {
            repository_id: repository_given_to(&t.source, &stored, t.repository_id)?,
            ..t.clone()
        };
        let trusted = write_trust(&mut tx, t).await?;
        tx.commit().await.map_err(store_err)?;
        Ok(trusted)
    }

    async fn untrust_source(
        &self,
        org: &str,
        source: &str,
        grants: &[TrustGrant],
        record: Option<&ChangeRecord>,
    ) -> Result<Vec<TrustedSource>, LibraryStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        lock_trust(&mut tx, org, source).await?;
        let mut removed = Vec::new();
        for grant in grants {
            removed.extend(delete_trust(&mut tx, org, source, *grant).await?);
        }
        if removed.is_empty() {
            return Ok(removed);
        }
        let record = record.map(|r| untrust_record(r, &removed));
        record_change(&mut tx, record.as_ref())
            .await
            .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;
        Ok(removed)
    }
}

/// Deletes `org`'s trust in `source` with `grant`; the one deleted, or
/// `None`. The caller holds the source's [`lock_trust`].
async fn delete_trust(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    source: &str,
    grant: TrustGrant,
) -> Result<Option<TrustedSource>, LibraryStoreError> {
    let row = match grant {
        TrustGrant::ForgeCredentials => sqlx::query(
            "DELETE FROM library_trusted_sources \
             WHERE org = $1 \
               AND scarab_library_trust_key(source) = scarab_library_trust_key($2) \
             RETURNING org, source, 'forge_credentials' AS trust_grant, trusted_by, \
                       trusted_at, step_up_ref, repository_id",
        )
        .bind(org)
        .bind(source),
        grant => sqlx::query(
            "DELETE FROM library_source_grants \
             WHERE org = $1 \
               AND scarab_library_trust_key(source) = scarab_library_trust_key($2) \
               AND trust_grant = $3 \
             RETURNING org, source, trust_grant, trusted_by, trusted_at, step_up_ref, \
                       repository_id",
        )
        .bind(org)
        .bind(source)
        .bind(grant.as_str()),
    }
    .fetch_optional(&mut **tx)
    .await
    .map_err(store_err)?;
    row.as_ref().map(trusted_from_row).transpose()
}

/// Stores the grant `t` unless the source has it for the same repository, and
/// returns the stored one; one given to another repository moves. The caller holds the source's [`lock_trust`].
async fn write_trust(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    t: &TrustedSource,
) -> Result<TrustedSource, LibraryStoreError> {
    let repository = id_column(t.repository_id)?;
    let row = match t.grant {
        TrustGrant::ForgeCredentials => {
            sqlx::query(
                "INSERT INTO library_trusted_sources \
                   (org, source, trusted_by, trusted_at, step_up_ref, repository_id) \
                 VALUES ($1, $2, $3, $4, $5, $6) \
                 ON CONFLICT (org, (scarab_library_trust_key(source))) DO UPDATE SET \
                   source = EXCLUDED.source, trusted_by = EXCLUDED.trusted_by, \
                   trusted_at = EXCLUDED.trusted_at, step_up_ref = EXCLUDED.step_up_ref, \
                   repository_id = EXCLUDED.repository_id \
                 WHERE library_trusted_sources.repository_id \
                   IS DISTINCT FROM EXCLUDED.repository_id",
            )
            .bind(&t.org)
            .bind(&t.source)
            .bind(&t.trusted_by)
            .bind(t.trusted_at)
            .bind(&t.step_up_ref)
            .bind(repository)
            .execute(&mut **tx)
            .await
            .map_err(store_err)?;
            sqlx::query(
                "SELECT org, source, 'forge_credentials' AS trust_grant, trusted_by, \
                        trusted_at, step_up_ref, repository_id \
                 FROM library_trusted_sources \
                 WHERE org = $1 \
                   AND scarab_library_trust_key(source) = scarab_library_trust_key($2)",
            )
            .bind(&t.org)
            .bind(&t.source)
            .fetch_one(&mut **tx)
            .await
            .map_err(store_err)?
        }
        grant => {
            sqlx::query(
                "INSERT INTO library_source_grants \
                   (org, source, trust_grant, trusted_by, trusted_at, step_up_ref, \
                    repository_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) \
                 ON CONFLICT (org, (scarab_library_trust_key(source)), trust_grant) \
                 DO UPDATE SET \
                   source = EXCLUDED.source, trusted_by = EXCLUDED.trusted_by, \
                   trusted_at = EXCLUDED.trusted_at, step_up_ref = EXCLUDED.step_up_ref, \
                   repository_id = EXCLUDED.repository_id \
                 WHERE library_source_grants.repository_id \
                   IS DISTINCT FROM EXCLUDED.repository_id",
            )
            .bind(&t.org)
            .bind(&t.source)
            .bind(grant.as_str())
            .bind(&t.trusted_by)
            .bind(t.trusted_at)
            .bind(&t.step_up_ref)
            .bind(repository)
            .execute(&mut **tx)
            .await
            .map_err(store_err)?;
            sqlx::query(
                "SELECT org, source, trust_grant, trusted_by, trusted_at, step_up_ref, \
                        repository_id \
                 FROM library_source_grants \
                 WHERE org = $1 \
                   AND scarab_library_trust_key(source) = scarab_library_trust_key($2) \
                   AND trust_grant = $3",
            )
            .bind(&t.org)
            .bind(&t.source)
            .bind(grant.as_str())
            .fetch_one(&mut **tx)
            .await
            .map_err(store_err)?
        }
    };
    trusted_from_row(&row)
}

const CHOICE_COLUMNS: &str =
    "org, source, request, identity_name, chosen_by, chosen_at, step_up_ref, repository_id";

/// The choices `org` made for `source` (a trust key), by entry name.
async fn choice_rows(
    db: impl sqlx::PgExecutor<'_>,
    org: &str,
    source: &str,
) -> Result<BTreeMap<String, LibraryIdentityChoice>, LibraryStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT {CHOICE_COLUMNS} FROM library_cloud_identities \
         WHERE org = $1 AND scarab_library_trust_key(source) = scarab_library_trust_key($2)"
    ))
    .bind(org)
    .bind(source)
    .fetch_all(db)
    .await
    .map_err(store_err)?;
    Ok(rows
        .iter()
        .map(choice_from_row)
        .map(|c| (c.request.clone(), c))
        .collect())
}

fn choice_from_row(r: &PgRow) -> LibraryIdentityChoice {
    LibraryIdentityChoice {
        org: r.get("org"),
        source: r.get("source"),
        request: r.get("request"),
        identity: r.get("identity_name"),
        chosen_by: r.get("chosen_by"),
        chosen_at: r.get("chosen_at"),
        step_up_ref: r.get("step_up_ref"),
        repository_id: repository_id(r),
    }
}

/// Stores the choice `c`, in place of the one before it; the same identity
/// chosen again for the same repository changes nothing. The caller holds the source's
/// [`lock_trust`].
async fn write_choice(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    c: &LibraryIdentityChoice,
) -> Result<(), LibraryStoreError> {
    sqlx::query(&format!(
        "INSERT INTO library_cloud_identities ({CHOICE_COLUMNS}) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
         ON CONFLICT (org, (scarab_library_trust_key(source)), request) DO UPDATE SET \
           source = EXCLUDED.source, identity_name = EXCLUDED.identity_name, \
           chosen_by = EXCLUDED.chosen_by, chosen_at = EXCLUDED.chosen_at, \
           step_up_ref = EXCLUDED.step_up_ref, repository_id = EXCLUDED.repository_id \
         WHERE library_cloud_identities.identity_name <> EXCLUDED.identity_name \
            OR library_cloud_identities.repository_id IS DISTINCT FROM EXCLUDED.repository_id"
    ))
    .bind(&c.org)
    .bind(&c.source)
    .bind(&c.request)
    .bind(&c.identity)
    .bind(&c.chosen_by)
    .bind(c.chosen_at)
    .bind(&c.step_up_ref)
    .bind(id_column(c.repository_id)?)
    .execute(&mut **tx)
    .await
    .map_err(store_err)?;
    Ok(())
}

/// Removes the choice for one entry; the removed one, or `None`. The caller
/// holds the source's [`lock_trust`].
async fn delete_choice(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    source: &str,
    request: &str,
) -> Result<Option<LibraryIdentityChoice>, LibraryStoreError> {
    let row = sqlx::query(&format!(
        "DELETE FROM library_cloud_identities \
         WHERE org = $1 AND scarab_library_trust_key(source) = scarab_library_trust_key($2) \
           AND request = $3 \
         RETURNING {CHOICE_COLUMNS}"
    ))
    .bind(org)
    .bind(source)
    .bind(request)
    .fetch_optional(&mut **tx)
    .await
    .map_err(store_err)?;
    Ok(row.as_ref().map(choice_from_row))
}

/// Holds the transaction's lock on the ids `org` recorded for the repository
/// of `source` until it ends: two fetches that record one take turns, and a
/// grant or a choice made by hand gets the id the versions have. Taken before
/// [`lock_trust`], by whoever takes both.
async fn lock_repository(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    source: &str,
) -> Result<(), LibraryStoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "scarab library repository\n{org}\n{}",
            repository_match_key(source)
        ))
        .execute(&mut **tx)
        .await
        .map_err(store_err)?;
    Ok(())
}

/// Holds the transaction's lock on `org`'s trust in `source` (its trust
/// key) until it ends: an install carrying the source's grants and a trust
/// or untrust of it take turns. An advisory lock, because a new grant is a
/// new row that no row lock covers.
async fn lock_trust(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    source: &str,
) -> Result<(), LibraryStoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "scarab library trust\n{org}\n{}",
            trust_match_key(source)
        ))
        .execute(&mut **tx)
        .await
        .map_err(store_err)?;
    Ok(())
}

/// What `org` gives the versions `hashes`, by hash
/// ([`LibraryStore::held_by_versions`]), in one statement: a fetch that
/// records a repository's id on a version and its grants is seen whole or not
/// at all.
async fn held_rows(
    db: impl sqlx::PgExecutor<'_>,
    org: &str,
    hashes: &[&str],
) -> Result<BTreeMap<String, VersionHolds>, LibraryStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT v.content_hash, v.source, v.repository_id, \
           ARRAY( \
             SELECT 'forge_credentials' FROM library_trusted_sources t \
             WHERE t.org = v.org AND scarab_library_trust_key(t.source) = {VERSION_KEY} \
               AND t.repository_id IS NOT DISTINCT FROM v.repository_id \
             UNION ALL \
             SELECT g.trust_grant FROM library_source_grants g \
             WHERE g.org = v.org AND scarab_library_trust_key(g.source) = {VERSION_KEY} \
               AND g.repository_id IS NOT DISTINCT FROM v.repository_id) AS grants, \
           (SELECT jsonb_object_agg(c.request, c.identity_name) \
            FROM library_cloud_identities c \
            WHERE c.org = v.org AND scarab_library_trust_key(c.source) = {VERSION_KEY} \
              AND c.repository_id IS NOT DISTINCT FROM v.repository_id) AS cloud_identities \
         FROM library_versions v WHERE v.org = $1 AND v.content_hash = ANY($2)"
    ))
    .bind(org)
    .bind(hashes)
    .fetch_all(db)
    .await
    .map_err(store_err)?;
    rows.iter()
        .map(|r| {
            let grants = r
                .get::<Vec<String>, _>("grants")
                .iter()
                .map(|g| parse_grant(g))
                .collect::<Result<_, _>>()?;
            let cloud_identities = r
                .get::<Option<serde_json::Value>, _>("cloud_identities")
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| LibraryStoreError::Store(e.to_string()))?
                .unwrap_or_default();
            Ok((
                r.get("content_hash"),
                VersionHolds {
                    source: r.get("source"),
                    repository_id: repository_id(r),
                    grants,
                    cloud_identities,
                },
            ))
        })
        .collect()
}

/// [`LibraryStore::stored_repositories`].
async fn stored_repository_rows(
    db: impl sqlx::PgExecutor<'_>,
    org: &str,
    source: &str,
) -> Result<Vec<StoredRepository>, LibraryStoreError> {
    let rows = sqlx::query(&format!(
        "SELECT v.repository_id, {VERSION_KEY} = $3 AS same_file, v.fetched_at, \
           EXISTS (SELECT 1 FROM library_installations i \
                   WHERE i.org = v.org AND i.content_hash = v.content_hash) AS held \
         FROM library_versions v WHERE v.org = $1 AND {REPOSITORY_KEY} = $2 \
         UNION ALL \
         SELECT repository_id, false, 0, true \
         FROM library_trusted_sources WHERE org = $1 AND {REPOSITORY_KEY} = $2 \
         UNION ALL \
         SELECT repository_id, false, 0, true \
         FROM library_source_grants WHERE org = $1 AND {REPOSITORY_KEY} = $2 \
         UNION ALL \
         SELECT repository_id, false, 0, true \
         FROM library_cloud_identities WHERE org = $1 AND {REPOSITORY_KEY} = $2"
    ))
    .bind(org)
    .bind(repository_match_key(source))
    .bind(trust_match_key(source))
    .fetch_all(db)
    .await
    .map_err(store_err)?;
    Ok(rows
        .iter()
        .map(|r| StoredRepository {
            repository_id: repository_id(r),
            held: r.get("held"),
            version: r.get::<bool, _>("same_file").then(|| StoredVersion {
                installed: r.get("held"),
                fetched_at: r.get("fetched_at"),
            }),
        })
        .collect())
}

/// The sources `org` trusts, each grant a row, by source then grant.
async fn trusted_rows<'e, E>(exec: E, org: &str) -> Result<Vec<TrustedSource>, LibraryStoreError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    // Trust with forge credentials is a row of `library_trusted_sources`;
    // every other grant is a row of `library_source_grants` (migration
    // 0095).
    let rows = sqlx::query(
        // Postgres refuses an expression (COLLATE) in a UNION's own
        // ORDER BY, so the union is ordered from outside.
        "SELECT * FROM ( \
            SELECT org, source, 'forge_credentials' AS trust_grant, trusted_by, trusted_at, \
                   step_up_ref, repository_id \
            FROM library_trusted_sources WHERE org = $1 \
            UNION ALL \
            SELECT org, source, trust_grant, trusted_by, trusted_at, step_up_ref, \
                   repository_id \
            FROM library_source_grants WHERE org = $1 \
         ) t \
         ORDER BY source COLLATE \"C\", trust_grant COLLATE \"C\"",
    )
    .bind(org)
    .fetch_all(exec)
    .await
    .map_err(store_err)?;
    rows.iter().map(trusted_from_row).collect()
}

impl PostgresDb {
    /// [`LibraryStore::install`], and with `permissions` (the grants it
    /// carries and what it gives) [`LibraryStore::install_giving`]: the
    /// source's grants are read, and what it gives is written, in this
    /// transaction under [`lock_trust`], which a trust, an untrust and an
    /// identity choice of the source take too.
    async fn install_tx(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
        permissions: Option<(&BTreeSet<TrustGrant>, &InstallGives)>,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        // Locked, so its repository's id is not recorded in between: what the
        // install gives is stored with the id its version has.
        let version = sqlx::query(
            "SELECT source, repository_id FROM library_versions \
             WHERE org = $1 AND content_hash = $2 FOR NO KEY UPDATE",
        )
        .bind(&new.org)
        .bind(&new.content_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_err)?;
        let Some(version) = version else {
            return Err(LibraryStoreError::UnknownVersion(new.content_hash.clone()));
        };
        let source: String = version.get("source");
        let repository_id = repository_id(&version);
        let mut held = VersionHolds::default();
        if let Some((carry, gives)) = permissions {
            let key = trust_key(&source);
            lock_trust(&mut tx, &new.org, key).await?;
            held = held_rows(&mut *tx, &new.org, &[new.content_hash.as_str()])
                .await?
                .remove(&new.content_hash)
                .unwrap_or_default();
            if &held.grants != carry {
                return Err(LibraryStoreError::CarriedGrants(held.grants));
            }
            gives.check_shown(&held.cloud_identities)?;
        }
        // The write itself checks `replaces`, so two admins racing cannot
        // both pass a read and then overwrite each other: a first install
        // only inserts (a row another install committed is a unique
        // violation), and an upgrade only updates the row that still holds
        // the version it names.
        let map_write = |e: sqlx::Error| match sqlstate(&e).as_deref() {
            Some(UNIQUE_VIOLATION) => LibraryStoreError::Conflict,
            Some(FOREIGN_KEY_VIOLATION) => {
                LibraryStoreError::UnknownVersion(new.content_hash.clone())
            }
            _ => store_err(e),
        };
        let written = match replaces {
            Replaces::Nothing => {
                // 40 random bits collide about never; when they do, the
                // default mints another on the next try.
                let mut written = 0;
                for _ in 0..3 {
                    written = sqlx::query(
                        "INSERT INTO library_installations \
                         (org, name, content_hash, installed_by, installed_at, step_up_ref, \
                          requested_ref, resolved_commit, ref_for_hash) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $3) \
                         ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(&new.org)
                    .bind(&new.name)
                    .bind(&new.content_hash)
                    .bind(&new.installed_by)
                    .bind(new.installed_at)
                    .bind(&new.step_up_ref)
                    .bind(&new.requested_ref)
                    .bind(&new.resolved_commit)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_write)?
                    .rows_affected();
                    if written == 1 {
                        break;
                    }
                }
                if written == 0 {
                    return Err(LibraryStoreError::Store(
                        "no free installation id after 3 tries".into(),
                    ));
                }
                written
            }
            Replaces::Version(h) => sqlx::query(
                "UPDATE library_installations SET \
                   content_hash = $3, installed_by = $4, installed_at = $5, step_up_ref = $6, \
                   requested_ref = $8, resolved_commit = $9, ref_for_hash = $3 \
                 WHERE org = $1 AND name = $2 AND content_hash = $7",
            )
            .bind(&new.org)
            .bind(&new.name)
            .bind(&new.content_hash)
            .bind(&new.installed_by)
            .bind(new.installed_at)
            .bind(&new.step_up_ref)
            .bind(h)
            .bind(&new.requested_ref)
            .bind(&new.resolved_commit)
            .execute(&mut *tx)
            .await
            .map_err(map_write)?
            .rows_affected(),
        };
        if written == 0 {
            return Err(LibraryStoreError::Conflict);
        }
        sqlx::query(
            "UPDATE library_versions SET installed_once = true \
             WHERE org = $1 AND content_hash = $2 AND NOT installed_once",
        )
        .bind(&new.org)
        .bind(&new.content_hash)
        .execute(&mut *tx)
        .await
        .map_err(store_err)?;
        if let Some((_, gives)) = permissions {
            let source = trust_key(&source);
            for &grant in &gives.allow {
                write_trust(
                    &mut tx,
                    &TrustedSource {
                        org: new.org.clone(),
                        source: source.to_string(),
                        grant,
                        trusted_by: new.installed_by.clone(),
                        trusted_at: new.installed_at,
                        step_up_ref: new.step_up_ref.clone(),
                        repository_id,
                    },
                )
                .await?;
            }
            for (request, identity) in &gives.cloud_identities {
                match identity {
                    Some(identity) => {
                        write_choice(
                            &mut tx,
                            &LibraryIdentityChoice {
                                org: new.org.clone(),
                                source: source.to_string(),
                                request: request.clone(),
                                identity: identity.clone(),
                                chosen_by: new.installed_by.clone(),
                                chosen_at: new.installed_at,
                                step_up_ref: new.step_up_ref.clone(),
                                repository_id,
                            },
                        )
                        .await?;
                    }
                    // A choice made for another repository of the name is not
                    // this version's to take back.
                    None if held.cloud_identities.contains_key(request) => {
                        delete_choice(&mut tx, &new.org, source, request).await?;
                    }
                    None => {}
                }
            }
        }
        let row = sqlx::query(&format!(
            "{INSTALLATION_SELECT} WHERE i.org = $1 AND i.name = $2"
        ))
        .bind(&new.org)
        .bind(&new.name)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        tx.commit()
            .await
            .map_err(|e| match sqlstate(&e).as_deref() {
                Some(UNIQUE_VIOLATION) => LibraryStoreError::Conflict,
                _ => store_err(e),
            })?;
        Ok(installation_from_row(&row))
    }
}

fn parse_grant(grant: &str) -> Result<TrustGrant, LibraryStoreError> {
    TrustGrant::parse(grant)
        .ok_or_else(|| LibraryStoreError::Store(format!("unknown library trust grant `{grant}`")))
}

fn trusted_from_row(r: &PgRow) -> Result<TrustedSource, LibraryStoreError> {
    let grant: String = r.get("trust_grant");
    Ok(TrustedSource {
        org: r.get("org"),
        source: r.get("source"),
        grant: parse_grant(&grant)?,
        trusted_by: r.get("trusted_by"),
        trusted_at: r.get("trusted_at"),
        step_up_ref: r.get("step_up_ref"),
        repository_id: repository_id(r),
    })
}
