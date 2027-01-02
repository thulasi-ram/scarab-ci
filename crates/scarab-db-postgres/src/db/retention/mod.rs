//! `impl RetentionStore for PostgresDb`: the retention sweeps' work lists
//! and deletes, and snapshot pins.

use scarab_engine::ports::{DueFiles, OutboxPrune, RetentionPeriods};
use scarab_engine::stores::RetentionStore;

use crate::*;

pub mod file_deletions;
pub mod run_expiry;

impl PostgresDb {
    /// The Runs that `statement` of [`sql::retention`] finds.
    pub(super) async fn runs_due(
        &self,
        statement: &'static str,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let (profiles, kept_ms): (Vec<&str>, Vec<i64>) = periods
            .by_profile
            .iter()
            .map(|(profile, ms)| (profile.as_str(), *ms))
            .unzip();
        let runs: Vec<String> = sqlx::query_scalar(statement)
            .bind(now.0)
            .bind(periods.shortest())
            .bind(periods.longest())
            .bind(profiles)
            .bind(kept_ms)
            .bind(periods.default_ms)
            .bind(i64::from(limit))
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(runs.into_iter().map(RunId).collect())
    }

    /// A transaction that holds the row of `run`, and its files with no keys yet,
    /// when the Run has ended and its period is over. The lock comes first, as an
    /// intervention takes that row first too.
    pub(super) async fn begin_if_due(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<(sqlx::Transaction<'static, sqlx::Postgres>, DueFiles)>, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let ended = sqlx::query(sql::retention::LOCK_ENDED_RUN)
            .bind(&run.0)
            .bind(now.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        let files = ended
            .and_then(|r| periods.files_due(r.get("profile"), r.get("ended_at"), r.get("clock")));
        Ok(files.map(|files| (tx, files)))
    }
}

/// Delete the log index of `run` in a transaction that holds its row, and return
/// the keys of the bodies: mark every stream and every log unit it has now as
/// pruned, delete the ledgers and the index rows, and queue the second delete of
/// the bodies.
async fn delete_log_index(
    conn: &mut sqlx::PgConnection,
    run: &RunId,
    now: Timestamp,
) -> Result<Vec<String>, DbError> {
    // Tombstone every stream of the run, including one that has rows but
    // no `log_streams` row yet (stored before 0.7): a late fenced append
    // locks this row and is refused.
    sqlx::query(
        "INSERT INTO log_streams (run_id, step_id, attempt_id, next_seq, byte_len,
                                  state, pruned, updated_at)
         SELECT run_id, step_id, attempt_id, max(seq) + 1, max(byte_offset + len),
                'closed', true, $2
         FROM log_chunks WHERE run_id = $1 GROUP BY run_id, step_id, attempt_id
         ON CONFLICT (run_id, step_id, attempt_id)
         DO UPDATE SET state = 'closed', pruned = true, updated_at = $2",
    )
    .bind(&run.0)
    .bind(now.0)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    sqlx::query(
        "UPDATE log_streams SET state = 'closed', pruned = true, updated_at = $2
         WHERE run_id = $1",
    )
    .bind(&run.0)
    .bind(now.0)
    .execute(&mut *conn)
    .await
    .map_err(db_err)?;
    // And every unit with no stream yet: its late writer is refused too, and
    // an Attempt that starts after this has no such row.
    sqlx::query(sql::retention::TOMBSTONE_UNITS)
        .bind(&run.0)
        .bind(now.0)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    // The run's ledgers go with its log: the rows, not only their
    // values (generations cascade with their unit).
    for table in ["log_unit_values", "log_units", "log_legacy_units"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE run_id = $1"))
            .bind(&run.0)
            .execute(&mut *conn)
            .await
            .map_err(db_err)?;
    }
    // A marker's row has no body.
    let bodies: Vec<Option<String>> =
        sqlx::query_scalar("DELETE FROM log_chunks WHERE run_id = $1 RETURNING object_key")
            .bind(&run.0)
            .fetch_all(&mut *conn)
            .await
            .map_err(db_err)?;
    sqlx::query(sql::retention::QUEUE_LOG_REDELETE)
        .bind(&run.0)
        .bind(now.0)
        .execute(&mut *conn)
        .await
        .map_err(db_err)?;
    Ok(bodies.into_iter().flatten().collect())
}

#[async_trait]
impl RetentionStore for PostgresDb {
    async fn run_file_deletions(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::RunFileDeletion>, DbError> {
        let rows = sqlx::query(sql::file_deletions::OF_RUN)
            .bind(&run.0)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        file_deletions::deletions_from_rows(run, rows)
    }

    async fn prune_webhook_deliveries(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<u64, DbError> {
        delivery::prune_webhook_deliveries(self.pool(), before, limit).await
    }

    async fn prune_sent_outbox(
        &self,
        after: OutboxId,
        now: Timestamp,
        kept_ms: i64,
        limit: u32,
    ) -> Result<OutboxPrune, DbError> {
        let row = sqlx::query(sql::outbox::PRUNE_SENT)
            .bind(after.0)
            .bind(now.0)
            .bind(kept_ms)
            .bind(i64::from(limit))
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        let last: Option<i64> = row.get("last");
        Ok(OutboxPrune {
            deleted: row.get::<i64, _>("deleted") as u64,
            next: last.filter(|_| row.get("more")).map(OutboxId),
        })
    }

    async fn prunable_artifact_runs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        self.runs_due(sql::retention::ARTIFACTS_DUE, now, periods, limit)
            .await
    }

    async fn artifacts_due(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<DueFiles>, DbError> {
        let Some((mut tx, mut files)) = self.begin_if_due(run, now, periods).await? else {
            return Ok(None);
        };
        // Attempts of 0.33 and before share a key when the name is the same.
        files.object_keys =
            sqlx::query_scalar("SELECT DISTINCT object_key FROM artifacts WHERE run_id = $1")
                .bind(&run.0)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(files))
    }

    async fn delete_artifacts_of_run(
        &self,
        run: &RunId,
        object_keys: &[String],
    ) -> Result<(), DbError> {
        sqlx::query("DELETE FROM artifacts WHERE run_id = $1 AND object_key = ANY($2)")
            .bind(&run.0)
            .bind(object_keys)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn prunable_log_runs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        self.runs_due(sql::retention::LOGS_DUE, now, periods, limit)
            .await
    }

    async fn run_settlements(
        &self,
        runs: &[RunId],
    ) -> Result<Vec<scarab_engine::RunSettlement>, DbError> {
        if runs.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
        let rows = sqlx::query("SELECT id, status, updated_at FROM runs WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        rows.into_iter()
            .map(|r| -> Result<scarab_engine::RunSettlement, DbError> {
                Ok(scarab_engine::RunSettlement {
                    run: RunId(r.get::<String, _>("id")),
                    status: run_status_from_str(r.get::<String, _>("status"))?,
                    settled_at: Timestamp(r.get::<i64, _>("updated_at")),
                })
            })
            .collect()
    }

    async fn prune_log_run(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<DueFiles>, DbError> {
        let Some((mut tx, mut files)) = self.begin_if_due(run, now, periods).await? else {
            return Ok(None);
        };
        files.object_keys = delete_log_index(&mut tx, run, now).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(files))
    }

    async fn adopt_old_log_prunes(&self, before: Timestamp, limit: u32) -> Result<(), DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let runs: Vec<(String, i64)> = sqlx::query_as(
            "DELETE FROM log_prune_pending WHERE run_id IN (
                 SELECT run_id FROM log_prune_pending WHERE pruned_at < $2
                 ORDER BY pruned_at LIMIT $1)
             RETURNING run_id, pruned_at",
        )
        .bind(i64::from(limit))
        .bind(before.0)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        for (run, pruned_at) in runs {
            for statement in [
                sql::retention::TOMBSTONE_UNITS,
                sql::retention::QUEUE_LOG_REDELETE,
            ] {
                sqlx::query(statement)
                    .bind(&run)
                    .bind(pruned_at)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
            }
        }
        tx.commit().await.map_err(db_err)
    }

    async fn log_runs_to_redelete(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let runs: Vec<String> = sqlx::query_scalar(
            "SELECT run_id FROM log_redeletes WHERE pruned_at < $1
             ORDER BY pruned_at LIMIT $2",
        )
        .bind(before.0)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(runs.into_iter().map(RunId).collect())
    }

    async fn pruned_log_streams(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::LogStreamId>, DbError> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT step_id, attempt_id FROM log_streams WHERE run_id = $1 AND pruned",
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|(step, attempt)| scarab_engine::LogStreamId {
                run: run.clone(),
                step: StepId(step),
                attempt: AttemptId(attempt),
            })
            .collect())
    }

    async fn forget_log_run_redelete(&self, run: &RunId) -> Result<(), DbError> {
        sqlx::query("DELETE FROM log_redeletes WHERE run_id = $1")
            .bind(&run.0)
            .execute(self.pool())
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn gc_workspace_roots(
        &self,
        terminal_cutoff: Timestamp,
    ) -> Result<Vec<(String, Timestamp)>, DbError> {
        // EVERY attempt's snapshot is live while its run is (ADR-0056), not
        // just each step's latest — an old Take's workspace view must never
        // race the sweeper. The step_runs arm is kept for pre-ADR-0056 rows
        // whose attempts carry no snapshot copy.
        //
        // `snapshots_pinned_at IS NOT NULL` (ADR-0061 s5) is a third way for a Run
        // to be live, alongside "non-terminal" and "within TTL".
        // A pin therefore enters the **mark**, so the whole transitive tree under
        // a pinned root survives — including subtrees shared with runs that are
        // themselves collectable. Filtering the delete list instead would keep the
        // root object and sweep the blobs beneath it, i.e. keep a pointer to
        // nothing, which is the one outcome a pin must never produce.
        //
        // Each root travels with its RECORDING clock — when the reference row
        // was written. `step_runs.updated_at` is stamped by `set_step_output`
        // in the same UPDATE that writes the snapshot; attempts carry no write
        // stamp, so their arm uses `started_at`, which can only be EARLIER
        // than the recording. `MIN` per root keeps the earliest: one old
        // recording proves the cold flush (ADR-0064) had time to land, so the
        // sweeper's torn-cold alarm must not be suppressed merely because a
        // younger run re-recorded the same root.
        let rows = sqlx::query(sql::runs::WORKSPACE_ROOTS)
            .bind(terminal_cutoff.0)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>("root"),
                    Timestamp(r.get::<i64, _>("recorded_at")),
                )
            })
            .collect())
    }

    async fn pin_run_snapshots(
        &self,
        run: &RunId,
        by: Option<&str>,
        at: Timestamp,
        event: &EventKind,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        // Deliberately NOT touching `updated_at`: that column is the run's
        // lifecycle clock and the TTL cutoff `gc_workspace_roots` compares
        // against. A pin must not silently re-date the run, or "pinned" and
        // "settled 5 minutes ago" would become indistinguishable in every view.
        let n = sqlx::query(
            "UPDATE runs SET snapshots_pinned_at = $2, snapshots_pinned_by = $3 WHERE id = $1",
        )
        .bind(&run.0)
        .bind(at.0)
        .bind(by)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if n == 0 {
            return Ok(false);
        }
        insert_event(&mut *tx, event).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    async fn unpin_run_snapshots(&self, run: &RunId, event: &EventKind) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let unpinned = sqlx::query(
            "UPDATE runs SET snapshots_pinned_at = NULL, snapshots_pinned_by = NULL
              WHERE id = $1 AND snapshots_pinned_at IS NOT NULL",
        )
        .bind(&run.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if unpinned == 0 {
            // Not pinned, which is what was asked for, or no such Run.
            return sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM runs WHERE id = $1)")
                .bind(&run.0)
                .fetch_one(&mut *tx)
                .await
                .map_err(db_err);
        }
        insert_event(&mut *tx, event).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    async fn run_snapshot_retention(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::SnapshotRetention>, DbError> {
        let row = sqlx::query(
            "SELECT status, updated_at, snapshots_pinned_at, snapshots_pinned_by
             FROM runs WHERE id = $1",
        )
        .bind(&run.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        let Some(row) = row else { return Ok(None) };
        let status: String = row.get("status");
        Ok(Some(scarab_engine::SnapshotRetention {
            // The same terminal vocabulary the mark query filters on, so "on the
            // TTL clock" means one thing in both places.
            terminal: matches!(
                status.as_str(),
                "succeeded" | "failed" | "cancelled" | "dead_lettered"
            ),
            settled_at: Timestamp(row.get::<i64, _>("updated_at")),
            pinned_at: row
                .get::<Option<i64>, _>("snapshots_pinned_at")
                .map(Timestamp),
            pinned_by: row.get::<Option<String>, _>("snapshots_pinned_by"),
        }))
    }

    async fn forget_workspace_root(&self, root: &str) -> Result<u32, DbError> {
        // BOTH arms of the mark set (ADR-0056): the step_runs denorm and every
        // attempt's own copy. Clearing one arm only would leave the other still
        // reporting the dead root, so the warning would survive the self-heal.
        let mut cleared = 0u64;
        for sql in [
            "UPDATE step_runs SET output_snapshot = NULL WHERE output_snapshot = $1",
            "UPDATE attempts SET output_snapshot = NULL WHERE output_snapshot = $1",
        ] {
            cleared += sqlx::query(sql)
                .bind(root)
                .execute(self.pool())
                .await
                .map_err(db_err)?
                .rows_affected();
        }
        Ok(cleared as u32)
    }
}
