//! Postgres adapter for the [`scarab_engine::Db`] port.
//!
//! Adapter crate: pairs the pure `scarab-engine` domain with the `sqlx` infra
//! crate (the domain core stays pure — ADR-0016). This module owns the durable
//! schema (see `migrations/`), the expand-contract migration harness, and the
//! Postgres implementation of the state tables + append-only event log +
//! transactional outbox (ADR-0003, 0013, 0022).
//!
//! Timestamps cross the boundary as `Timestamp(i64)` unix-millis and are stored
//! as `BIGINT`, so no date/time crate leaks toward the domain.
//!
//! Scope note: `claim_ready_steps` (SELECT … FOR UPDATE SKIP LOCKED) and the
//! outbox *dispatcher* land with the scheduler slice; this crate establishes the
//! schema and round-trips every table through the adapter.

use async_trait::async_trait;
use serde_json::Value;
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};

use scarab_engine::lease::{LeaderTerm, Lease};
use scarab_engine::ports::MintLaunch;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, AttemptStamp, ConcurrencyPolicy, DbError, EventKind,
    EventPayload, FailureKind, LogChunkMeta, OutboxId, OutboxMessage, ReplacedWhile, RunId,
    RunService, RunStartKey, RunStatus, RunSummary, ServiceStatus, StepId, StepRun, StepSpec,
    StepStatus, Timestamp,
};
use scarab_forge::RegistryError;
use scarab_plugin::PluginStoreError;
use scarab_project::ProjectError;

/// The `ORDER BY` terms that sort `attempts l` by number, latest first. An
/// id `a<n>` with 1 to 18 digits sorts by `n` (`a10` after `a2`); any other
/// id sorts oldest, so no id fails a query. Ties go by the id's bytes. The
/// in-memory store's `attempt_order_key` applies the same rule. A macro, so
/// a `const` query can `concat!` it.
macro_rules! attempts_latest_first {
    () => {
        "CASE WHEN l.attempt_id ~ '^a[0-9]{1,18}$'
              THEN CAST(substring(l.attempt_id FROM 2) AS BIGINT) ELSE -1 END DESC,
         l.attempt_id COLLATE \"C\" DESC"
    };
}

/// The start's apply of the Helm chart's Environments and Policies
/// (ADR-0101), the plan `config check` prints, and `ChartItemStore`.
mod chart_apply;
/// Which items the Helm chart owns, read by every store that writes them.
mod chart_items;
/// The stores of cloud identities (ADR-0090) and of the step credential
/// exchanges made with them.
mod cloud_identities;
/// The `Db` port over the pool: one module per sub-trait of `Db`.
mod db;
mod delivery;
/// `EnvironmentGovernanceStore` (ADR-0071 §2, §3, §8): baseline, eligibility,
/// overlays and grants, and the one-snapshot read admission makes.
mod environment_governance;
/// The logs read by `seq`: `OrgSecurityEventLog` (ADR-0073 §7) with the append
/// every store makes in the transaction of what it changes, and up to which
/// row a log can be read without missing one that commits later.
pub mod event_log;
/// The forge registry's stores: connections, GitHub Apps, Diagnoses.
mod forge;
/// The `scarab_identity` ports: sessions, role bindings, Principals, API
/// tokens, the OAuth server's records, step-up, and each org's leak check
/// limits and Fork Run approval setting. Also what a Plugin acts for a person
/// with: its frame sessions and its handles for delegated calls.
mod identity;
/// `LibraryStore` (ADR-0076): installed libraries, their versions, yanks
/// and the sources each org trusts with forge credentials.
mod libraries;
/// `OrgEnvironmentStore` (ADR-0071): the org-level Environment.
mod org_environments;
/// `PluginStore` (ADR-0072): PluginInstallations, the kill switch, their
/// PluginConnections and the broker journal.
mod plugins;
/// `PolicyStore` (ADR-0075): Policies, their versions, and PolicyDecisions.
mod policies;
/// What repositories set differently from their org, and who changed a secret or
/// a cloud identity last.
mod schedules;
pub use chart_apply::{ChartApplied, ChartApply, ChartApplyError};
pub use db::{file_deletions, run_expiry, sql};
// The stores append through this name.
use event_log::security_events;
pub use forge::repository_settings::{
    Change, ChangeOf, RepositorySettings, Stamped, StoredRepository, Unscoped,
};
pub use identity::access::review::{
    AccessGrant, AccessReview, AccessReviewOf, OwnerCandidate, ReviewedPerson,
};
pub use identity::access::{
    AccessChange, AccessEnded, AccessHeld, AccessRemoval, NamedIn, OrgAccessEnded, Place,
    RemovedPerson,
};
pub use identity::everyone::{EndEveryonesAccess, EveryonesAccessEnded};
pub use identity::step_up::{step_up_request_lock_key, ApproverList, BindingRow};

/// The embedded, ordered set of forward-only migrations. `MIGRATOR.run(pool)`
/// applies all pending ones (tracked in `_sqlx_migrations`); tests can also walk
/// `MIGRATOR.iter()` to apply schema versions one at a time.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// The indexes a `-- no-transaction` migration builds `CONCURRENTLY`, with
/// the statement that builds each. A build that fails or is killed leaves
/// an invalid index of that name behind; the migration's `IF NOT EXISTS`
/// passes over it when it runs again, and the planner never uses it, so
/// [`PostgresDb::migrate`] builds each invalid or missing one again.
const CONCURRENT_INDEXES: &[(&str, &str)] = &[
    (
        "attempts_started_at_idx",
        "CREATE INDEX CONCURRENTLY attempts_started_at_idx ON attempts (started_at)",
    ),
    (
        "webhook_deliveries_at_idx",
        "CREATE INDEX CONCURRENTLY webhook_deliveries_at_idx ON webhook_deliveries (at)",
    ),
    (
        "step_runs_pending_gate_idx",
        "CREATE INDEX CONCURRENTLY step_runs_pending_gate_idx ON step_runs (run_id, step_id) \
         WHERE status = 'pending' AND gate_kind = 'manual'",
    ),
    (
        "events_gate_failed_idx",
        "CREATE INDEX CONCURRENTLY events_gate_failed_idx ON events (at) \
         WHERE payload ? 'GateResolved' AND payload->'GateResolved'->>'passed' = 'false'",
    ),
    (
        "runs_tenant_project_key_idx",
        "CREATE INDEX CONCURRENTLY runs_tenant_project_key_idx \
         ON runs (tenant_org, lower(tenant_project COLLATE \"C\"), created_at)",
    ),
    (
        "runs_replace_waiting_idx",
        "CREATE INDEX CONCURRENTLY runs_replace_waiting_idx ON runs (concurrency_group, created_at) \
         WHERE concurrency_policy = 'replace-waiting'",
    ),
    (
        "plugin_broker_journal_connection_idx",
        "CREATE INDEX CONCURRENTLY plugin_broker_journal_connection_idx \
         ON plugin_broker_journal (installation_id, slot, connection, id DESC)",
    ),
    (
        "depot_drain_records_error_idx",
        "CREATE INDEX CONCURRENTLY depot_drain_records_error_idx \
         ON depot_drain_records (posted_at) WHERE (record->>'error') IS NOT NULL",
    ),
    (
        "depot_drain_records_success_idx",
        "CREATE INDEX CONCURRENTLY depot_drain_records_success_idx \
         ON depot_drain_records (posted_at) WHERE (record->>'error') IS NULL",
    ),
    (
        "depot_drain_records_run_idx",
        "CREATE INDEX CONCURRENTLY depot_drain_records_run_idx ON depot_drain_records (run)",
    ),
    (
        "outbox_pending_kind_idx",
        "CREATE INDEX CONCURRENTLY outbox_pending_kind_idx ON outbox (kind, id) \
         WHERE dispatched_at IS NULL AND dead_lettered_at IS NULL",
    ),
    (
        "runs_origin_sha_idx",
        "CREATE INDEX CONCURRENTLY runs_origin_sha_idx ON runs (origin_sha) \
         WHERE origin_sha IS NOT NULL",
    ),
    (
        "runs_start_key_idx",
        "CREATE UNIQUE INDEX CONCURRENTLY runs_start_key_idx ON runs (start_key) \
         WHERE start_key IS NOT NULL",
    ),
    (
        "outbox_refusal_sha_idx",
        "CREATE INDEX CONCURRENTLY outbox_refusal_sha_idx ON outbox ((payload->>'sha')) \
         WHERE kind = 'refusal_status'",
    ),
    (
        "runs_active_idx",
        "CREATE INDEX CONCURRENTLY runs_active_idx ON runs (created_at) \
         WHERE status NOT IN ('succeeded', 'failed', 'cancelled', 'dead_lettered')",
    ),
    (
        "runs_finished_idx",
        "CREATE INDEX CONCURRENTLY runs_finished_idx ON runs (updated_at) INCLUDE (status) \
         WHERE status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered')",
    ),
    (
        "events_gate_approved_idx",
        "CREATE INDEX CONCURRENTLY events_gate_approved_idx ON events (run_id) \
         WHERE payload ? 'GateApproved'",
    ),
    (
        "runs_pipeline_recent_idx",
        "CREATE INDEX CONCURRENTLY runs_pipeline_recent_idx \
         ON runs (tenant_org, lower(tenant_project COLLATE \"C\"), pipeline, created_at DESC, id DESC) \
         WHERE length(pipeline) <= 200",
    ),
    (
        "runs_started_by_hand_idx",
        "CREATE INDEX CONCURRENTLY runs_started_by_hand_idx \
         ON runs (tenant_org, lower(tenant_project COLLATE \"C\"), origin_actor, created_at DESC, id DESC) \
         WHERE origin_trigger_kind = 'manual'",
    ),
    (
        "org_security_events_last_change_idx",
        "CREATE INDEX CONCURRENTLY org_security_events_last_change_idx \
         ON org_security_events (org, lower(target COLLATE \"C\"), seq DESC) \
         WHERE kind = 'op.completed' AND octet_length(target) <= 2000 \
           AND op IN ('secret.put', 'cloud_identity.update', 'environment.delete')",
    ),
];

/// The session advisory lock (`hashtextextended(key, 0)`) [`PostgresDb::migrate`]
/// holds: two replicas starting at once neither run the migrations nor
/// rebuild an index together, and none drops an index another is building.
/// Taken by [`take_migrate_lock`] only.
const MIGRATE_LOCK: &str = "scarab:migrate";

/// How long a replica waits between two tries of [`MIGRATE_LOCK`].
const MIGRATE_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// A Postgres-backed [`Db`](scarab_engine::Db). Always connected: Postgres is mandatory for
/// every serving role (ADR-0048) — the unconnected/API-only construction was
/// deleted, not guarded.
pub struct PostgresDb {
    pool: PgPool,
    /// The bound on every leader-fenced transaction (git-bug aaf4e3e):
    /// [`LEADER_TX_BOUND_MS`](scarab_engine::LEADER_TX_BOUND_MS) unless a
    /// test shortens it. See [`PostgresDb::begin_fenced`].
    leader_tx_bound: std::time::Duration,
    /// How long a removal or a restore waits for a sign-in or a mint that
    /// holds the person.
    person_lock_wait: std::time::Duration,
}

/// How long a lease takeover waits for the holder's in-flight fenced
/// transaction before it reports the holder and leaves the takeover to the
/// caller's next tick. Only a takeover of an EXPIRED lease waits at all; a
/// follower that finds the lease live never does (git-bug aaf4e3e).
const TAKEOVER_WAIT: &str = "1s";

/// The tables migrations 0126, 0127, 0129 and 0130 move rows to.
const SET_ASIDE_TABLES: [&str; 4] = [
    "environment_project_case_duplicates",
    "secret_project_case_duplicates",
    "rbac_binding_case_duplicates",
    "library_trust_case_duplicates",
];

impl PostgresDb {
    /// Construct from an existing connection pool.
    pub fn with_pool(pool: PgPool) -> Self {
        Self {
            pool,
            leader_tx_bound: std::time::Duration::from_millis(scarab_engine::LEADER_TX_BOUND_MS),
            person_lock_wait: std::time::Duration::from_secs(5),
        }
    }

    /// Override how long a removal waits for the person's row (tests that hold
    /// it on purpose).
    pub fn with_person_lock_wait(mut self, wait: std::time::Duration) -> Self {
        self.person_lock_wait = wait;
        self
    }

    /// The connection pool, for tests that seed rows the ports never write
    /// (a Principal with a chosen id, say).
    pub fn pool_for_tests(&self) -> &PgPool {
        &self.pool
    }

    /// Override the leader-fenced transaction bound (tests that stall one on
    /// purpose).
    pub fn with_leader_tx_bound(mut self, bound: std::time::Duration) -> Self {
        self.leader_tx_bound = bound;
        self
    }

    /// Begin a leader-fenced transaction (git-bug aaf4e3e): bound it, then
    /// check that `leader` still holds its lease term and hold the lease row
    /// `FOR SHARE` until the transaction ends. A takeover updates that row,
    /// so it waits for this transaction: whatever the caller writes in it is
    /// refused here ([`DbError::NotLeader`]) or committed before the
    /// takeover. A share lock waiting behind a takeover in progress sees the
    /// new owner when it is granted, and is refused.
    ///
    /// The bound (`lock_timeout`, `statement_timeout` and
    /// `idle_in_transaction_session_timeout`, all `leader_tx_bound`, local
    /// to the transaction) is what keeps the lease row from outliving its
    /// holder: a holder stopped mid-transaction has it rolled back by
    /// Postgres — a statement waiting on a lock is cancelled, an idle one
    /// has its session ended — so a peer takes the lease over within TTL +
    /// bound and the stopped holder's writes never land. A live holder that
    /// hits the bound gets [`DbError::FenceTimeout`] (see [`db_err`]).
    async fn begin_fenced(
        &self,
        leader: &LeaderTerm,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let bound = format!("{}ms", self.leader_tx_bound.as_millis().max(1));
        sqlx::query(
            "SELECT set_config('lock_timeout', $1, true),
                    set_config('statement_timeout', $1, true),
                    set_config('idle_in_transaction_session_timeout', $1, true)",
        )
        .bind(&bound)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let held = sqlx::query(
            "SELECT 1 FROM leases WHERE resource = $1 AND owner = $2 AND term = $3 FOR SHARE",
        )
        .bind(leader.resource())
        .bind(leader.owner())
        .bind(leader.term())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        match held {
            Some(_) => Ok(tx),
            None => Err(DbError::NotLeader),
        }
    }

    /// A transaction bounded like [`begin_fenced`](Self::begin_fenced),
    /// without its lease check: `scarab_append_log_row` holds the lease row
    /// `FOR SHARE` itself.
    async fn begin_bounded(&self) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let bound = format!("{}ms", self.leader_tx_bound.as_millis().max(1));
        sqlx::query(
            "SELECT set_config('lock_timeout', $1, true),
                    set_config('statement_timeout', $1, true),
                    set_config('idle_in_transaction_session_timeout', $1, true)",
        )
        .bind(&bound)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        Ok(tx)
    }

    /// A transaction fenced on `writer`'s lease for `stream` (the resource
    /// derived from the stream id), holding its `log_streams` row `FOR
    /// UPDATE`: read first, and created from the stored rows only when
    /// missing, unless the log of its unit was pruned. Refused when the stream is
    /// not `open`.
    async fn begin_stream_fenced(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        let mut tx = match self.begin_fenced(&writer.fence(stream)).await {
            Ok(tx) => tx,
            Err(DbError::NotLeader) => return Err(LogAppendError::NotWriter),
            Err(e) => return Err(e.into()),
        };
        let lock = "SELECT state FROM log_streams
                    WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 FOR UPDATE";
        let mut state: Option<String> = sqlx::query(lock)
            .bind(&stream.run.0)
            .bind(&stream.step.0)
            .bind(&stream.attempt.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
            .map(|r| r.get("state"));
        if state.is_none() {
            let unit = stream.unit();
            let pruned: bool = sqlx::query_scalar("SELECT scarab_log_unit_pruned($1, $2, $3)")
                .bind(&unit.run.0)
                .bind(&unit.step.0)
                .bind(&unit.attempt.0)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err)?;
            if pruned {
                let _ = tx.rollback().await;
                return Err(LogAppendError::Closed);
            }
            sqlx::query(
                "INSERT INTO log_streams (run_id, step_id, attempt_id, next_seq, byte_len, updated_at)
                 SELECT $1, $2, $3, COALESCE(max(c.seq) + 1, 0),
                        COALESCE(max(c.byte_offset + c.len), 0), $4
                 FROM log_chunks c
                 WHERE c.run_id = $1 AND c.step_id = $2 AND c.attempt_id = $3
                 ON CONFLICT (run_id, step_id, attempt_id) DO NOTHING",
            )
            .bind(&stream.run.0)
            .bind(&stream.step.0)
            .bind(&stream.attempt.0)
            .bind(now.0)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            state = Some(
                sqlx::query(lock)
                    .bind(&stream.run.0)
                    .bind(&stream.step.0)
                    .bind(&stream.attempt.0)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?
                    .get("state"),
            );
        }
        if state.as_deref() != Some("open") {
            let _ = tx.rollback().await;
            return Err(LogAppendError::Closed);
        }
        Ok(tx)
    }

    /// [`begin_fenced`](Self::begin_fenced) with a leader, a plain
    /// transaction without one.
    async fn begin_maybe_fenced(
        &self,
        leader: Option<&LeaderTerm>,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, DbError> {
        match leader {
            Some(leader) => self.begin_fenced(leader).await,
            None => self.pool().begin().await.map_err(db_err),
        }
    }

    /// Connect a pool to `url`, each connection with
    /// [`IDLE_TRANSACTION_LIMIT`].
    pub async fn connect(url: &str) -> Result<Self, DbError> {
        let pool = PgPoolOptions::new()
            // A statement and not a startup option: some connection poolers
            // refuse an option they do not know.
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query(IDLE_TRANSACTION_LIMIT)
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(url)
            .await
            .map_err(db_err)?;
        Ok(Self::with_pool(pool))
    }

    /// Apply all pending migrations (the production expand-contract path),
    /// then build again any index of [`CONCURRENT_INDEXES`] an earlier
    /// build left invalid or never made, and drop the outbox index 0169's
    /// replaces. On one connection, under [`MIGRATE_LOCK`], with no
    /// `statement_timeout`. Then warns of the rows [`Self::set_aside_rows`]
    /// counts, at every start.
    pub async fn migrate(&self) -> Result<(), DbError> {
        self.apply_migrations().await?;
        match self.set_aside_rows().await {
            Ok(tables) => {
                for (table, rows) in tables {
                    tracing::warn!(
                        table,
                        rows,
                        "a migration set rows aside because they named one Project or \
                         library source in two spellings; they apply to nothing. Read them \
                         in this table, and delete them once checked; the rollback script \
                         puts them back"
                    );
                }
            }
            Err(e) => tracing::warn!(error = %e, "counting set-aside rows failed"),
        }
        Ok(())
    }

    /// Rows waiting in each table a migration moved rows to when one
    /// name matched ignoring case (0126 overlays and privilege grants, 0127
    /// secrets, 0129 role bindings, 0130 library trust): only
    /// tables that exist and hold rows, in that order.
    pub async fn set_aside_rows(&self) -> Result<Vec<(&'static str, i64)>, DbError> {
        let mut out = Vec::new();
        for table in SET_ASIDE_TABLES {
            let exists: bool = sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
                .bind(table)
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?;
            if !exists {
                continue;
            }
            // `table` is one of `SET_ASIDE_TABLES`, never input.
            let rows: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
                .fetch_one(self.pool())
                .await
                .map_err(db_err)?;
            if rows > 0 {
                out.push((table, rows));
            }
        }
        Ok(out)
    }

    async fn apply_migrations(&self) -> Result<(), DbError> {
        let mut conn = self.pool().acquire().await.map_err(db_err)?;
        take_migrate_lock(&mut conn).await?;
        let result = async {
            // A database or role may set a limit that a build of an index on
            // a large table passes at every start, and no server would start.
            sqlx::raw_sql("SET statement_timeout = 0")
                .execute(&mut *conn)
                .await
                .map_err(db_err)?;
            MIGRATOR
                .run(&mut *conn)
                .await
                .map_err(|e| DbError::Other(e.to_string()))?;
            build_missing_indexes(&mut conn).await?;
            if let Err(e) = drop_replaced_outbox_index(&mut conn).await {
                tracing::warn!(
                    error = %e,
                    "dropping idx_outbox_pending failed; it costs writes only, and the next \
                     start tries again"
                );
            }
            Ok::<(), DbError>(())
        }
        .await;
        let reset = sqlx::raw_sql("RESET statement_timeout; RESET lock_timeout")
            .execute(&mut *conn)
            .await;
        let unlocked = sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1, 0))")
            .bind(MIGRATE_LOCK)
            .execute(&mut *conn)
            .await;
        if result.is_err() || reset.is_err() || unlocked.is_err() {
            // It may still hold a lock (the migrator's own is not let go
            // when a migration fails) or have no `statement_timeout`: closed,
            // not handed back to the pool.
            conn.close_on_drop();
        }
        result
    }

    fn pool(&self) -> &PgPool {
        &self.pool
    }

    // --- read helpers ------------------------------------------------------

    /// Current status of a step, if it exists.
    pub async fn step_status(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<StepStatus>, DbError> {
        let row = sqlx::query("SELECT status FROM step_runs WHERE run_id = $1 AND step_id = $2")
            .bind(&run.0)
            .bind(&step.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        row.map(|r| step_status_from_str(r.get::<String, _>("status")))
            .transpose()
    }

    /// All attempts of a step, in mint order.
    ///
    /// Ordered by the numeric `a{n}` id suffix ALONE (`a1`,`a2`,…; minted
    /// monotonic under the step — see the scheduler), so `.last()` is the
    /// frontier that anchors `?attempt=` reads and the settle-path frontier
    /// guard. Never by `started_at` (git-bug 90d767d): it is not unique (the
    /// test `FakeClock` ties, same-millisecond real minting), it can run
    /// BACKWARDS across a leader failover (a retried `a2` stamped before
    /// `a1`), and a gate-wait Attempt is minted with a frozen, earlier start by
    /// design. It must be numeric, not lexical: lexical order puts `a10` before
    /// `a2`. The in-memory `Db` (scarab-testkit) mirrors this exact order.
    pub async fn attempts(&self, run: &RunId, step: &StepId) -> Result<Vec<Attempt>, DbError> {
        attempts_on(self.pool(), run, step).await
    }

    /// Kinds of the pending outbox rows (neither dispatched nor
    /// dead-lettered) of a run.
    pub async fn pending_outbox_kinds(&self, run: &RunId) -> Result<Vec<String>, DbError> {
        let rows = sqlx::query(
            "SELECT kind FROM outbox
             WHERE run_id = $1 AND dispatched_at IS NULL AND dead_lettered_at IS NULL
             ORDER BY id",
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("kind"))
            .collect())
    }
}

/// A [`Lease`] from a `leases` row (owner, expires_at, term).
fn lease_of(r: &sqlx::postgres::PgRow) -> Lease {
    Lease {
        owner: r.get::<String, _>("owner"),
        expires_at: Timestamp(r.get::<i64, _>("expires_at")),
        term: r.get::<i64, _>("term"),
    }
}

/// The SQL form of [`scarab_forge::project_name_key`] over `column`: the
/// name with ASCII folded. Under the `"C"` collation `lower` folds ASCII
/// only, so it agrees with the Rust key on every name; the expression
/// indexes of migration 0126 are built on exactly this text.
pub(crate) fn project_key_sql(column: &str) -> String {
    format!("lower({column} COLLATE \"C\")")
}

fn reg_err(e: sqlx::Error) -> RegistryError {
    RegistryError::Store(e.to_string())
}

/// "Intentionally unset" markers for the advisory coverage matrix (ADR-0037 D).
/// The repo-default column is stored as `environment = ''` (see migration 0037).
#[async_trait]
impl scarab_project::SecretCoverageStore for PostgresDb {
    async fn silence(
        &self,
        org: &str,
        project: &str,
        column: scarab_project::CoverageColumn<'_>,
        key: &str,
    ) -> Result<bool, ProjectError> {
        let changed = sqlx::query(
            "INSERT INTO secret_unset_markers (org, project, environment, key)
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
        )
        .bind(org)
        .bind(project)
        .bind(column.unwrap_or(""))
        .bind(key)
        .execute(self.pool())
        .await
        .map_err(|e| ProjectError::Store(e.to_string()))?
        .rows_affected();
        Ok(changed > 0)
    }

    async fn unsilence(
        &self,
        org: &str,
        project: &str,
        column: scarab_project::CoverageColumn<'_>,
        key: &str,
    ) -> Result<bool, ProjectError> {
        // Every spelling of the Project's name, as `silenced` reads them
        // (pre-release review 0.14.0 A2).
        let changed = sqlx::query(
            "DELETE FROM secret_unset_markers
             WHERE org = $1 AND lower(project COLLATE \"C\") = lower($2 COLLATE \"C\")
               AND environment = $3 AND key = $4",
        )
        .bind(org)
        .bind(project)
        .bind(column.unwrap_or(""))
        .bind(key)
        .execute(self.pool())
        .await
        .map_err(|e| ProjectError::Store(e.to_string()))?
        .rows_affected();
        Ok(changed > 0)
    }

    /// A marker kept under another spelling of the Project's name counts,
    /// as a secret value under one does since 0127 (pre-release review
    /// 0.14.0 A2); a marker kept under two spellings is read once.
    async fn silenced(
        &self,
        org: &str,
        project: &str,
    ) -> Result<Vec<(Option<String>, String)>, ProjectError> {
        let rows = sqlx::query(
            "SELECT DISTINCT environment, key FROM secret_unset_markers
             WHERE org = $1 AND lower(project COLLATE \"C\") = lower($2 COLLATE \"C\")
             ORDER BY environment, key",
        )
        .bind(org)
        .bind(project)
        .fetch_all(self.pool())
        .await
        .map_err(|e| ProjectError::Store(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let env = r.get::<String, _>("environment");
                let column = (!env.is_empty()).then_some(env);
                (column, r.get::<String, _>("key"))
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Codecs: domain enums <-> the small, stable strings stored in TEXT columns.
// Kept explicit (rather than leaning on serde) so the on-disk vocabulary is
// visible and independent of Rust identifier spelling.
// ---------------------------------------------------------------------------

/// The first row of a Run whose creation has begun (`creating = TRUE`):
/// [`RunCreationStore::begin_run_creation`], and the `run.create` decision's transaction
/// (git-bug bbc433e).
///
/// With `start`, the row holds that Idempotency key from this write on, and
/// a key another Run holds is an answer, not a unique violation, which would
/// abort the caller's transaction. A key held by a Run that ended before its
/// creation finished is taken from it first ([`release_ended_start_key`]).
/// After any answer but `Written` no row is written.
///
/// [`RunCreationStore::begin_run_creation`]: scarab_engine::stores::RunCreationStore::begin_run_creation
pub(crate) async fn insert_creating_run(
    conn: &mut sqlx::PgConnection,
    run_id: &str,
    ir_version: u32,
    event_schema_version: u32,
    start: Option<&RunStartKey>,
    at: i64,
) -> Result<RunRowInsert, sqlx::Error> {
    let row = (run_id, ir_version, event_schema_version, at);
    let inserted = try_insert_creating_run(&mut *conn, row, start).await?;
    if let (RunRowInsert::KeyHeld, Some(held)) = (inserted, start) {
        if release_ended_start_key(&mut *conn, &held.key).await? {
            return try_insert_creating_run(conn, row, start).await;
        }
    }
    Ok(inserted)
}

/// Take the Idempotency key `key` from a Run that ended before its creation
/// finished, of which nothing ran. `cas_run_status` does this as it ends the
/// Run; a server from before 0173 does not. One compare-and-set: a Run still
/// being created, or created, keeps its key. Whether it was taken.
pub(crate) async fn release_ended_start_key<'e, E>(
    executor: E,
    key: &str,
) -> Result<bool, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    let released = sqlx::query(
        "UPDATE runs SET start_key = NULL, start_request = NULL
         WHERE start_key = $1 AND creating AND status <> 'pending'",
    )
    .bind(key)
    .execute(executor)
    .await?;
    Ok(released.rows_affected() > 0)
}

/// One try of [`insert_creating_run`], of the row `(id, ir_version,
/// event_schema_version, at)`.
async fn try_insert_creating_run(
    conn: &mut sqlx::PgConnection,
    (run_id, ir_version, event_schema_version, at): (&str, u32, u32, i64),
    start: Option<&RunStartKey>,
) -> Result<RunRowInsert, sqlx::Error> {
    // Only a keyed row names the index: without it Postgres refuses the
    // statement, and a Run with no key starts as before.
    let sql = format!(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at,
                           status_claimed_at, creating, start_key, start_request)
         VALUES ($1, $2, $3, $4, $5, $5, $5, TRUE, $6, $7){}",
        if start.is_some() {
            " ON CONFLICT (start_key) WHERE start_key IS NOT NULL DO NOTHING"
        } else {
            ""
        }
    );
    let inserted = sqlx::query(&sql)
        .bind(run_id)
        .bind(run_status_str(RunStatus::Pending))
        .bind(ir_version as i32)
        .bind(event_schema_version as i32)
        .bind(at)
        .bind(start.map(|s| s.key.as_str()))
        .bind(start.map(|s| s.request.as_str()))
        .execute(conn)
        .await;
    match inserted {
        Ok(done) if done.rows_affected() == 0 => Ok(RunRowInsert::KeyHeld),
        Ok(_) => Ok(RunRowInsert::Written),
        Err(sqlx::Error::Database(e))
            if start.is_some() && e.code().as_deref() == Some(NO_CONFLICT_INDEX) =>
        {
            Ok(RunRowInsert::KeysUnenforced)
        }
        Err(e) => Err(e),
    }
}

/// What [`insert_creating_run`] did.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunRowInsert {
    Written,
    /// Another Run holds the key.
    KeyHeld,
    /// `runs_start_key_idx` is missing or invalid. A transaction around the
    /// insert is aborted.
    KeysUnenforced,
}

fn run_status_str(s: RunStatus) -> &'static str {
    match s {
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::Suspended => "suspended",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::DeadLettered => "dead_lettered",
    }
}

/// Whether the Run `r` is in a [`TenantScope`](scarab_engine::TenantScope)
/// bound as `$1`..`$4` ([`TenantScope::as_arrays`]): every tenant, one of
/// its whole orgs, or one of its repositories. An untenanted Run is in it
/// only when it holds every tenant. The Run's project is compared with
/// ASCII case folded, as the scope's names are (pre-release review 0.14.0
/// A2, B-5).
///
/// [`TenantScope::as_arrays`]: scarab_engine::TenantScope::as_arrays
const TENANT_SCOPE_CONDITION: &str = "($1::boolean
      OR r.tenant_org = ANY($2::text[])
      OR (r.tenant_org, lower(r.tenant_project COLLATE \"C\")) IN
         (SELECT o, p FROM unnest($3::text[], $4::text[]) AS t(o, p)))";

/// SQL predicate over a `step_runs` row aliased `s`: the step is an allowed
/// failure, as [`StepRun::is_allowed_failure`] reads it (`failed`, and it
/// counts toward a Check lane or its latest attempt carries the mark).
const STEP_IS_ALLOWED_FAILURE: &str = concat!(
    "(s.status = 'failed' AND (s.check_lane IS NOT NULL OR COALESCE((
    SELECT l.allowed_failure FROM attempts l
    WHERE l.run_id = s.run_id AND l.step_id = s.step_id
    ORDER BY ",
    attempts_latest_first!(),
    "
    LIMIT 1), false)))"
);

/// SQL sort key over a `step_runs` row aliased `s`: where the step's latest
/// failure sits in the journal, so failed steps order by `seq` and two steps
/// that failed in the same millisecond keep their order, as the engine's
/// `gate_stop_of` and the in-memory store order them. A step with no such
/// event sorts last.
const STEP_FAILED_AT_SEQ: &str = "(SELECT t.seq FROM events t
    WHERE t.run_id = s.run_id
      AND t.payload->'StepTransitioned'->>'step' = s.step_id
      AND t.payload->'StepTransitioned'->>'to' = 'Failed'
    ORDER BY t.seq DESC LIMIT 1) NULLS LAST, s.updated_at, s.step_id";

/// Map a `runs` row (as selected by the two `list_runs*` queries) into a
/// [`RunSummary`], including the tenancy and origin projections. Shared so the
/// column set stays in lock-step between the global and per-tenant lists.
/// The runs list query over `page`, a `SELECT * FROM runs ... LIMIT` that
/// picks the page: each row of it with what the list shows beside the run's
/// own columns, read in the same statement for the page's rows only.
///
/// - `replaced_by_run`: for a `cancelled` run the newer Run that cancelled
///   it ([`AdmissionStore::set_run_superseded_by`]); null for any other run. Not the Run
///   a redelivery created in its place (`replaced_by`, ADR-0083 §4).
/// - `replaced_while`: beside `replaced_by_run`, where a Run of a
///   `replace-waiting` group was stopped (ADR-0092 §5); null otherwise.
/// - `failed_step`, `failed_steps`: for a `failed` or `dead_lettered` run,
///   its `failed` steps that are not allowed failures, the first by the
///   time its row last changed (its move to `failed`), then by id.
/// - `allowed_failures`: for any run, how many of its steps are allowed
///   failures.
/// - `failed_gates`: for a `failed` run, its failed steps that are not
///   allowed failures, in the order `failed_step` uses, each with its gate
///   verdict: a gate step's latest `GateResolved` (the last one for the step,
///   found by walking `(run_id, seq)` backwards and stopping at the step's
///   latest `AttemptStarted`, which opens the wait the verdict closes), kept when it failed and closed the step's latest attempt, and
///   whether a `GateExpired` was journalled with it (looked up only for a
///   verdict that names nobody). A plain step is read from `step_runs` only.
///   [`run_summary_from_row`] decides the gate stop from it.
/// - `environment_approval_gates`: for a `suspended` run an Environment
///   governs, the `manual` gates of its stored IR not marked `false` and not
///   Fork Run approval gates (an `origin` link of that kind, ADR-0086 §9), as
///   `StepSpec::counts_as_environment_approval_gate` counts them.
///
/// [`AdmissionStore::set_run_superseded_by`]: scarab_engine::stores::AdmissionStore::set_run_superseded_by
fn run_summaries_sql(page: &str) -> String {
    let fork = scarab_pipeline::FORK_RUN_APPROVAL_GATE_KIND;
    let allowed = STEP_IS_ALLOWED_FAILURE;
    let failed_order = STEP_FAILED_AT_SEQ;
    format!(
        "WITH page AS ({page})
         SELECT r.id, r.status, r.created_at, r.updated_at, r.tenant_org, r.tenant_project,
                r.run_number, r.origin_trigger_kind, r.origin_actor, r.origin_ref, r.origin_sha,
                r.origin_pr_number, r.origin_pr_base, r.origin_pr_head, r.pipeline,
                r.trigger_title,
                r.deploy_environment, r.is_deploy_run,
                CASE WHEN r.status = 'cancelled' THEN r.superseded_by END AS replaced_by_run,
                CASE WHEN r.status = 'cancelled' AND r.superseded_by IS NOT NULL
                     THEN r.replaced_while END AS replaced_while,
                f.failed_step, f.failed_steps, a.allowed_failures, g.failed_gates,
                CASE WHEN r.status = 'suspended' AND r.deploy_environment IS NOT NULL
                          AND jsonb_typeof(r.ir->'steps') = 'array'
                     THEN ARRAY(SELECT s->>'id' FROM jsonb_array_elements(r.ir->'steps') s
                                WHERE s->>'gate' = 'manual'
                                  AND s->'environment_approval_gate' IS DISTINCT FROM 'false'::jsonb
                                  AND NOT EXISTS (
                                      SELECT 1 FROM jsonb_array_elements(
                                          CASE WHEN jsonb_typeof(s->'origin') = 'array'
                                               THEN s->'origin' ELSE '[]'::jsonb END) o
                                      WHERE o->>'kind' = '{fork}'))
                END AS environment_approval_gates
         FROM page r
         LEFT JOIN LATERAL (
             SELECT (array_agg(s.step_id ORDER BY {failed_order}))[1] AS failed_step,
                    count(*) AS failed_steps
             FROM step_runs s
             WHERE r.status IN ('failed', 'dead_lettered')
               AND s.run_id = r.id AND s.status = 'failed' AND NOT {allowed}
         ) f ON true
         LEFT JOIN LATERAL (
             SELECT count(*) AS allowed_failures
             FROM step_runs s
             WHERE s.run_id = r.id AND {allowed}
         ) a ON true
         LEFT JOIN LATERAL (
             SELECT jsonb_agg(jsonb_build_object(
                        'step', s.step_id,
                        'verdict', CASE WHEN v.payload->'GateResolved'->>'passed' = 'false'
                                         AND v.payload->'GateResolved'->>'attempt' = (
                                             SELECT l.attempt_id FROM attempts l
                                             WHERE l.run_id = s.run_id AND l.step_id = s.step_id
                                             ORDER BY {latest_first} LIMIT 1)
                                        THEN v.payload END,
                        'expired', CASE WHEN v.payload IS NOT NULL
                                             AND v.payload->'GateResolved'->>'by' IS NULL THEN COALESCE((
                                       SELECT x.at = v.at FROM events x
                                       WHERE x.run_id = s.run_id AND x.seq < v.seq
                                         AND x.seq > COALESCE(o.seq, 0)
                                         AND x.payload->'GateExpired'->>'step' = s.step_id
                                       ORDER BY x.seq DESC LIMIT 1), false)
                                   ELSE false END)
                    ORDER BY {failed_order}) AS failed_gates
             FROM step_runs s
             LEFT JOIN LATERAL (
                 SELECT e.seq FROM events e
                 WHERE s.gate_kind IS NOT NULL
                   AND e.run_id = s.run_id
                   AND e.payload->'AttemptStarted'->>'step' = s.step_id
                 ORDER BY e.seq DESC LIMIT 1
             ) o ON true
             LEFT JOIN LATERAL (
                 SELECT e.seq, e.at, e.payload FROM events e
                 WHERE s.gate_kind IS NOT NULL
                   AND e.run_id = s.run_id
                   AND e.seq > COALESCE(o.seq, 0)
                   AND e.payload->'GateResolved'->>'step' = s.step_id
                 ORDER BY e.seq DESC LIMIT 1
             ) v ON true
             WHERE r.status = 'failed'
               AND s.run_id = r.id AND s.status = 'failed' AND NOT {allowed}
         ) g ON true
         ORDER BY r.created_at DESC, r.id DESC",
        latest_first = attempts_latest_first!(),
    )
}

/// The gate stop of a `failed` run from its `failed_gates` column
/// ([`run_summaries_sql`]): `None` for any other run.
fn gate_stop_from(failed_gates: Option<Value>) -> Result<Option<scarab_engine::GateStop>, DbError> {
    let Some(Value::Array(rows)) = failed_gates else {
        return Ok(None);
    };
    let mut failed = Vec::with_capacity(rows.len());
    let mut verdicts = Vec::new();
    for row in rows {
        let step = StepId(row["step"].as_str().unwrap_or_default().to_string());
        if !row["verdict"].is_null() {
            let payload: EventPayload = serde_json::from_value(row["verdict"].clone())
                .map_err(|e| DbError::Other(e.to_string()))?;
            if let EventPayload::GateResolved {
                reason, by, via, ..
            } = payload
            {
                verdicts.push(scarab_engine::FailedGateVerdict {
                    step: step.clone(),
                    reason,
                    by,
                    via,
                    expired: row["expired"].as_bool().unwrap_or(false),
                });
            }
        }
        failed.push(step);
    }
    Ok(scarab_engine::gate_stop(&failed, &verdicts))
}

fn run_summary_from_row(r: sqlx::postgres::PgRow) -> Result<RunSummary, DbError> {
    let tenant = match (
        r.get::<Option<String>, _>("tenant_org"),
        r.get::<Option<String>, _>("tenant_project"),
    ) {
        (Some(o), Some(p)) => Some((o, p)),
        _ => None,
    };
    Ok(RunSummary {
        run: RunId(r.get::<String, _>("id")),
        status: run_status_from_str(r.get::<String, _>("status"))?,
        created_at: Timestamp(r.get::<i64, _>("created_at")),
        updated_at: Timestamp(r.get::<i64, _>("updated_at")),
        tenant,
        run_number: r.get::<Option<i64>, _>("run_number"),
        trigger_kind: r.get::<Option<String>, _>("origin_trigger_kind"),
        actor: r.get::<Option<String>, _>("origin_actor"),
        git_ref: r.get::<Option<String>, _>("origin_ref"),
        sha: r.get::<Option<String>, _>("origin_sha"),
        pr_number: r.get::<Option<i64>, _>("origin_pr_number"),
        pr_base: r.get::<Option<String>, _>("origin_pr_base"),
        pr_head: r.get::<Option<String>, _>("origin_pr_head"),
        pipeline: r.get::<Option<String>, _>("pipeline"),
        trigger_title: r.get::<Option<String>, _>("trigger_title"),
        environment: r.get::<Option<String>, _>("deploy_environment"),
        deploy: r.get::<bool, _>("is_deploy_run"),
        replaced_by: r.get::<Option<String>, _>("replaced_by_run").map(RunId),
        replaced_while: r
            .get::<Option<String>, _>("replaced_while")
            .as_deref()
            .and_then(ReplacedWhile::from_wire),
        failed_step: r.get::<Option<String>, _>("failed_step").map(StepId),
        failed_steps: r
            .get::<i64, _>("failed_steps")
            .try_into()
            .unwrap_or(u32::MAX),
        allowed_failures: r
            .get::<i64, _>("allowed_failures")
            .try_into()
            .unwrap_or(u32::MAX),
        environment_approval_gates: r
            .get::<Option<Vec<String>>, _>("environment_approval_gates")
            .unwrap_or_default()
            .into_iter()
            .map(StepId)
            .collect(),
        gate_stop: gate_stop_from(r.get::<Option<Value>, _>("failed_gates"))?,
    })
}

fn run_status_from_str(s: String) -> Result<RunStatus, DbError> {
    Ok(match s.as_str() {
        "pending" => RunStatus::Pending,
        "running" => RunStatus::Running,
        "suspended" => RunStatus::Suspended,
        "succeeded" => RunStatus::Succeeded,
        "failed" => RunStatus::Failed,
        "cancelled" => RunStatus::Cancelled,
        "dead_lettered" => RunStatus::DeadLettered,
        other => return Err(DbError::Other(format!("unknown run status {other:?}"))),
    })
}

/// Serialize a step's dependency edges to the JSONB array stored in
/// `step_runs.needs` (an array of step-id strings).
fn needs_to_value(needs: &[StepId]) -> Value {
    Value::Array(needs.iter().map(|s| Value::String(s.0.clone())).collect())
}

/// Parse the `step_runs.needs` JSONB array back into step ids.
fn needs_from_value(v: Value) -> Result<Vec<StepId>, DbError> {
    let ids: Vec<String> = serde_json::from_value(v).map_err(|e| DbError::Other(e.to_string()))?;
    Ok(ids.into_iter().map(StepId).collect())
}

fn step_status_str(s: StepStatus) -> &'static str {
    match s {
        StepStatus::Pending => "pending",
        StepStatus::Ready => "ready",
        StepStatus::Running => "running",
        StepStatus::Succeeded => "succeeded",
        StepStatus::Failed => "failed",
        StepStatus::Skipped => "skipped",
        StepStatus::Cancelled => "cancelled",
    }
}

fn step_status_from_str(s: String) -> Result<StepStatus, DbError> {
    Ok(match s.as_str() {
        "pending" => StepStatus::Pending,
        "ready" => StepStatus::Ready,
        "running" => StepStatus::Running,
        "succeeded" => StepStatus::Succeeded,
        "failed" => StepStatus::Failed,
        "skipped" => StepStatus::Skipped,
        "cancelled" => StepStatus::Cancelled,
        other => return Err(DbError::Other(format!("unknown step status {other:?}"))),
    })
}

fn failure_str(f: FailureKind) -> &'static str {
    match f {
        // "infra" keeps its pre-ADR-0047 spelling (post-start is the
        // conservative reading of historical rows).
        FailureKind::Infra {
            never_started: false,
        } => "infra",
        FailureKind::Infra {
            never_started: true,
        } => "infra-never-started",
        FailureKind::Step => "step",
        FailureKind::Timeout => "timeout",
        FailureKind::Lost => "lost",
        FailureKind::Config => "config",
        // Forward-only (ticket e140121): rows carrying this string are
        // unreadable to a binary from before the variant — deliberate, no
        // unknown-variant fallback (see `FailureKind::MissingInputs`).
        FailureKind::MissingInputs => "missing-inputs",
        // Forward-only, like "missing-inputs": a gate that resolved failed
        // (slice b, criterion 3).
        FailureKind::Gate => "gate",
    }
}

fn failure_from_str(s: &str) -> Result<FailureKind, DbError> {
    match s {
        "infra" => Ok(FailureKind::Infra {
            never_started: false,
        }),
        "infra-never-started" => Ok(FailureKind::Infra {
            never_started: true,
        }),
        "step" => Ok(FailureKind::Step),
        "timeout" => Ok(FailureKind::Timeout),
        "lost" => Ok(FailureKind::Lost),
        "config" => Ok(FailureKind::Config),
        "missing-inputs" => Ok(FailureKind::MissingInputs),
        "gate" => Ok(FailureKind::Gate),
        // Retired by ADR-0074 with the Deployment record. Rows written before
        // then still read back — as `step`, like the event log's alias: a
        // verdict on a Step that ran, never auto-retried. Their
        // `failure_detail` keeps the original reason.
        "deployment-request-incomplete" => Ok(FailureKind::Step),
        other => Err(DbError::Other(format!("unknown failure kind {other:?}"))),
    }
}

/// [`PostgresDb::attempts`] on any executor — the pool, or an open
/// transaction (the gate-wait writes read a step's Attempts under its row
/// lock). Oldest first, by `attempts_latest_first!` reversed.
async fn attempts_on<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &RunId,
    step: &StepId,
) -> Result<Vec<Attempt>, DbError> {
    let rows = sqlx::query(concat!(
        "SELECT attempt_id, started_at, failure, failure_detail, outcome, exit_code,
                allowed_failure
         FROM attempts l
         WHERE run_id = $1 AND step_id = $2
         ORDER BY ",
        attempts_latest_first!()
    ))
    .bind(&run.0)
    .bind(&step.0)
    .fetch_all(exec)
    .await
    .map_err(db_err)?;
    rows.iter().rev().map(attempt_from_row).collect()
}

/// One `attempts` row (`attempt_id, started_at, failure, failure_detail,
/// outcome, exit_code, allowed_failure`) as an [`Attempt`].
fn attempt_from_row(r: &sqlx::postgres::PgRow) -> Result<Attempt, DbError> {
    let failure = r
        .get::<Option<String>, _>("failure")
        .map(|s| failure_from_str(&s))
        .transpose()?;
    // Back-compat derivation lives at this storage boundary — the only place
    // the NULL `outcome` column is observed — so the in-memory
    // `Attempt.outcome` is authoritative for every consumer. A pre-migration
    // row (NULL outcome) derives `Failed` when a failure was recorded, else
    // `Running`.
    let outcome = match r.get::<Option<String>, _>("outcome") {
        Some(s) => AttemptOutcome::parse(&s)
            .ok_or_else(|| DbError::Other(format!("unknown attempt outcome {s:?}")))?,
        None if failure.is_some() => AttemptOutcome::Failed,
        None => AttemptOutcome::Running,
    };
    Ok(Attempt {
        id: AttemptId(r.get::<String, _>("attempt_id")),
        started_at: Timestamp(r.get::<i64, _>("started_at")),
        failure,
        failure_detail: r.get::<Option<String>, _>("failure_detail"),
        outcome,
        exit_code: r.get::<Option<i32>, _>("exit_code"),
        allowed_failure: r.get::<bool, _>("allowed_failure"),
    })
}

/// SQL predicate: the `attempts` row is still in flight. A pre-migration row
/// (NULL `outcome`) is running unless it recorded a failure — the same
/// derivation [`attempts_on`] applies on read.
const ATTEMPT_IS_RUNNING: &str = "(outcome = 'running' OR (outcome IS NULL AND failure IS NULL))";

/// Whether a `log_streams` row `s` is a stream of the `log_units` row `u`:
/// its main stream or one of its sidecar streams (`<step>::service-<i>`).
const STREAM_OF_UNIT: &str = "(s.step_id = u.step_id
     OR left(s.step_id, length(u.step_id) + 10) = u.step_id || '::service-')";

/// How many streams of the `log_units` row `u` are terminal.
const TERMINAL_STREAMS: &str = "(SELECT count(*) FROM log_streams s
     WHERE s.run_id = u.run_id AND s.attempt_id = u.attempt_id AND s.state <> 'open'
       AND (s.step_id = u.step_id
            OR left(s.step_id, length(u.step_id) + 10) = u.step_id || '::service-'))";

/// The guarded run-status CAS on any executor: `true` iff the row was in
/// `from` and is now `to`. Zero rows means a concurrent/duplicate writer
/// already moved it. Moving a run OUT of a terminal status (a reopen) bumps
/// its `reopen_generation` ([`RunStore::run_reopen_generation`]) and clears its
/// `superseded_by` ([`AdmissionStore::set_run_superseded_by`]) in the same write.
/// Ending a run before its creation finished gives its Idempotency key back
/// in the same write ([`RunCreationStore::begin_keyed_run_creation`]).
///
/// [`RunCreationStore::begin_keyed_run_creation`]: scarab_engine::stores::RunCreationStore::begin_keyed_run_creation
/// [`RunStore::run_reopen_generation`]: scarab_engine::stores::RunStore::run_reopen_generation
/// [`AdmissionStore::set_run_superseded_by`]: scarab_engine::stores::AdmissionStore::set_run_superseded_by
async fn cas_run_status<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &RunId,
    from: RunStatus,
    to: RunStatus,
    guard: Option<&scarab_engine::RunGuard>,
) -> Result<bool, DbError> {
    // `guard`, when given, is what the caller read: a run reopened since
    // (and back in `from`) is a miss, not an ABA hit, and so is a run a
    // Rerun, Retry or cancel was committed on since (git-bug 05a9dc5).
    let affected = sqlx::query(
        "UPDATE runs
         SET status = $3, updated_at = (extract(epoch from now()) * 1000)::bigint,
             reopen_generation = reopen_generation + CASE WHEN $4 THEN 1 ELSE 0 END,
             superseded_by = CASE WHEN $4 THEN NULL ELSE superseded_by END,
             replaced_while = CASE WHEN $4 THEN NULL ELSE replaced_while END,
             start_key = CASE WHEN creating AND $7 THEN NULL ELSE start_key END,
             start_request = CASE WHEN creating AND $7 THEN NULL ELSE start_request END
         WHERE id = $1 AND status = $2
           AND ($5::BIGINT IS NULL OR reopen_generation = $5)
           AND ($6::BIGINT IS NULL OR rearm_seq = $6)",
    )
    .bind(&run.0)
    .bind(run_status_str(from))
    .bind(run_status_str(to))
    .bind(from.is_terminal())
    .bind(guard.map(|g| g.generation as i64))
    .bind(guard.map(|g| g.rearm_seq as i64))
    .bind(to.is_terminal())
    .execute(exec)
    .await
    .map_err(db_err)?
    .rows_affected();
    Ok(affected > 0)
}

/// Mark each of `run`'s shared services that is not terminal `TornDown`, on
/// any executor: the part of a Run's move into a terminal status that
/// retires its services (git-bug 9e01721). The caller tears the units down
/// after the commit.
async fn retire_run_services<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &RunId,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE run_services
            SET status = 'torn-down',
                updated_at = (extract(epoch from now()) * 1000)::bigint
         WHERE run_id = $1 AND status NOT IN ('torn-down', 'failed')",
    )
    .bind(&run.0)
    .execute(exec)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// An `outbox` row, its delivery columns left out.
fn outbox_message(r: &sqlx::postgres::PgRow) -> OutboxMessage {
    OutboxMessage {
        id: OutboxId(r.get::<i64, _>("id")),
        run: RunId(r.get::<String, _>("run_id")),
        kind: r.get::<String, _>("kind"),
        payload: r.get::<Value, _>("payload"),
        idempotency_key: r.get::<String, _>("idempotency_key"),
        at: Timestamp(r.get::<i64, _>("created_at")),
    }
}

/// Enqueue one outbox message on any executor. Unique idempotency_key: a
/// retried enqueue collapses to the existing row, so the logical effect is
/// enqueued exactly once.
async fn insert_outbox<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    msg: &OutboxMessage,
) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO outbox (run_id, kind, payload, idempotency_key, created_at)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (idempotency_key) DO NOTHING",
    )
    .bind(&msg.run.0)
    .bind(&msg.kind)
    .bind(&msg.payload)
    .bind(&msg.idempotency_key)
    .bind(msg.at.0)
    .execute(exec)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Append one event on any executor (the pool, or an open transaction).
/// The guarded step-status CAS on any executor: `true` iff the row was in
/// `from` and is now `to`. A move to `failed` also clears the
/// allowed-failure mark on the step's latest attempt, in the same
/// statement: only an allowed [`AttemptStamp::Failure`] in the same commit
/// sets it again, so a step that fails with no new attempt (a shared service
/// that never became ready) is not read as allowed.
async fn cas_step_status<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &RunId,
    step: &StepId,
    from: StepStatus,
    to: StepStatus,
) -> Result<bool, DbError> {
    let moved: i64 = sqlx::query_scalar(concat!(
        "WITH moved AS (
             UPDATE step_runs
             SET status = $4, updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2 AND status = $3
             RETURNING run_id, step_id
         ), cleared AS (
             UPDATE attempts a SET allowed_failure = false
             FROM moved m
             WHERE $4 = 'failed' AND a.allowed_failure
               AND a.run_id = m.run_id AND a.step_id = m.step_id
               AND a.attempt_id = (
                   SELECT l.attempt_id FROM attempts l
                   WHERE l.run_id = m.run_id AND l.step_id = m.step_id
                   ORDER BY ",
        attempts_latest_first!(),
        "
                   LIMIT 1)
         )
         SELECT count(*) FROM moved"
    ))
    .bind(&run.0)
    .bind(&step.0)
    .bind(step_status_str(from))
    .bind(step_status_str(to))
    .fetch_one(exec)
    .await
    .map_err(db_err)?;
    Ok(moved > 0)
}

/// [`StepStore::set_attempt_outcome`] on any executor (see it for the
/// terminal-by-intent guard).
///
/// [`StepStore::set_attempt_outcome`]: scarab_engine::stores::StepStore::set_attempt_outcome
async fn update_attempt_outcome<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    outcome: AttemptOutcome,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE attempts SET outcome = $4
         WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
           AND outcome IS DISTINCT FROM 'superseded'
           AND outcome IS DISTINCT FROM 'cancelled'",
    )
    .bind(&run.0)
    .bind(&step.0)
    .bind(&attempt.0)
    .bind(outcome.as_str())
    .execute(exec)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// What [`update_attempt_failure`] records of a failed Attempt.
struct AttemptFailure<'a> {
    kind: FailureKind,
    detail: Option<&'a str>,
    exit_code: Option<i32>,
    /// The Step's `allow_failure` covers it.
    allowed: bool,
}

/// [`StepStore::set_attempt_failure`] on any executor (see it for the guard and
/// why failure, cause and outcome move together).
///
/// [`StepStore::set_attempt_failure`]: scarab_engine::stores::StepStore::set_attempt_failure
async fn update_attempt_failure<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    failure: AttemptFailure<'_>,
) -> Result<(), DbError> {
    let AttemptFailure {
        kind,
        detail,
        exit_code,
        allowed,
    } = failure;
    // `allowed_failure` is only ever set here: a re-driven failure with
    // `allowed = false` leaves the mark the settle wrote.
    sqlx::query(
        "UPDATE attempts SET failure = $4, failure_detail = $5, outcome = $6,
                             exit_code = COALESCE($7, exit_code),
                             allowed_failure = allowed_failure OR $8
         WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
           AND outcome IS DISTINCT FROM 'superseded'
           AND outcome IS DISTINCT FROM 'cancelled'",
    )
    .bind(&run.0)
    .bind(&step.0)
    .bind(&attempt.0)
    .bind(failure_str(kind))
    .bind(detail)
    .bind(AttemptOutcome::Failed.as_str())
    .bind(exit_code)
    .bind(allowed)
    .execute(exec)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// A won step transition's [`AttemptStamp`] on `attempt`, in `conn`'s
/// transaction.
async fn apply_attempt_stamp(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    stamp: &AttemptStamp,
) -> Result<(), DbError> {
    match stamp {
        AttemptStamp::Outcome(outcome) => {
            update_attempt_outcome(&mut *conn, run, step, attempt, *outcome).await
        }
        AttemptStamp::Failure {
            kind,
            detail,
            exit_code,
            allowed,
        } => {
            update_attempt_failure(
                &mut *conn,
                run,
                step,
                attempt,
                AttemptFailure {
                    kind: *kind,
                    detail: detail.as_deref(),
                    exit_code: *exit_code,
                    allowed: *allowed,
                },
            )
            .await
        }
    }
}

async fn insert_event<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    event: &EventKind,
) -> Result<(), DbError> {
    let payload = serde_json::to_value(&event.kind).map_err(|e| DbError::Other(e.to_string()))?;
    sqlx::query("INSERT INTO events (run_id, version, at, payload) VALUES ($1, $2, $3, $4)")
        .bind(&event.run.0)
        .bind(event.version as i32)
        .bind(event.at.0)
        .bind(payload)
        .execute(exec)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// Whether `run`'s intervention count is still `rearm_seq`, holding the run
/// row `FOR SHARE` for the rest of `conn`'s transaction. An intervention
/// takes that row `FOR NO KEY UPDATE`, so it waits for this transaction, or
/// this waits for it and reads the count it committed. A subquery in the
/// caller's own UPDATE would not do: an UPDATE that waited for the
/// intervention's lock on a step row checks that row again, and the rest of
/// its `WHERE` against the snapshot it started with.
///
/// Call it before taking a step row: an intervention locks in that order.
async fn holds_rearm_seq(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    rearm_seq: u64,
) -> Result<bool, DbError> {
    let seq: Option<i64> = sqlx::query_scalar("SELECT rearm_seq FROM runs WHERE id = $1 FOR SHARE")
        .bind(&run.0)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(seq == Some(rearm_seq as i64))
}

/// Lock step `step`'s row for the rest of `conn`'s transaction and report
/// whether it is `Pending` — the serialisation point of every gate-wait write.
async fn lock_pending_step(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    step: &StepId,
) -> Result<bool, DbError> {
    let row =
        sqlx::query("SELECT status FROM step_runs WHERE run_id = $1 AND step_id = $2 FOR UPDATE")
            .bind(&run.0)
            .bind(&step.0)
            .fetch_optional(&mut *conn)
            .await
            .map_err(db_err)?;
    Ok(row.is_some_and(|r| r.get::<String, _>("status") == step_status_str(StepStatus::Pending)))
}

/// The next attempt number: one past the highest `a{n}` minted so far, `n`
/// read as `attempts_latest_first!` reads it (1 to 18 digits).
fn next_attempt_number(attempts: &[Attempt]) -> u64 {
    attempts
        .iter()
        .filter_map(|a| a.id.0.strip_prefix('a'))
        .filter(|n| (1..=18).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|n| n.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        + 1
}

/// Insert a fresh `attempts` row on `conn` (no upsert: a gate-wait write
/// mints under the step-row lock, so its id is new).
async fn insert_attempt(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    step: &StepId,
    attempt: &Attempt,
) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO attempts
             (run_id, step_id, attempt_id, started_at, failure, failure_detail, outcome,
              exit_code, allowed_failure)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(&run.0)
    .bind(&step.0)
    .bind(&attempt.id.0)
    .bind(attempt.started_at.0)
    .bind(attempt.failure.map(failure_str))
    .bind(attempt.failure_detail.as_deref())
    .bind(attempt.outcome.as_str())
    .bind(attempt.exit_code)
    .bind(attempt.allowed_failure)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Close attempt `attempt` with `outcome` (and its failure class and detail)
/// on `conn`, only while it is still running. Returns whether it closed.
async fn close_attempt_on(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    outcome: AttemptOutcome,
    failure: Option<FailureKind>,
    detail: Option<&str>,
) -> Result<bool, DbError> {
    let closed = sqlx::query(&format!(
        "UPDATE attempts SET outcome = $4, failure = $5, failure_detail = $6
         WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND {ATTEMPT_IS_RUNNING}"
    ))
    .bind(&run.0)
    .bind(&step.0)
    .bind(&attempt.0)
    .bind(outcome.as_str())
    .bind(failure.map(failure_str))
    .bind(detail)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?
    .rows_affected();
    Ok(closed == 1)
}

/// The id of `step`'s latest Attempt (`attempts_latest_first!`), or `None`
/// when it has none: what an
/// [`AttemptFrontier`](scarab_engine::AttemptFrontier) names.
async fn latest_attempt_on(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    step: &StepId,
) -> Result<Option<String>, DbError> {
    sqlx::query_scalar(concat!(
        "SELECT l.attempt_id FROM attempts l
         WHERE l.run_id = $1 AND l.step_id = $2
         ORDER BY ",
        attempts_latest_first!(),
        "
         LIMIT 1"
    ))
    .bind(&run.0)
    .bind(&step.0)
    .fetch_optional(&mut *conn)
    .await
    .map_err(db_err)
}

/// Take [`MIGRATE_LOCK`] on `conn`, however long another replica holds it.
///
/// It asks again and again and never waits inside Postgres. A waiting
/// `SELECT pg_advisory_lock(..)` is a running statement with a snapshot, and
/// `CREATE INDEX CONCURRENTLY` waits for every older snapshot to end: the
/// builder waits for the waiter, the waiter for the builder's lock, and
/// Postgres ends one of them with `deadlock detected`. Between two tries this
/// connection has no statement and no snapshot.
async fn take_migrate_lock(conn: &mut sqlx::PgConnection) -> Result<(), DbError> {
    let mut waiting = false;
    loop {
        let taken: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1, 0))")
                .bind(MIGRATE_LOCK)
                .fetch_one(&mut *conn)
                .await
                .map_err(db_err)?;
        if taken {
            return Ok(());
        }
        if !waiting {
            waiting = true;
            tracing::info!("another server is migrating the database: waiting for it to finish");
        }
        tokio::time::sleep(MIGRATE_LOCK_POLL).await;
    }
}

/// Build each index of [`CONCURRENT_INDEXES`] that is invalid (a
/// `CONCURRENTLY` build failed or was killed) or missing (this was killed
/// between its two statements). Run after the migrations, so every table is
/// there. Each statement alone, outside a transaction, as `CONCURRENTLY`
/// requires.
async fn build_missing_indexes(conn: &mut sqlx::PgConnection) -> Result<(), DbError> {
    for (name, create) in CONCURRENT_INDEXES {
        let valid: Option<bool> = sqlx::query_scalar(
            "SELECT i.indisvalid FROM pg_index i WHERE i.indexrelid = to_regclass($1)",
        )
        .bind(name)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
        if valid == Some(true) {
            continue;
        }
        tracing::warn!(
            index = name,
            "an earlier build of this index did not finish: building it again"
        );
        sqlx::raw_sql(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
        sqlx::raw_sql(create)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// Drop `idx_outbox_pending`, which 0169's `outbox_pending_kind_idx` replaces,
/// once the new index is valid: the outbox is never without one. Here and not
/// in a migration, which would drop it after a build that failed. Alone,
/// outside a transaction, as `CONCURRENTLY` requires.
///
/// The drop waits for every transaction that has read the outbox (a dump, a
/// psql session left open), so it gives up after a while and the start goes
/// on. The index is then left invalid, and the next start drops it. The caller
/// resets `lock_timeout`.
async fn drop_replaced_outbox_index(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    let replaced: bool = sqlx::query_scalar(
        "SELECT to_regclass('idx_outbox_pending') IS NOT NULL AND EXISTS (
             SELECT 1 FROM pg_index i
             WHERE i.indexrelid = to_regclass('outbox_pending_kind_idx') AND i.indisvalid)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if replaced {
        sqlx::raw_sql("SET lock_timeout = '10s'")
            .execute(&mut *conn)
            .await?;
        sqlx::raw_sql("DROP INDEX CONCURRENTLY IF EXISTS idx_outbox_pending")
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// What the trigger `runs_files_being_deleted` refuses a Run with.
const RUN_FILES_BEING_DELETED: &str = "SC409";

fn db_err(e: sqlx::Error) -> DbError {
    match e {
        sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => DbError::Unavailable,
        // A bound passed, and Postgres rolled the transaction back: one of
        // `PostgresDb::begin_fenced`, or `IDLE_TRANSACTION_LIMIT` in any
        // other. The scheduler tries again at its next tick, which is right
        // for both.
        sqlx::Error::Database(d)
            if matches!(
                d.code().as_deref(),
                Some(LOCK_NOT_AVAILABLE | QUERY_CANCELED | IDLE_IN_TRANSACTION_TIMEOUT)
            ) =>
        {
            DbError::FenceTimeout
        }
        sqlx::Error::Database(d) if d.code().as_deref() == Some(RUN_FILES_BEING_DELETED) => {
            DbError::RunFilesBeingDeleted
        }
        other => DbError::Other(other.to_string()),
    }
}

/// How long a connection of the pool may hold a transaction open and send
/// nothing. Past it Postgres ends the session and rolls the transaction back,
/// so its locks go. It is for a server that was stopped or cut off in the
/// middle: a transaction here waits on nothing but Postgres, so one that is
/// alive never gets near it. The exception is the claim on an Environment's
/// name, which is open while its request works elsewhere and turns the limit
/// off for itself (`claim_environment_name`). A fenced transaction sets a
/// shorter one of its own (`begin_bounded`).
const IDLE_TRANSACTION_LIMIT: &str = "SET idle_in_transaction_session_timeout = '5min'";

/// The unique index on a step's key within its run (migration 0098).
const STEP_KEY_INDEX: &str = "step_runs_run_id_step_key";
/// How many times [`StepStore::create_step_run`] draws a new key after a collision.
///
/// [`StepStore::create_step_run`]: scarab_engine::stores::StepStore::create_step_run
const STEP_KEY_TRIES: u32 = 4;

/// SQLSTATE `invalid_column_reference`: no valid unique index matches an
/// `ON CONFLICT`.
const NO_CONFLICT_INDEX: &str = "42P10";
/// SQLSTATE `lock_not_available`: a lock wait passed `lock_timeout`.
const LOCK_NOT_AVAILABLE: &str = "55P03";
/// SQLSTATE `query_canceled`: a statement passed `statement_timeout`.
const QUERY_CANCELED: &str = "57014";
/// SQLSTATE `idle_in_transaction_session_timeout`: Postgres ended a session
/// that sat idle inside a transaction past the bound.
const IDLE_IN_TRANSACTION_TIMEOUT: &str = "25P03";

// ---------------------------------------------------------------------------
// Role and scope codecs, shared by the identity, OAuth and step-up stores.
// ---------------------------------------------------------------------------

fn scope_cols(scope: &scarab_identity::Scope) -> (&str, &str) {
    match scope {
        scarab_identity::Scope::Org(org) => (org.as_str(), ""),
        scarab_identity::Scope::Project { org, name } => (org.as_str(), name.as_str()),
    }
}

pub(crate) fn role_str(role: scarab_identity::Role) -> &'static str {
    role.as_str()
}

pub(crate) fn role_from_str(s: &str) -> Option<scarab_identity::Role> {
    scarab_identity::Role::parse(s)
}

pub(crate) fn identity_err(e: sqlx::Error) -> scarab_identity::IdentityError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some(LOCK_NOT_AVAILABLE) => {
            scarab_identity::IdentityError::Busy
        }
        _ => scarab_identity::IdentityError::Issuance(e.to_string()),
    }
}

/// A sqlx error as the plugin store reports it. No connection free in time
/// and a lock wait past `lock_timeout` are [`PluginStoreError::Busy`] —
/// transient, nothing recorded — so the broker can answer 503 + Retry-After
/// instead of a 500 that reads like a bug.
pub(crate) fn plugin_store_err(e: sqlx::Error) -> PluginStoreError {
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

/// One `log_chunks` index row.
fn log_chunk_row(r: &sqlx::postgres::PgRow) -> LogChunkMeta {
    LogChunkMeta {
        seq: r.get::<i64, _>("seq") as u64,
        byte_offset: r.get::<i64, _>("byte_offset") as u64,
        len: r.get::<i64, _>("len") as u64,
        object_key: r.get::<Option<String>, _>("object_key"),
        kind: scarab_engine::LogRowKind::parse(&r.get::<String, _>("kind")).unwrap_or_default(),
        reason: r
            .get::<Option<String>, _>("reason")
            .as_deref()
            .and_then(scarab_engine::NotStoredReason::parse),
        digest: r.get::<Option<Vec<u8>>, _>("digest"),
    }
}

/// One `log_streams` row.
fn log_stream_row(r: &sqlx::postgres::PgRow) -> Result<scarab_engine::LogStreamRow, DbError> {
    let state: String = r.get("state");
    Ok(scarab_engine::LogStreamRow {
        next_seq: r.get::<i64, _>("next_seq") as u64,
        byte_len: r.get::<i64, _>("byte_len") as u64,
        part_start_seq: r.get::<i64, _>("part_start_seq") as u64,
        state: scarab_engine::LogStreamState::parse(&state)
            .ok_or_else(|| DbError::Other(format!("unknown log stream state {state:?}")))?,
        pruned: r.get("pruned"),
        final_since: r.get("final_since"),
    })
}

/// The `(run_id, step_id, attempt_id)` of a row.
fn log_unit_id(r: &sqlx::postgres::PgRow) -> scarab_engine::LogStreamId {
    scarab_engine::LogStreamId {
        run: RunId(r.get("run_id")),
        step: StepId(r.get("step_id")),
        attempt: AttemptId(r.get("attempt_id")),
    }
}

/// One `log_units` row.
fn log_unit_row(r: &sqlx::postgres::PgRow) -> scarab_engine::LogUnitRow {
    scarab_engine::LogUnitRow {
        gen: r.get("gen"),
        handle: r.get("handle"),
        started_at: r.get("started_at"),
        settled_at: r.get("settled_at"),
        revoke_attempted_at: r.get("revoke_attempted_at"),
        purged: r.get("purged"),
        created_at: r
            .try_get::<i64, _>("unit_created_at")
            .or_else(|_| r.try_get::<i64, _>("created_at"))
            .unwrap_or(0),
        stream_count: r.get("stream_count"),
        revoke_failures: r.get("revoke_failures"),
        revoke_retry_at: r.get("revoke_retry_at"),
    }
}
