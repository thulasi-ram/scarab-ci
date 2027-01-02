//! The daily report on old Runs: how many are past their period, why some of
//! them would stay all the same, and how large the tables with rows of Runs are.
//! It writes nothing. Of Postgres alone, so not on a port.

use crate::sql::run_expiry::{ENDED, PAST_PERIOD, TABLE_SIZES};
use crate::*;

/// Every table with rows of a Run, besides `runs`. The report gives their sizes.
/// How the rows of each are tied to a Run is in the test `run_expiry::rows`, which
/// fails for a table of the schema that nobody has placed.
pub const RUN_TABLES: &[&str] = &[
    "step_runs",
    "attempts",
    "run_services",
    "run_file_inputs",
    "run_secret_inputs",
    "concurrency_slots",
    "events",
    "policy_decisions",
    "outbox",
    "log_streams",
    "log_units",
    "log_unit_values",
    "log_legacy_units",
    "uploads",
    "leases",
    "log_chunks",
    "log_prune_pending",
    "log_redeletes",
    "artifacts",
    "depot_drain_records",
    "depot_fence_borrows",
    "depot_packs",
    "depot_pack_members",
    "depot_fence_writes",
    "webhook_delivery_pipelines",
    "schedule_fires",
    "plugin_frame_sessions",
    "step_credential_exchanges",
    "delegated_call_journal",
    "plugin_broker_journal",
    "step_up_requests",
    "webauthn_challenges",
    "org_security_events",
    "run_file_deletions",
    "run_file_deletion_kinds",
    "run_file_deletion_objects",
    "run_file_deletion_rechecks",
    "cache_entries",
    "event_relay_refused",
];

/// What one report counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunExpiryReport {
    /// All Runs that ended, however long ago.
    pub ended: i64,
    /// When the first of them did, unix ms.
    pub first_ended_at: Option<i64>,
    /// `runs` and the tables of [`RUN_TABLES`] with their size in bytes, the
    /// largest first.
    pub table_bytes: Vec<(String, i64)>,
    /// `None` when they could not be counted, which the log explains.
    pub old: Option<OldRuns>,
}

/// The Runs that ended a period or longer ago.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OldRuns {
    /// All of them: the sum of the others.
    pub past: i64,
    /// Those that nothing holds.
    pub free: i64,
    /// Those that stay: a Deploy Run.
    pub deploy: i64,
    /// Those that stay: somebody approved a Gate.
    pub approved: i64,
    /// Those that stay: somebody approved the Run of a fork, and no other Gate.
    pub fork_approved: i64,
    /// Those that stay: somebody pinned the Run's snapshots.
    pub pinned: i64,
    /// Those that wait until their logs are deleted.
    pub logs: i64,
    /// Those that wait until their artifacts are deleted.
    pub artifacts: i64,
    /// Those that wait until their stored outputs are deleted.
    pub outputs: i64,
}

impl PostgresDb {
    /// `now`, or the time on Postgres's clock when that says less.
    pub async fn earlier_clock(&self, now: Timestamp) -> Result<Timestamp, DbError> {
        sqlx::query_scalar("SELECT LEAST($1, (extract(epoch FROM now()) * 1000)::bigint)")
            .bind(now.0)
            .fetch_one(self.pool())
            .await
            .map(Timestamp)
            .map_err(db_err)
    }

    /// The table sizes, the Runs that ended, and those that did so `period_ms` or
    /// longer before `now`, or before Postgres's clock when that says less. The
    /// last count is the long one. When it fails the others are still there.
    ///
    /// Postgres refuses any write in the transaction, gives up a statement after a
    /// minute, and uses one process for it, so that a large count leaves room for
    /// the rest.
    pub async fn run_expiry_report(
        &self,
        now: Timestamp,
        period_ms: i64,
    ) -> Result<RunExpiryReport, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        for setting in [
            "SET TRANSACTION READ ONLY",
            "SET LOCAL statement_timeout = '60s'",
            "SET LOCAL max_parallel_workers_per_gather = 0",
        ] {
            sqlx::query(setting)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        let tables: Vec<&str> = std::iter::once("runs")
            .chain(RUN_TABLES.iter().copied())
            .collect();
        let table_bytes = sqlx::query_as(TABLE_SIZES)
            .bind(tables)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
        let ended = sqlx::query(ENDED)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        let past = sqlx::query(PAST_PERIOD)
            .bind(now.0)
            .bind(period_ms)
            .fetch_one(&mut *tx)
            .await;
        // The end of `tx` rolls it back: it wrote nothing, and a failed count
        // leaves it with nothing to commit.
        let old = match past {
            Ok(row) => Some(OldRuns {
                past: row.get("past"),
                free: row.get("free"),
                deploy: row.get("deploy"),
                approved: row.get("approved"),
                fork_approved: row.get("fork_approved"),
                pinned: row.get("pinned"),
                logs: row.get("logs"),
                artifacts: row.get("artifacts"),
                outputs: row.get("outputs"),
            }),
            Err(e) => {
                tracing::warn!(error = %e, "run expiry: the count of old Runs failed");
                None
            }
        };
        Ok(RunExpiryReport {
            ended: ended.get("ended"),
            first_ended_at: ended.get("first_ended_at"),
            table_bytes,
            old,
        })
    }
}
