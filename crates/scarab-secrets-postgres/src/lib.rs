//! Postgres adapter for the [`scarab_secrets::SecretProvider`] port with
//! **envelope encryption** at rest (ADR-0014, 0032).
//!
//! Each secret gets a fresh random 256-bit *data key*; the value is sealed with
//! AES-256-GCM under that data key, and the data key is itself sealed
//! (AES-256-GCM) under a *master key*. Postgres stores only ciphertext, the
//! wrapped data key, and the two nonces — never plaintext. Master keys are
//! provided explicitly by the composition root as a [`MasterKeySet`]
//! (`scarab_server::config` parses `SCARAB_MASTER_KEYS` / `SCARAB_MASTER_KEY`
//! and gates boot, ADR-0048); the provider is pluggable (a KMS-backed master
//! key later — a key ARN is just another `key_id`). This adapter never reads
//! env.
//!
//! # Master-key rotation (git-bug f37463a)
//!
//! Every row is **stamped** with the fingerprint of the master key that
//! wrapped its data key (`key_id`, plus `wrapped_at`). A [`MasterKeySet`]
//! holds one *active* writer plus decrypt-only members, so rotation is:
//! configure `[new, old]`, and every read (and the boot sweep,
//! [`PostgresSecrets::rewrap_all`]) re-wraps the row's data key under the
//! active key — the value ciphertext never moves. `key_id IS NULL` marks a
//! row written before key identity existed; it opens by trying every
//! configured key (AES-GCM cannot distinguish wrong-key from wrong-AAD, so
//! trial is the only sound option), and each successful open stamps the row,
//! so trials decay to zero.
//!
//! Non-goals, stated on purpose: no per-tenant keys; no KMS yet; no value
//! re-encryption — except the one-time whole-row upgrade of a legacy
//! empty-AAD row, which preserves the invariant that a **stamped row is
//! always AAD-bound**.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};

use async_trait::async_trait;
use scarab_secrets::{Sealer, Secret, SecretError, SecretProvider, SecretScope};

/// The key identity: hex of the first 8 bytes of SHA-256(raw key bytes)
/// (16 chars). Derived, not operator-assigned, so it is self-verifying — an
/// operator cannot reuse a name for different bytes (which would poison
/// diagnosis) or give two names to the same bytes (phantom "unrotated" rows).
pub fn fingerprint(key: &[u8; 32]) -> String {
    let digest = Sha256::digest(key);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// An ordered set of master keys: the **first is the active writer**, the
/// rest are decrypt-only (rotation candidates being drained). Fingerprints
/// are derived at construction; duplicates are rejected — the active key
/// appearing again as a "decrypt-only" member is the same misconfiguration.
#[derive(Clone)]
pub struct MasterKeySet {
    /// `(fingerprint, key)`; index 0 is the active writer.
    keys: Vec<(String, [u8; 32])>,
}

impl std::fmt::Debug for MasterKeySet {
    /// Fingerprints only — key material never reaches a formatter.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MasterKeySet")
            .field("fingerprints", &self.fingerprints())
            .finish()
    }
}

impl MasterKeySet {
    /// Build a set from raw keys, first = active writer. Rejects an empty
    /// list and duplicate keys (by fingerprint). Errors name fingerprints
    /// only, never key material.
    pub fn new(keys: Vec<[u8; 32]>) -> Result<Self, SecretError> {
        if keys.is_empty() {
            return Err(SecretError::Backend(
                "master key set is empty — at least one key (the active writer) is required".into(),
            ));
        }
        let mut out: Vec<(String, [u8; 32])> = Vec::with_capacity(keys.len());
        for key in keys {
            let fp = fingerprint(&key);
            if out.iter().any(|(f, _)| *f == fp) {
                return Err(SecretError::Backend(format!(
                    "master key set contains the same key twice (fingerprint {fp}) — a \
                     decrypt-only member must be a different key from the active writer"
                )));
            }
            out.push((fp, key));
        }
        Ok(Self { keys: out })
    }

    /// A one-key set (the pre-rotation shape): that key is the active writer.
    pub fn single(key: [u8; 32]) -> Self {
        Self {
            keys: vec![(fingerprint(&key), key)],
        }
    }

    /// Fingerprint of the active writer key.
    pub fn active_fingerprint(&self) -> &str {
        &self.keys[0].0
    }

    /// All fingerprints, active first.
    pub fn fingerprints(&self) -> Vec<String> {
        self.keys.iter().map(|(f, _)| f.clone()).collect()
    }

    fn active(&self) -> &(String, [u8; 32]) {
        &self.keys[0]
    }

    fn configured_list(&self) -> String {
        self.fingerprints().join(", ")
    }
}

/// One `secrets` row as read from the database — sealed material only, never
/// plaintext. This is the snapshot the compare-and-swap in
/// [`PostgresSecrets::rewrap_row`] guards against: a concurrent write that
/// changes `wrapped_key` after this was read makes the rewrap a no-op.
#[derive(Debug, Clone)]
pub struct SealedRow {
    pub ciphertext: Vec<u8>,
    pub value_nonce: Vec<u8>,
    pub wrapped_key: Vec<u8>,
    pub key_nonce: Vec<u8>,
    /// Fingerprint of the wrapping master key; `None` = written before key
    /// identity existed (opens by trial, see the decrypt ladder).
    pub key_id: Option<String>,
}

/// What [`PostgresSecrets::rewrap_row`] did to a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewrapOutcome {
    /// Stamped with the active key already — nothing to do.
    AlreadyActive,
    /// Data key re-wrapped under the active key and stamped; the value
    /// ciphertext was not touched.
    Rewrapped,
    /// A legacy empty-AAD row was upgraded **whole** (value resealed
    /// AAD-bound under a fresh data key, wrap under the active key, stamped)
    /// in one UPDATE — every crash lands pure-legacy or fully-upgraded.
    UpgradedLegacy,
    /// A concurrent write changed the row after our snapshot; the CAS matched
    /// nothing and the newer row was left alone.
    LostRace,
}

/// Summary of one [`PostgresSecrets::rewrap_all`] sweep pass. Counts only —
/// never row contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RewrapSummary {
    /// Rows whose data key was re-wrapped under the active key (value untouched).
    pub rewrapped: u64,
    /// Legacy empty-AAD rows upgraded whole (value resealed AAD-bound).
    pub upgraded_legacy: u64,
    /// Rows a concurrent write beat us to — converged by the winner, not us.
    pub lost_races: u64,
    /// Rows that could not be opened (sealing key absent, or corrupt):
    /// warned and skipped, never a boot failure.
    pub unreadable: u64,
    /// Rows still under a non-active key AFTER the pass — the value of the
    /// `scarab_secrets_rows_under_nonactive_key` gauge. Zero (plus no
    /// warnings) means the old key is safe to drop.
    pub remaining: u64,
}

/// Which arm of the decrypt ladder opened a wrap: AAD-bound (post-#4e1e40d
/// writes) or the legacy empty-AAD format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrapArm {
    Aad,
    LegacyEmpty,
}

/// Advisory-lock key for this crate's self-migration (`pg_advisory_xact_lock`)
/// so concurrent replicas booting at once serialize their DDL instead of
/// deadlocking on `ALTER TABLE`. Scoped to this crate; no other migrator uses
/// or contends on it.
const MIGRATE_LOCK_KEY: i64 = 0x5363_7262_5365_6372; // "ScrbSecr"

/// The SQL form of [`SecretScope::project_folded`] over a stored scope
/// string: the Project of a `repo:{org}/{project}` or
/// `env:{org}/{project}/{environment}` scope folded by `lower(… COLLATE
/// "C")` (ASCII only, as `scarab_forge::project_name_key`), everything else
/// byte for byte. An org holds no `/`, so the first `/` ends it; in an
/// `env:` scope the Project ends at the next one. Every read, write and
/// delete matches a row by this, never by the stored text, and the unique
/// index [`SCOPE_MATCH_INDEX`] holds one row per (folded scope, key).
///
/// The stored `scope` keeps the spelling the row was written under: it is
/// the row's AEAD associated data ([`row_aad`]), so a row opens only under
/// it. Migration 0127 of the main store creates the same function, and
/// sets aside the rows that already shared a folded scope and key.
pub const SCOPE_MATCH_FUNCTION: &str = r#"
CREATE FUNCTION scarab_secret_scope_match(scope TEXT) RETURNS TEXT
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $fn$
    SELECT CASE
        WHEN starts_with(scope, 'repo:') AND strpos(scope, '/') > 0 THEN
            substr(scope, 1, strpos(scope, '/'))
                || lower(substr(scope, strpos(scope, '/') + 1) COLLATE "C")
        WHEN starts_with(scope, 'env:') AND strpos(scope, '/') > 0 THEN
            substr(scope, 1, strpos(scope, '/'))
                || lower(split_part(substr(scope, strpos(scope, '/') + 1), '/', 1) COLLATE "C")
                || substr(substr(scope, strpos(scope, '/') + 1),
                          length(split_part(substr(scope, strpos(scope, '/') + 1), '/', 1)) + 1)
        ELSE scope
    END
$fn$"#;

/// One row per (folded scope, key): a second spelling of a Project's scope
/// cannot hold a key the first holds.
const SCOPE_MATCH_INDEX: &str = "CREATE UNIQUE INDEX IF NOT EXISTS secrets_scope_match_key
     ON secrets (scarab_secret_scope_match(scope), key)";

/// A row's scope matched as [`SCOPE_MATCH_FUNCTION`] folds it, against the
/// scope bound as `$1`.
const MATCHES_SCOPE: &str = "scarab_secret_scope_match(scope) = scarab_secret_scope_match($1)";

/// SQLSTATE `unique_violation`.
const UNIQUE_VIOLATION: &str = "23505";

/// The length of an AES-GCM tag: a sealed empty value is this long.
const GCM_TAG_BYTES: usize = 16;

/// A Postgres-backed, envelope-encrypting secret provider. Always connected:
/// Postgres is mandatory (ADR-0048) — the unconnected construction was
/// deleted, not guarded.
pub struct PostgresSecrets {
    pool: PgPool,
    /// The master keys: first wraps every new write, the rest decrypt only.
    keys: MasterKeySet,
}

impl PostgresSecrets {
    /// Connect a fresh pool from `url` with an explicit master key set.
    pub async fn connect(url: &str, keys: MasterKeySet) -> Result<Self, SecretError> {
        let pool = PgPool::connect(url)
            .await
            .map_err(|e| SecretError::Backend(e.to_string()))?;
        Ok(Self::with_keys(pool, keys))
    }

    /// Wire a pool with a single master key (a one-key [`MasterKeySet`]).
    pub fn with_master(pool: PgPool, master: [u8; 32]) -> Self {
        Self::with_keys(pool, MasterKeySet::single(master))
    }

    /// Wire a pool with an explicit master key set.
    pub fn with_keys(pool: PgPool, keys: MasterKeySet) -> Self {
        Self { pool, keys }
    }

    /// Ensure the `secrets` table exists with the current shape. Idempotent
    /// (CREATE IF NOT EXISTS + ADD COLUMN IF NOT EXISTS) so it coexists with
    /// the main store's migrations on the same database without contending
    /// over a shared migration-tracking table. The whole thing runs inside a
    /// transaction holding an advisory lock so N replicas booting at once
    /// serialize instead of racing the DDL.
    pub async fn migrate(&self) -> Result<(), SecretError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| SecretError::Backend(e.to_string()))?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATE_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(|e| SecretError::Backend(e.to_string()))?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS secrets (
                scope       TEXT  NOT NULL,
                key         TEXT  NOT NULL,
                ciphertext  BYTEA NOT NULL,
                value_nonce BYTEA NOT NULL,
                wrapped_key BYTEA NOT NULL,
                key_nonce   BYTEA NOT NULL,
                key_id      TEXT,
                wrapped_at  TIMESTAMPTZ,
                PRIMARY KEY (scope, key)
            )",
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| SecretError::Backend(e.to_string()))?;
        // Pre-rotation tables (git-bug f37463a): nullable on purpose — NULL
        // means "written before key identity existed" and drives the trial
        // arm of the decrypt ladder.
        for alter in [
            "ALTER TABLE secrets ADD COLUMN IF NOT EXISTS key_id TEXT",
            "ALTER TABLE secrets ADD COLUMN IF NOT EXISTS wrapped_at TIMESTAMPTZ",
        ] {
            sqlx::query(alter)
                .execute(&mut *tx)
                .await
                .map_err(|e| SecretError::Backend(e.to_string()))?;
        }
        // A Project's scope matched ignoring case. Migration 0127 of the
        // main store made both on a database that had this table; this
        // makes them where the table is new.
        let has_function: bool = sqlx::query_scalar(
            "SELECT to_regprocedure('scarab_secret_scope_match(text)') IS NOT NULL",
        )
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| SecretError::Backend(e.to_string()))?;
        if !has_function {
            sqlx::raw_sql(SCOPE_MATCH_FUNCTION)
                .execute(&mut *tx)
                .await
                .map_err(|e| SecretError::Backend(e.to_string()))?;
        }
        sqlx::query(SCOPE_MATCH_INDEX)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                SecretError::Backend(format!(
                    "secrets: could not index scopes by Project ignoring case \
                     (rows that differ only in a Project's case hold the same key; \
                     migration 0127 of the main store sets them aside): {e}"
                ))
            })?;
        tx.commit()
            .await
            .map_err(|e| SecretError::Backend(e.to_string()))?;
        Ok(())
    }

    fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// The decrypt ladder (git-bug f37463a): recover the data key and which
    /// (key, AAD-arm) opened the wrap.
    ///
    /// - `key_id = X` stamped: exact lookup. X unconfigured is the loud,
    ///   specific diagnosis (no trial). X found gets **one arm** — AAD-bound
    ///   only, because stamping postdates AAD binding, so a tag failure here
    ///   unambiguously means corruption/tamper.
    /// - `key_id NULL` (legacy): try every configured key in order (active
    ///   first), each with the two-arm AAD-then-empty ladder. All-fail cannot
    ///   distinguish "pre-rotation key absent" from "corrupt" (GCM), and the
    ///   error says so.
    ///
    /// Errors carry fingerprints, never key material or values.
    fn unwrap_data_key(
        &self,
        scope_text: &str,
        key: &str,
        row: &SealedRow,
    ) -> Result<([u8; 32], usize, WrapArm), SecretError> {
        let aad = row_aad(scope_text, key);
        match &row.key_id {
            Some(fp) => {
                let Some(idx) = self.keys.keys.iter().position(|(f, _)| f == fp) else {
                    return Err(SecretError::Backend(format!(
                        "secret {scope_text}/{key} is sealed under master key {fp}, which is \
                         not configured — configured master keys: [{}]. To rotate it forward, \
                         add the sealing key to SCARAB_MASTER_KEYS as a decrypt-only member",
                        self.keys.configured_list()
                    )));
                };
                let dk = decrypt(
                    &self.keys.keys[idx].1,
                    &row.key_nonce,
                    &row.wrapped_key,
                    &aad,
                )
                .map_err(|_| {
                    SecretError::Backend(format!(
                        "secret {scope_text}/{key} fails authentication under its stamped \
                             master key {fp} — the row is corrupt or was tampered with \
                             (stamped rows are always AAD-bound, so a wrong key is ruled out)"
                    ))
                })?;
                Ok((key32(dk)?, idx, WrapArm::Aad))
            }
            None => {
                for (idx, (_fp, k)) in self.keys.keys.iter().enumerate() {
                    if let Ok(dk) = decrypt(k, &row.key_nonce, &row.wrapped_key, &aad) {
                        return Ok((key32(dk)?, idx, WrapArm::Aad));
                    }
                    if let Ok(dk) = decrypt(k, &row.key_nonce, &row.wrapped_key, b"") {
                        return Ok((key32(dk)?, idx, WrapArm::LegacyEmpty));
                    }
                }
                Err(SecretError::Backend(format!(
                    "legacy secret row {scope_text}/{key} (written before key identity) is not \
                     openable under any configured master key [{}] — the pre-rotation master \
                     key is absent from SCARAB_MASTER_KEYS, OR the row is corrupt (AES-GCM \
                     cannot distinguish the two)",
                    self.keys.configured_list()
                )))
            }
        }
    }

    /// Converge one row toward the active key, guarded by a compare-and-swap
    /// on the snapshot's `wrapped_key` (a concurrent `put` wins; we never
    /// clobber a newer row). Two shapes, branching on which arm opened:
    ///
    /// - AAD arm (stamped under a non-active key, or a post-AAD pre-rotation
    ///   NULL row): re-wrap the data key + stamp — `wrapped_key`, `key_nonce`,
    ///   `key_id`, `wrapped_at` in one UPDATE. **Value untouched.**
    /// - legacy empty-AAD arm: whole-row upgrade — value resealed AAD-bound
    ///   under a fresh data key, all six columns in **one UPDATE**, so every
    ///   crash lands pure-legacy or fully-upgraded. Stamp-only here would
    ///   brick the row behind the stamped path's single AAD arm; this branch
    ///   is what keeps "stamped ⇒ AAD-bound" true.
    ///
    /// This is the shared per-row unit behind rewrap-on-read and the boot
    /// sweep; it is `pub` so a test can reproduce the race's intermediate
    /// state (a stale snapshot) directly.
    pub async fn rewrap_row(
        &self,
        scope_text: &str,
        key: &str,
        row: &SealedRow,
    ) -> Result<RewrapOutcome, SecretError> {
        let (data_key, _idx, arm) = self.unwrap_data_key(scope_text, key, row)?;
        let (active_fp, active_key) = self.keys.active();
        let aad = row_aad(scope_text, key);
        match arm {
            WrapArm::Aad => {
                if row.key_id.as_deref() == Some(active_fp.as_str()) {
                    return Ok(RewrapOutcome::AlreadyActive);
                }
                let (wrapped_key, key_nonce) = encrypt(active_key, &data_key, &aad)?;
                let res = sqlx::query(
                    "UPDATE secrets
                     SET wrapped_key = $1, key_nonce = $2, key_id = $3, wrapped_at = now()
                     WHERE scope = $4 AND key = $5 AND wrapped_key = $6",
                )
                .bind(&wrapped_key)
                .bind(&key_nonce)
                .bind(active_fp)
                .bind(scope_text)
                .bind(key)
                .bind(&row.wrapped_key)
                .execute(self.pool())
                .await
                .map_err(|e| SecretError::Backend(e.to_string()))?;
                Ok(if res.rows_affected() == 0 {
                    RewrapOutcome::LostRace
                } else {
                    RewrapOutcome::Rewrapped
                })
            }
            WrapArm::LegacyEmpty => {
                // The plaintext is momentarily in memory (dropped with this
                // scope) — the price of draining the empty-AAD debt.
                let value =
                    decrypt(&data_key, &row.value_nonce, &row.ciphertext, b"").map_err(|_| {
                        SecretError::Backend(format!(
                            "legacy secret row {scope_text}/{key}: the data key unwraps but \
                             the value fails authentication — the row is corrupt"
                        ))
                    })?;
                let fresh: [u8; 32] = random_bytes();
                let (ciphertext, value_nonce) = encrypt(&fresh, &value, &aad)?;
                let (wrapped_key, key_nonce) = encrypt(active_key, &fresh, &aad)?;
                let res = sqlx::query(
                    "UPDATE secrets
                     SET ciphertext = $1, value_nonce = $2, wrapped_key = $3, key_nonce = $4,
                         key_id = $5, wrapped_at = now()
                     WHERE scope = $6 AND key = $7 AND wrapped_key = $8",
                )
                .bind(&ciphertext)
                .bind(&value_nonce)
                .bind(&wrapped_key)
                .bind(&key_nonce)
                .bind(active_fp)
                .bind(scope_text)
                .bind(key)
                .bind(&row.wrapped_key)
                .execute(self.pool())
                .await
                .map_err(|e| SecretError::Backend(e.to_string()))?;
                Ok(if res.rows_affected() == 0 {
                    RewrapOutcome::LostRace
                } else {
                    RewrapOutcome::UpgradedLegacy
                })
            }
        }
    }

    /// The boot sweep (f37463a): converge every row to the active key —
    /// batched keyset pagination, **one row processed per iteration** (a
    /// legacy value's plaintext exists only transiently inside that row's
    /// [`rewrap_row`](Self::rewrap_row); nothing is collected). Runs on every
    /// core replica: the per-row CAS makes concurrent sweeps safe and the
    /// work converges to zero, so no leader lease is needed. Unreadable rows
    /// are logged (fingerprint-naming errors; at `debug` when
    /// `unreadable_at_debug` — dev-insecure debris) and skipped — the sweep
    /// never fails boot over a row.
    pub async fn rewrap_all(
        &self,
        unreadable_at_debug: bool,
    ) -> Result<RewrapSummary, SecretError> {
        const SWEEP_BATCH: i64 = 100;
        let active_fp = self.keys.active_fingerprint().to_string();
        let mut summary = RewrapSummary::default();
        // Keyset cursor (strictly-greater on the PK) rather than re-querying
        // the filter from the top: unreadable rows keep matching the filter,
        // and a moving cursor is what stops them from wedging the loop.
        let mut cursor: Option<(String, String)> = None;
        loop {
            let query = match &cursor {
                Some((s, k)) => sqlx::query(
                    "SELECT scope, key, ciphertext, value_nonce, wrapped_key, key_nonce, key_id
                     FROM secrets
                     WHERE (scope, key) > ($1, $2) AND key_id IS DISTINCT FROM $3
                     ORDER BY scope, key LIMIT $4",
                )
                .bind(s.clone())
                .bind(k.clone())
                .bind(&active_fp)
                .bind(SWEEP_BATCH),
                None => sqlx::query(
                    "SELECT scope, key, ciphertext, value_nonce, wrapped_key, key_nonce, key_id
                     FROM secrets
                     WHERE key_id IS DISTINCT FROM $1
                     ORDER BY scope, key LIMIT $2",
                )
                .bind(&active_fp)
                .bind(SWEEP_BATCH),
            };
            let rows = query
                .fetch_all(self.pool())
                .await
                .map_err(|e| SecretError::Backend(e.to_string()))?;
            let batch_len = rows.len();
            for db_row in rows {
                let scope_text = db_row.get::<String, _>("scope");
                let key = db_row.get::<String, _>("key");
                let sealed = SealedRow {
                    ciphertext: db_row.get::<Vec<u8>, _>("ciphertext"),
                    value_nonce: db_row.get::<Vec<u8>, _>("value_nonce"),
                    wrapped_key: db_row.get::<Vec<u8>, _>("wrapped_key"),
                    key_nonce: db_row.get::<Vec<u8>, _>("key_nonce"),
                    key_id: db_row.get::<Option<String>, _>("key_id"),
                };
                match self.rewrap_row(&scope_text, &key, &sealed).await {
                    Ok(RewrapOutcome::Rewrapped) => summary.rewrapped += 1,
                    Ok(RewrapOutcome::UpgradedLegacy) => summary.upgraded_legacy += 1,
                    Ok(RewrapOutcome::LostRace) => summary.lost_races += 1,
                    // Filtered out by the WHERE; a concurrent read may still
                    // have converged the row between SELECT and here.
                    Ok(RewrapOutcome::AlreadyActive) => {}
                    Err(e) => {
                        summary.unreadable += 1;
                        if unreadable_at_debug {
                            tracing::debug!(
                                scope = %scope_text,
                                key,
                                "rewrap sweep: row skipped (dev-insecure debris?): {e}"
                            );
                        } else {
                            tracing::warn!(
                                scope = %scope_text,
                                key,
                                "rewrap sweep: row skipped: {e}"
                            );
                        }
                    }
                }
                cursor = Some((scope_text, key));
            }
            if batch_len < SWEEP_BATCH as usize {
                break;
            }
        }
        // What is still under a non-active key AFTER the pass — the gauge.
        let remaining =
            sqlx::query("SELECT count(*) AS n FROM secrets WHERE key_id IS DISTINCT FROM $1")
                .bind(&active_fp)
                .fetch_one(self.pool())
                .await
                .map_err(|e| SecretError::Backend(e.to_string()))?
                .get::<i64, _>("n");
        summary.remaining = remaining.max(0) as u64;
        Ok(summary)
    }
}

#[async_trait]
impl SecretProvider for PostgresSecrets {
    async fn get(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError> {
        // Matched by the folded scope; opened under the scope text the row
        // was written under, which is its associated data.
        let db_row = sqlx::query(&format!(
            "SELECT scope, ciphertext, value_nonce, wrapped_key, key_nonce, key_id
             FROM secrets WHERE {MATCHES_SCOPE} AND key = $2"
        ))
        .bind(scope_key(scope))
        .bind(key)
        .fetch_optional(self.pool())
        .await
        .map_err(|e| SecretError::Backend(e.to_string()))?
        .ok_or(SecretError::NotFound)?;
        let scope_text = db_row.get::<String, _>("scope");

        let row = SealedRow {
            ciphertext: db_row.get::<Vec<u8>, _>("ciphertext"),
            value_nonce: db_row.get::<Vec<u8>, _>("value_nonce"),
            wrapped_key: db_row.get::<Vec<u8>, _>("wrapped_key"),
            key_nonce: db_row.get::<Vec<u8>, _>("key_nonce"),
            key_id: db_row.get::<Option<String>, _>("key_id"),
        };

        // Unwrap the data key via the ladder, then open the value with the
        // same AAD arm the wrap opened under (a legacy row is legacy whole).
        let aad = row_aad(&scope_text, key);
        let (data_key, _idx, arm) = self.unwrap_data_key(&scope_text, key, &row)?;
        let value = match arm {
            WrapArm::Aad => decrypt(&data_key, &row.value_nonce, &row.ciphertext, &aad)?,
            WrapArm::LegacyEmpty => {
                tracing::debug!(
                    scope = %scope_text,
                    key,
                    "secret row predates AAD binding; decrypted via legacy no-AAD path \
                     (rewrap-on-read upgrades it now)"
                );
                decrypt(&data_key, &row.value_nonce, &row.ciphertext, b"")?
            }
        };

        // Rewrap-on-read: converge toward the active key. Best-effort — the
        // read already succeeded, so a rewrap failure is logged (fingerprints
        // only), never surfaced; the boot sweep or a later read retries.
        let needs_rewrap = arm == WrapArm::LegacyEmpty
            || row.key_id.as_deref() != Some(self.keys.active_fingerprint());
        if needs_rewrap {
            match self.rewrap_row(&scope_text, key, &row).await {
                Ok(RewrapOutcome::LostRace) => tracing::debug!(
                    scope = %scope_text,
                    key,
                    "rewrap-on-read lost to a concurrent write; the newer row stands"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    scope = %scope_text,
                    key,
                    "rewrap-on-read failed (read succeeded; a later read or the boot \
                     sweep retries): {e}"
                ),
            }
        }

        Ok(Secret {
            key: key.to_string(),
            value,
        })
    }

    async fn put(&self, scope: &SecretScope, secret: Secret) -> Result<(), SecretError> {
        // Fresh per-secret data key; seal the value under it, then wrap it
        // under the ACTIVE master key and stamp the row with that key's
        // fingerprint. Both seals bind the row identity (scope, key) as AAD
        // so the sealed bytes cannot be replayed onto a different row
        // (git-bug 4e1e40d).
        //
        // A row already holding the key for this scope in another spelling
        // of its Project is overwritten under its own spelling, which its
        // seals must bind. Two first writes in two spellings race on the
        // unique folded index: the one that loses finds the winner's row on
        // its second pass and overwrites that.
        let (active_fp, active_key) = self.keys.active();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let stored: Option<String> = sqlx::query_scalar(&format!(
                "SELECT scope FROM secrets WHERE {MATCHES_SCOPE} AND key = $2"
            ))
            .bind(scope_key(scope))
            .bind(&secret.key)
            .fetch_optional(self.pool())
            .await
            .map_err(|e| SecretError::Backend(e.to_string()))?;
            let scope_text = stored.unwrap_or_else(|| scope_key(scope));
            let aad = row_aad(&scope_text, &secret.key);
            let data_key: [u8; 32] = random_bytes();
            let (ciphertext, value_nonce) = encrypt(&data_key, &secret.value, &aad)?;
            let (wrapped_key, key_nonce) = encrypt(active_key, &data_key, &aad)?;

            let written = sqlx::query(
                "INSERT INTO secrets
                     (scope, key, ciphertext, value_nonce, wrapped_key, key_nonce, key_id, wrapped_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, now())
                 ON CONFLICT (scope, key) DO UPDATE SET
                     ciphertext = EXCLUDED.ciphertext,
                     value_nonce = EXCLUDED.value_nonce,
                     wrapped_key = EXCLUDED.wrapped_key,
                     key_nonce = EXCLUDED.key_nonce,
                     key_id = EXCLUDED.key_id,
                     wrapped_at = EXCLUDED.wrapped_at",
            )
            .bind(&scope_text)
            .bind(&secret.key)
            .bind(ciphertext)
            .bind(value_nonce)
            .bind(wrapped_key)
            .bind(key_nonce)
            .bind(active_fp)
            .execute(self.pool())
            .await;
            match written {
                Ok(_) => return Ok(()),
                Err(sqlx::Error::Database(e))
                    if attempt == 1 && e.code().as_deref() == Some(UNIQUE_VIOLATION) =>
                {
                    continue
                }
                Err(e) => return Err(SecretError::Backend(e.to_string())),
            }
        }
    }

    /// One upsert that writes only over an empty value, sealed under the
    /// spelling of the Project a row already holds the key under (as
    /// [`put`](SecretProvider::put) does), so two callers at once store one
    /// value. An empty value is told by its length: AES-GCM seals an empty
    /// plaintext as its 16-byte tag alone.
    async fn put_if_absent(
        &self,
        scope: &SecretScope,
        secret: Secret,
    ) -> Result<bool, SecretError> {
        let (active_fp, active_key) = self.keys.active();
        let mut attempt = 0;
        loop {
            attempt += 1;
            let stored: Option<String> = sqlx::query_scalar(&format!(
                "SELECT scope FROM secrets WHERE {MATCHES_SCOPE} AND key = $2"
            ))
            .bind(scope_key(scope))
            .bind(&secret.key)
            .fetch_optional(self.pool())
            .await
            .map_err(|e| SecretError::Backend(e.to_string()))?;
            let scope_text = stored.unwrap_or_else(|| scope_key(scope));
            let aad = row_aad(&scope_text, &secret.key);
            let data_key: [u8; 32] = random_bytes();
            let (ciphertext, value_nonce) = encrypt(&data_key, &secret.value, &aad)?;
            let (wrapped_key, key_nonce) = encrypt(active_key, &data_key, &aad)?;
            let written = sqlx::query(&format!(
                "INSERT INTO secrets
                     (scope, key, ciphertext, value_nonce, wrapped_key, key_nonce, key_id, wrapped_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, now())
                 ON CONFLICT (scope, key) DO UPDATE SET
                     ciphertext = EXCLUDED.ciphertext,
                     value_nonce = EXCLUDED.value_nonce,
                     wrapped_key = EXCLUDED.wrapped_key,
                     key_nonce = EXCLUDED.key_nonce,
                     key_id = EXCLUDED.key_id,
                     wrapped_at = EXCLUDED.wrapped_at
                 WHERE octet_length(secrets.ciphertext) = {GCM_TAG_BYTES}"
            ))
            .bind(&scope_text)
            .bind(&secret.key)
            .bind(ciphertext)
            .bind(value_nonce)
            .bind(wrapped_key)
            .bind(key_nonce)
            .bind(active_fp)
            .execute(self.pool())
            .await;
            match written {
                Ok(done) => return Ok(done.rows_affected() == 1),
                // Another spelling's first write won the folded index after
                // the read: the second pass finds its row.
                Err(sqlx::Error::Database(e))
                    if attempt == 1 && e.code().as_deref() == Some(UNIQUE_VIOLATION) =>
                {
                    continue
                }
                Err(e) => return Err(SecretError::Backend(e.to_string())),
            }
        }
    }

    async fn list_scoped(&self, scope: &SecretScope) -> Result<Vec<String>, SecretError> {
        let rows = sqlx::query(&format!(
            "SELECT key FROM secrets WHERE {MATCHES_SCOPE} ORDER BY key"
        ))
        .bind(scope_key(scope))
        .fetch_all(self.pool())
        .await
        .map_err(|e| SecretError::Backend(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("key"))
            .collect())
    }

    async fn delete(&self, scope: &SecretScope, key: &str) -> Result<(), SecretError> {
        sqlx::query(&format!(
            "DELETE FROM secrets WHERE {MATCHES_SCOPE} AND key = $2"
        ))
        .bind(scope_key(scope))
        .bind(key)
        .execute(self.pool())
        .await
        .map_err(|e| SecretError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn scope_key_rows(&self, org: &str) -> Result<Vec<(String, String)>, SecretError> {
        // One query over the org's own scope and the three prefixes;
        // `starts_with` rather than LIKE, as org names may hold `%` and `_`.
        sqlx::query_as(
            "SELECT scope, key FROM secrets
             WHERE scope = $1 OR starts_with(scope, $2)
                OR starts_with(scope, $3) OR starts_with(scope, $4)",
        )
        .bind(format!("org:{org}"))
        .bind(format!("repo:{org}/"))
        .bind(format!("orgenv:{org}/"))
        .bind(format!("env:{org}/"))
        .fetch_all(self.pool())
        .await
        .map_err(|e| SecretError::Backend(e.to_string()))
    }
}

/// The version byte every [`Sealer`] seal from this adapter starts with.
const SEAL_VERSION: u8 = 1;

/// Domain separation for [`Sealer`] seals: prefixed to the caller's AAD, so a
/// sealed payload can never open as a `secrets` row (whose AAD is
/// `scope_text || 0x00 || key`, and no scope text starts with this) or vice
/// versa.
const SEAL_AAD_PREFIX: &[u8] = b"scarab-sealer/v1\0";

/// Fingerprints are 16 lowercase hex characters ([`fingerprint`]).
const FINGERPRINT_LEN: usize = 16;
/// AES-256-GCM nonce and tag widths.
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
/// A wrapped 32-byte data key: ciphertext plus tag.
const WRAPPED_KEY_LEN: usize = 32 + TAG_LEN;

fn seal_aad(aad: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(SEAL_AAD_PREFIX.len() + aad.len());
    out.extend_from_slice(SEAL_AAD_PREFIX);
    out.extend_from_slice(aad);
    out
}

/// ADR-0073 §5: the same envelope as a secret row — a fresh data key per
/// payload, wrapped by the ACTIVE master key, the wrapping key's fingerprint
/// carried with it so a rotation (`[new, old]`) still opens it. Layout:
///
/// `version(1) || fingerprint(16) || key_nonce(12) || wrapped_key(48) ||
/// value_nonce(12) || ciphertext`
///
/// Both seals bind `"scarab-sealer/v1\0" || aad`.
impl Sealer for PostgresSecrets {
    fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, SecretError> {
        KeySealer::new(self.keys.clone()).seal(plaintext, aad)
    }

    fn open(&self, sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>, SecretError> {
        KeySealer::new(self.keys.clone()).open(sealed, aad)
    }

    fn derive_key(&self, label: &str) -> [u8; 32] {
        KeySealer::new(self.keys.clone()).derive_key(label)
    }
}

/// The [`Sealer`] of [`PostgresSecrets`] over a master key set alone, with
/// no database: the same envelope and AAD, so either opens what the other
/// sealed under the same keys. The log pipeline seals its value ledger
/// with it.
#[derive(Clone)]
pub struct KeySealer {
    keys: MasterKeySet,
}

impl KeySealer {
    pub fn new(keys: MasterKeySet) -> Self {
        Self { keys }
    }

    /// The bytes every seal under the active key starts with: the version
    /// byte and the active key's fingerprint. A stored seal that does not
    /// start with them is under another key (or is not this adapter's).
    pub fn active_seal_prefix(&self) -> Vec<u8> {
        let mut out = vec![SEAL_VERSION];
        out.extend_from_slice(self.keys.active_fingerprint().as_bytes());
        out
    }

    /// A sealer under one fresh random key: what it seals opens only in
    /// this process.
    pub fn ephemeral() -> Self {
        Self::new(MasterKeySet::single(random_bytes()))
    }
}

impl Sealer for KeySealer {
    fn seal(&self, plaintext: &[u8], aad: &[u8]) -> Result<Vec<u8>, SecretError> {
        let (active_fp, active_key) = self.keys.active();
        let aad = seal_aad(aad);
        let data_key: [u8; 32] = random_bytes();
        let (ciphertext, value_nonce) = encrypt(&data_key, plaintext, &aad)?;
        let (wrapped_key, key_nonce) = encrypt(active_key, &data_key, &aad)?;
        debug_assert_eq!(active_fp.len(), FINGERPRINT_LEN);
        debug_assert_eq!(wrapped_key.len(), WRAPPED_KEY_LEN);
        let mut out = Vec::with_capacity(
            1 + FINGERPRINT_LEN + NONCE_LEN + WRAPPED_KEY_LEN + NONCE_LEN + ciphertext.len(),
        );
        out.push(SEAL_VERSION);
        out.extend_from_slice(active_fp.as_bytes());
        out.extend_from_slice(&key_nonce);
        out.extend_from_slice(&wrapped_key);
        out.extend_from_slice(&value_nonce);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    fn open(&self, sealed: &[u8], aad: &[u8]) -> Result<Vec<u8>, SecretError> {
        let corrupt = || SecretError::Backend("sealed payload is malformed".into());
        let (&version, rest) = sealed.split_first().ok_or_else(corrupt)?;
        if version != SEAL_VERSION {
            return Err(SecretError::Backend(format!(
                "sealed payload has unknown version {version}"
            )));
        }
        if rest.len() < FINGERPRINT_LEN + NONCE_LEN + WRAPPED_KEY_LEN + NONCE_LEN + TAG_LEN {
            return Err(corrupt());
        }
        let (fp, rest) = rest.split_at(FINGERPRINT_LEN);
        let (key_nonce, rest) = rest.split_at(NONCE_LEN);
        let (wrapped_key, rest) = rest.split_at(WRAPPED_KEY_LEN);
        let (value_nonce, ciphertext) = rest.split_at(NONCE_LEN);
        let fp = std::str::from_utf8(fp).map_err(|_| corrupt())?;
        let Some((_, master)) = self.keys.keys.iter().find(|(f, _)| f == fp) else {
            return Err(SecretError::Backend(format!(
                "sealed payload is sealed under master key {fp}, which is not configured — \
                 configured master keys: [{}]",
                self.keys.configured_list()
            )));
        };
        let aad = seal_aad(aad);
        let data_key = key32(decrypt(master, key_nonce, wrapped_key, &aad)?)?;
        decrypt(&data_key, value_nonce, ciphertext, &aad)
    }

    fn derive_key(&self, label: &str) -> [u8; 32] {
        use hmac::{Hmac, Mac};
        let (_, active_key) = self.keys.active();
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(active_key)
            .expect("HMAC accepts a key of any length");
        mac.update(label.as_bytes());
        mac.finalize().into_bytes().into()
    }
}

/// Encode a scope to its stored string. Distinct scopes never collide, so a
/// lookup at the wrong scope simply misses (access is scoped, ADR-0032).
///
/// `EnvironmentProject` keeps the `env:` prefix of the scope it renamed
/// (ADR-0071 §6): this string is the row's lookup key **and** its AEAD
/// associated data, so changing it would orphan every stored environment
/// secret (a miss) and fail the tag on any that were re-keyed (pinned by
/// `environment_project_scope_key_and_aad_are_byte_identical_to_the_old_environment_scope`).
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

/// The associated data binding a seal to its row: `scope_text || 0x00 || key`.
/// `scope_key` never contains NUL, so the encoding is unambiguous. The master
/// key's identity (`key_id`) deliberately does NOT go in the AAD: the key
/// itself authenticates the wrap (a wrong key fails the tag), so a stamped
/// fingerprint is routing metadata, not integrity.
fn row_aad(scope_text: &str, key: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(scope_text.len() + 1 + key.len());
    aad.extend_from_slice(scope_text.as_bytes());
    aad.push(0);
    aad.extend_from_slice(key.as_bytes());
    aad
}

/// Fix a decrypted data key's width. A wrong-length key is corruption.
fn key32(bytes: Vec<u8>) -> Result<[u8; 32], SecretError> {
    bytes
        .try_into()
        .map_err(|_| SecretError::Backend("corrupt data key".into()))
}

/// AES-256-GCM seal with associated data → (ciphertext, 96-bit nonce).
fn encrypt(
    key: &[u8; 32],
    plaintext: &[u8],
    aad: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), SecretError> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| SecretError::Backend(format!("cipher init: {e}")))?;
    let nonce_bytes: [u8; 12] = random_bytes();
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| SecretError::Backend("encryption failed".into()))?;
    Ok((ciphertext, nonce_bytes.to_vec()))
}

/// AES-256-GCM open. A wrong key, tampered ciphertext, or mismatched
/// associated data fails the auth tag. An empty `aad` opens the legacy
/// pre-AAD format (absent AAD is the same thing to AES-GCM).
fn decrypt(
    key: &[u8; 32],
    nonce: &[u8],
    ciphertext: &[u8],
    aad: &[u8],
) -> Result<Vec<u8>, SecretError> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| SecretError::Backend(format!("cipher init: {e}")))?;
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| SecretError::Backend("decryption failed".into()))
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    OsRng.fill_bytes(&mut buf);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AAD binds the seal: the same bytes open only under the AAD they were
    /// sealed with, and an empty AAD opens legacy (pre-AAD) ciphertext.
    #[test]
    fn aad_binds_and_empty_aad_is_legacy() {
        let key = [9u8; 32];
        let aad = row_aad("repo:acme/app", "TOKEN");

        let (ct, nonce) = encrypt(&key, b"v", &aad).unwrap();
        assert_eq!(decrypt(&key, &nonce, &ct, &aad).unwrap(), b"v");
        // A different row identity fails the tag.
        let other = row_aad("env:acme/app/production", "TOKEN");
        assert!(decrypt(&key, &nonce, &ct, &other).is_err());
        assert!(decrypt(&key, &nonce, &ct, b"").is_err());

        // Legacy rows were sealed with no AAD — the empty-AAD open is that path.
        let (legacy_ct, legacy_nonce) = encrypt(&key, b"old", b"").unwrap();
        assert_eq!(
            decrypt(&key, &legacy_nonce, &legacy_ct, b"").unwrap(),
            b"old"
        );
        assert!(decrypt(&key, &legacy_nonce, &legacy_ct, &aad).is_err());
    }

    /// ADR-0071 §6 renamed `SecretScope::Environment { org, repo, environment }`
    /// to `EnvironmentProject { org, project, environment }` **without moving
    /// a byte**: the stored scope string and the AAD a row was sealed under
    /// are exactly what the old variant produced, so every existing secret
    /// still resolves at, and only at, the same scope.
    #[test]
    fn environment_project_scope_key_and_aad_are_byte_identical_to_the_old_environment_scope() {
        let scope = SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
        };
        assert_eq!(scope_key(&scope), "env:acme/web/prod");
        assert_eq!(
            row_aad(&scope_key(&scope), "TOKEN"),
            b"env:acme/web/prod\0TOKEN".to_vec()
        );
        // A value sealed under the pre-rename encoding opens under the new one.
        let key = [7u8; 32];
        let (ct, nonce) = encrypt(&key, b"v", &row_aad("env:acme/web/prod", "TOKEN")).unwrap();
        assert_eq!(
            decrypt(&key, &nonce, &ct, &row_aad(&scope_key(&scope), "TOKEN")).unwrap(),
            b"v"
        );
    }

    fn sealer(keys: Vec<[u8; 32]>) -> PostgresSecrets {
        // A lazy pool never connects: sealing is pure computation.
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")
            .expect("lazy pool");
        PostgresSecrets::with_keys(pool, MasterKeySet::new(keys).unwrap())
    }

    /// ADR-0073 §5: a seal opens under its own AAD only, survives a rotation
    /// (`[new, old]`), and fails once its sealing key is gone.
    #[tokio::test]
    async fn a_seal_opens_only_under_its_aad_and_survives_rotation() {
        let old = sealer(vec![[1u8; 32]]);
        let sealed = old
            .seal(b"{\"value\":\"s3cr3t\"}", b"step-up-request:r1")
            .unwrap();
        assert_eq!(sealed[0], SEAL_VERSION);
        assert_eq!(
            &sealed[1..1 + FINGERPRINT_LEN],
            fingerprint(&[1u8; 32]).as_bytes()
        );
        assert!(
            !sealed.windows(6).any(|w| w == b"s3cr3t"),
            "no plaintext in the seal"
        );
        assert_eq!(
            old.open(&sealed, b"step-up-request:r1").unwrap(),
            b"{\"value\":\"s3cr3t\"}"
        );
        assert!(
            old.open(&sealed, b"step-up-request:r2").is_err(),
            "AAD binds"
        );
        assert!(old.open(&sealed, b"").is_err());

        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert!(old.open(&tampered, b"step-up-request:r1").is_err());
        assert!(old.open(&sealed[..20], b"step-up-request:r1").is_err());

        let rotated = sealer(vec![[2u8; 32], [1u8; 32]]);
        assert_eq!(
            rotated.open(&sealed, b"step-up-request:r1").unwrap(),
            b"{\"value\":\"s3cr3t\"}"
        );
        let dropped = sealer(vec![[2u8; 32]]);
        let err = dropped
            .open(&sealed, b"step-up-request:r1")
            .unwrap_err()
            .to_string();
        assert!(err.contains(&fingerprint(&[1u8; 32])), "{err}");
    }

    /// A seal can never be opened as a secret row's value, nor the reverse:
    /// the sealer's AAD is domain-separated from `row_aad`.
    #[test]
    fn seal_aad_is_domain_separated_from_secret_rows() {
        assert_ne!(seal_aad(b"repo:a\0K"), row_aad("repo:a", "K"));
        assert!(seal_aad(b"x").starts_with(SEAL_AAD_PREFIX));
    }

    #[tokio::test]
    async fn derived_keys_are_label_bound_and_follow_the_active_key() {
        let a = sealer(vec![[1u8; 32]]);
        let k = a.derive_key("scarab-step-up-digest/v1");
        assert_eq!(k, a.derive_key("scarab-step-up-digest/v1"), "deterministic");
        assert_ne!(k, a.derive_key("other"));
        assert_ne!(k, [1u8; 32], "never the key itself");
        assert_ne!(
            k,
            sealer(vec![[2u8; 32], [1u8; 32]]).derive_key("scarab-step-up-digest/v1"),
            "the ACTIVE key derives"
        );
    }

    /// The NUL separator keeps (scope, key) pairs from colliding.
    #[test]
    fn row_aad_is_unambiguous() {
        assert_ne!(row_aad("repo:a", "bK"), row_aad("repo:ab", "K"));
    }

    /// The fingerprint is deterministic, 16 lowercase hex chars, and derived
    /// from the bytes (different bytes ⇒ different fingerprint).
    #[test]
    fn fingerprint_is_derived_and_stable() {
        let a = fingerprint(&[1u8; 32]);
        assert_eq!(a.len(), 16);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(a, fingerprint(&[1u8; 32]));
        assert_ne!(a, fingerprint(&[2u8; 32]));
    }

    /// The active key listed again as a "decrypt-only" member is the same
    /// misconfiguration as any duplicate: rejected, naming the fingerprint
    /// (and only the fingerprint — never key material).
    #[test]
    fn master_key_set_rejects_duplicates_and_empty() {
        let err = MasterKeySet::new(vec![[1u8; 32], [2u8; 32], [1u8; 32]]).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&fingerprint(&[1u8; 32])), "{msg}");
        assert!(!msg.contains("AQEB"), "no key material in errors: {msg}");

        assert!(MasterKeySet::new(vec![]).is_err());

        let set = MasterKeySet::new(vec![[3u8; 32], [4u8; 32]]).unwrap();
        assert_eq!(set.active_fingerprint(), fingerprint(&[3u8; 32]));
        assert_eq!(
            set.fingerprints(),
            vec![fingerprint(&[3u8; 32]), fingerprint(&[4u8; 32])]
        );
    }
}
