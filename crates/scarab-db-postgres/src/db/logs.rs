//! `impl LogStore for PostgresDb`: the log index, stream states and unit
//! ledgers.

use scarab_engine::stores::LogStore;

use crate::*;

#[async_trait]
impl LogStore for PostgresDb {
    async fn append_log_row(
        &self,
        stream: &scarab_engine::LogStreamId,
        row: &scarab_engine::NewLogRow,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<LogChunkMeta, scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        let mut tx = self.begin_bounded().await?;
        let r = sqlx::query(
            "SELECT outcome, out_seq, out_offset, out_gen FROM scarab_append_log_row(
               $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        )
        .bind(&stream.run.0)
        .bind(&stream.step.0)
        .bind(&stream.attempt.0)
        .bind(writer.lease.as_str())
        .bind(&writer.owner)
        .bind(writer.term)
        .bind(row.kind.as_str())
        .bind(row.reason.map(|r| r.as_str()))
        .bind(row.body.as_ref().map(|b| b.object_key.clone()))
        .bind(row.body.as_ref().map_or(0, |b| b.len as i64))
        .bind(row.body.as_ref().map(|b| b.sha256.clone()))
        .bind(row.values_gen)
        .bind(row.then.map(|s| s.as_str()))
        .bind(now.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let outcome: String = r.get("outcome");
        let refused = match outcome.as_str() {
            "ok" => None,
            "not_writer" => Some(LogAppendError::NotWriter),
            "closed" => Some(LogAppendError::Closed),
            "no_ledger" => Some(LogAppendError::NoLedger),
            "ledger_purged" => Some(LogAppendError::LedgerPurged),
            "values_changed" => Some(LogAppendError::ValuesChanged {
                gen: r.get::<Option<i64>, _>("out_gen").unwrap_or(0),
            }),
            other => Some(LogAppendError::Db(DbError::Other(format!(
                "unknown append outcome {other:?}"
            )))),
        };
        if let Some(e) = refused {
            // Nothing was written; end the transaction.
            let _ = tx.rollback().await;
            return Err(e);
        }
        let seq = r.get::<Option<i64>, _>("out_seq").unwrap_or(0) as u64;
        let byte_offset = r.get::<Option<i64>, _>("out_offset").unwrap_or(0) as u64;
        tx.commit().await.map_err(db_err)?;
        Ok(LogChunkMeta {
            seq,
            byte_offset,
            len: row.body.as_ref().map_or(0, |b| b.len),
            object_key: row.body.as_ref().map(|b| b.object_key.clone()),
            kind: row.kind,
            reason: row.reason,
            digest: row.body.as_ref().map(|b| b.sha256.clone()),
        })
    }

    async fn set_log_stream_state(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        state: scarab_engine::LogStreamState,
        now: Timestamp,
    ) -> Result<(), scarab_engine::LogAppendError> {
        let mut tx = self.begin_stream_fenced(stream, writer, now).await?;
        sqlx::query(
            "UPDATE log_streams SET state = $4, updated_at = $5
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&stream.run.0)
        .bind(&stream.step.0)
        .bind(&stream.attempt.0)
        .bind(state.as_str())
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn start_log_final_budget(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<i64, scarab_engine::LogAppendError> {
        let mut tx = self.begin_stream_fenced(stream, writer, now).await?;
        let r = sqlx::query(
            "UPDATE log_streams SET final_since = COALESCE(final_since, $4)
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
             RETURNING final_since",
        )
        .bind(&stream.run.0)
        .bind(&stream.step.0)
        .bind(&stream.attempt.0)
        .bind(now.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(r.get::<i64, _>("final_since"))
    }

    async fn log_stream_row(
        &self,
        stream: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogStreamRow>, DbError> {
        let r = sqlx::query(
            "SELECT next_seq, byte_len, part_start_seq, state, pruned, final_since
             FROM log_streams WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&stream.run.0)
        .bind(&stream.step.0)
        .bind(&stream.attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        r.map(|r| log_stream_row(&r)).transpose()
    }

    async fn log_chunks_from(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        from_seq: u64,
    ) -> Result<Vec<LogChunkMeta>, DbError> {
        // A range scan on the primary key (run_id, step_id, attempt_id, seq).
        let rows = sqlx::query(
            "SELECT seq, byte_offset, len, object_key, kind, reason, digest FROM log_chunks
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND seq >= $4
             ORDER BY seq",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(i64::try_from(from_seq).unwrap_or(i64::MAX))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.iter().map(log_chunk_row).collect())
    }

    async fn write_log_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
        handle: Option<&str>,
        expected_gen: i64,
        sealed: Option<&[u8]>,
        now: Timestamp,
    ) -> Result<i64, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query(
            "INSERT INTO log_units (run_id, step_id, attempt_id, handle, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (run_id, step_id, attempt_id)
             DO UPDATE SET handle = COALESCE(EXCLUDED.handle, log_units.handle)",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(handle)
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let r = sqlx::query(
            "SELECT gen, purged FROM log_units
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 FOR UPDATE",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let gen: i64 = r.get("gen");
        if r.get::<bool, _>("purged") {
            return Err(DbError::Conflict);
        }
        let Some(sealed) = sealed else {
            tx.commit().await.map_err(db_err)?;
            return Ok(gen);
        };
        if gen != expected_gen {
            return Err(DbError::Conflict);
        }
        let next = gen + 1;
        sqlx::query(
            "INSERT INTO log_unit_values (run_id, step_id, attempt_id, gen, sealed, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(next)
        .bind(sealed)
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        // A new generation holds tokens no revocation has seen: the unit is
        // not revoked until they are (a launch that lost the race with the
        // Attempt's end, on a replica that no longer drives the Run).
        sqlx::query(
            "UPDATE log_units SET gen = $4, revoke_attempted_at = NULL
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(next)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(next)
    }

    async fn log_unit_ledger(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogLedgerRows>, DbError> {
        // One statement, one snapshot: the row and its generations agree.
        let rows = sqlx::query(
            "SELECT u.gen, u.handle, u.started_at, u.settled_at, u.revoke_attempted_at,
                    u.purged, u.created_at AS unit_created_at, u.stream_count,
                    u.revoke_failures, u.revoke_retry_at,
                    v.gen AS value_gen, v.sealed, v.created_at, v.revoked_at
             FROM log_units u
             LEFT JOIN log_unit_values v
               ON v.run_id = u.run_id AND v.step_id = u.step_id AND v.attempt_id = u.attempt_id
             WHERE u.run_id = $1 AND u.step_id = $2 AND u.attempt_id = $3
             ORDER BY v.gen",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let unit_row = log_unit_row(first);
        let generations = rows
            .iter()
            .filter_map(|r| {
                Some(scarab_engine::SealedGeneration {
                    gen: r.get::<Option<i64>, _>("value_gen")?,
                    sealed: r.get::<Option<Vec<u8>>, _>("sealed")?,
                    created_at: r.get::<Option<i64>, _>("created_at")?,
                    revoked_at: r.get::<Option<i64>, _>("revoked_at"),
                })
            })
            .collect();
        Ok(Some(scarab_engine::LogLedgerRows {
            unit: unit_row,
            generations,
        }))
    }

    async fn log_unit_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<scarab_engine::LogStreamId>, DbError> {
        let r = sqlx::query(
            "SELECT run_id, step_id, attempt_id FROM log_units WHERE handle = $1
             ORDER BY created_at DESC, run_id DESC, step_id DESC, attempt_id DESC LIMIT 1",
        )
        .bind(handle)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(r.map(|r| log_unit_id(&r)))
    }

    async fn mark_log_unit_started(
        &self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE log_units SET started_at = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND started_at IS NULL",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(at.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn count_log_values_not_sealed_with(&self, seal_prefix: &[u8]) -> Result<u64, DbError> {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM log_unit_values
             WHERE substring(sealed FROM 1 FOR $2) IS DISTINCT FROM $1",
        )
        .bind(seal_prefix)
        .bind(seal_prefix.len() as i32)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(n as u64)
    }

    async fn mark_log_generation_revoked(
        &self,
        unit: &scarab_engine::LogStreamId,
        gen: i64,
        at: Timestamp,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE log_unit_values SET revoked_at = COALESCE(revoked_at, $5)
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND gen = $4",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(gen)
        .bind(at.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn record_log_unit_revoke_failure(
        &self,
        unit: &scarab_engine::LogStreamId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        // The wait doubles from LEDGER_REVOKE_BACKOFF_MS with each failure
        // (`ledger_revoke_backoff_ms`), up to the maximum.
        sqlx::query(
            "UPDATE log_units SET
               revoke_failures = revoke_failures + 1,
               revoke_retry_at = $4 + LEAST(
                 $5 * power(2, LEAST(revoke_failures, 16))::bigint, $6)
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(now.0)
        .bind(scarab_engine::LEDGER_REVOKE_BACKOFF_MS)
        .bind(scarab_engine::LEDGER_REVOKE_BACKOFF_MAX_MS)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn mark_log_unit_revoked(
        &self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // Only while every generation is marked revoked, compared with the
        // row's own `gen`: a generation inserted since the caller read the
        // ledger keeps the unit unmarked, also when its insert commits while
        // this statement waits for the row (the re-check reads the row's new
        // `gen`, and the count is from this statement's snapshot).
        sqlx::query(
            "UPDATE log_units u SET revoke_attempted_at = COALESCE(u.revoke_attempted_at, $4)
             WHERE u.run_id = $1 AND u.step_id = $2 AND u.attempt_id = $3
               AND u.gen = (SELECT count(*) FROM log_unit_values v
                            WHERE v.run_id = u.run_id AND v.step_id = u.step_id
                              AND v.attempt_id = u.attempt_id AND v.revoked_at IS NOT NULL)",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(at.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn settle_log_units(&self, now: Timestamp) -> Result<u64, DbError> {
        let r = sqlx::query(&format!(
            "UPDATE log_units u SET settled_at = $1
             WHERE u.settled_at IS NULL AND (
               EXISTS (SELECT 1 FROM runs r WHERE r.id = u.run_id
                         AND r.status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered'))
               OR EXISTS (SELECT 1 FROM attempts a
                          WHERE a.run_id = u.run_id AND a.step_id = u.step_id
                            AND a.attempt_id = u.attempt_id AND NOT {ATTEMPT_IS_RUNNING})
               OR EXISTS (SELECT 1 FROM run_services s
                          WHERE s.run_id = u.run_id AND 'service:' || s.name = u.step_id
                            AND 't' || s.take = u.attempt_id
                            AND s.status IN ('torn-down', 'failed'))
             )"
        ))
        .bind(now.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(r.rows_affected())
    }

    async fn purge_log_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
        through_gen: i64,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        // The row lock orders this against `write_log_unit`, which takes it
        // too: a generation it commits first moves `gen`, and one it tries
        // after finds the unit purged.
        let gen: Option<i64> = sqlx::query_scalar(
            "SELECT gen FROM log_units
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND NOT purged
             FOR UPDATE",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        if gen != Some(through_gen) {
            return Ok(false);
        }
        sqlx::query(
            "DELETE FROM log_unit_values
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND gen <= $4",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(through_gen)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        sqlx::query(
            "UPDATE log_units SET purged = true
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    async fn set_log_unit_stream_count(
        &self,
        unit: &scarab_engine::LogStreamId,
        count: i32,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE log_units SET stream_count = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .bind(count)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn log_unit_streams_all_terminal(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<bool, DbError> {
        let r = sqlx::query(&format!(
            "SELECT {TERMINAL_STREAMS} >= u.stream_count AND NOT EXISTS (
                      SELECT 1 FROM log_streams s
                      WHERE s.run_id = u.run_id AND s.attempt_id = u.attempt_id
                        AND s.state = 'open' AND {STREAM_OF_UNIT}) AS done
             FROM log_units u
             WHERE u.run_id = $1 AND u.step_id = $2 AND u.attempt_id = $3"
        ))
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(r.is_some_and(|r| r.get::<bool, _>("done")))
    }

    async fn log_units_to_purge(
        &self,
        now: Timestamp,
        hard_cap_ms: i64,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PurgeCandidate>, DbError> {
        let rows = sqlx::query(&format!(
            "WITH c AS (
               SELECT u.*,
                 (SELECT min(v.created_at) FROM log_unit_values v
                   WHERE v.run_id = u.run_id AND v.step_id = u.step_id
                     AND v.attempt_id = u.attempt_id) AS oldest,
                 (EXISTS (SELECT 1 FROM attempts a
                            WHERE a.run_id = u.run_id AND a.step_id = u.step_id
                              AND a.attempt_id = u.attempt_id AND {ATTEMPT_IS_RUNNING})
                  OR EXISTS (SELECT 1 FROM run_services s
                            WHERE s.run_id = u.run_id AND 'service:' || s.name = u.step_id
                              AND 't' || s.take = u.attempt_id
                              AND s.status NOT IN ('torn-down', 'failed')))
                 AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.id = u.run_id
                   AND r.status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered'))
                 AS running,
                 (SELECT r.updated_at FROM runs r WHERE r.id = u.run_id
                   AND r.status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered'))
                 AS run_ended
               FROM log_units u WHERE NOT u.purged
             )
             SELECT run_id, step_id, attempt_id, gen, handle, started_at, settled_at,
                    revoke_attempted_at, purged, created_at, stream_count,
                    revoke_failures, revoke_retry_at,
                    (NOT running AND oldest IS NOT NULL AND oldest < $1 - $2) AS past_cap
             FROM c
             WHERE ((settled_at IS NOT NULL AND settled_at < $1 - $3)
                    OR (run_ended IS NOT NULL AND run_ended < $1 - $3)
                    OR (NOT running AND oldest IS NOT NULL AND oldest < $1 - $2))
               AND (revoke_retry_at IS NULL OR revoke_retry_at <= $1
                    OR (NOT running AND oldest IS NOT NULL AND oldest < $1 - $2))
             ORDER BY COALESCE(settled_at, 0), run_id, step_id, attempt_id
             LIMIT $4"
        ))
        .bind(now.0)
        .bind(hard_cap_ms)
        .bind(scarab_engine::LEDGER_SETTLED_KEEP_MS)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .iter()
            .map(|r| scarab_engine::PurgeCandidate {
                unit: log_unit_id(r),
                row: log_unit_row(r),
                past_cap: r.get::<bool, _>("past_cap"),
            })
            .collect())
    }

    async fn pending_final_reads(
        &self,
        now: Timestamp,
        cursor: &scarab_engine::PendingReadCursor,
        limit: u32,
    ) -> Result<scarab_engine::PendingReads, DbError> {
        let key = |c: &Option<scarab_engine::LogStreamId>| {
            c.as_ref()
                .map_or((String::new(), String::new(), String::new()), |k| {
                    (k.run.0.clone(), k.step.0.clone(), k.attempt.0.clone())
                })
        };
        let read = |r: &sqlx::postgres::PgRow, has_ledger: bool| scarab_engine::PendingFinalRead {
            unit: log_unit_id(r),
            handle: r.get::<Option<String>, _>("handle"),
            has_ledger,
            started: r.get::<bool, _>("started"),
            stream_count: r.get::<i32, _>("stream_count"),
        };
        let mut out = scarab_engine::PendingReads::default();

        // Units with a ledger: settled, not purged, run not pruned, fewer
        // than `stream_count` terminal streams.
        let (r0, s0, a0) = key(&cursor.ledger);
        let rows = sqlx::query(&format!(
            "SELECT u.run_id, u.step_id, u.attempt_id,
                    COALESCE(u.handle, a.handle) AS handle,
                    (u.started_at IS NOT NULL) AS started, u.stream_count
             FROM log_units u
             LEFT JOIN attempts a ON a.run_id = u.run_id AND a.step_id = u.step_id
                                 AND a.attempt_id = u.attempt_id
             WHERE u.settled_at IS NOT NULL AND NOT u.purged
               AND (u.run_id, u.step_id, u.attempt_id) > ($1, $2, $3)
               AND {TERMINAL_STREAMS} < u.stream_count
               AND NOT EXISTS (SELECT 1 FROM log_prune_pending p WHERE p.run_id = u.run_id)
             ORDER BY u.run_id, u.step_id, u.attempt_id
             LIMIT $4"
        ))
        .bind(&r0)
        .bind(&s0)
        .bind(&a0)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        out.next.ledger = (rows.len() as u32 >= limit)
            .then(|| rows.last().map(log_unit_id))
            .flatten();
        out.reads.extend(rows.iter().map(|r| read(r, true)));

        // Units running when the ledger was added, no longer running.
        let (r0, s0, a0) = key(&cursor.legacy);
        let rows = sqlx::query(
            "SELECT l.run_id, l.step_id, l.attempt_id,
                    COALESCE(a.handle, sv.handle) AS handle, 1 AS stream_count,
                    (a.execution_started_at IS NOT NULL OR sv.handle IS NOT NULL
                     OR EXISTS (SELECT 1 FROM log_chunks c WHERE c.run_id = l.run_id
                                  AND c.step_id = l.step_id AND c.attempt_id = l.attempt_id))
                    AS started
             FROM log_legacy_units l
             LEFT JOIN attempts a ON a.run_id = l.run_id AND a.step_id = l.step_id
                                 AND a.attempt_id = l.attempt_id
             LEFT JOIN run_services sv ON sv.run_id = l.run_id
                                      AND 'service:' || sv.name = l.step_id
                                      AND 't' || sv.take = l.attempt_id
             WHERE (l.run_id, l.step_id, l.attempt_id) > ($1, $2, $3)
               AND NOT EXISTS (SELECT 1 FROM log_units u WHERE u.run_id = l.run_id
                                 AND u.step_id = l.step_id AND u.attempt_id = l.attempt_id)
               AND NOT EXISTS (SELECT 1 FROM log_prune_pending p WHERE p.run_id = l.run_id)
               AND (EXISTS (SELECT 1 FROM runs r WHERE r.id = l.run_id
                              AND r.status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered'))
                    OR (a.run_id IS NOT NULL
                        AND NOT (a.outcome = 'running' OR (a.outcome IS NULL AND a.failure IS NULL)))
                    OR (sv.run_id IS NOT NULL AND sv.status IN ('torn-down', 'failed'))
                    OR (a.run_id IS NULL AND sv.run_id IS NULL))
             ORDER BY l.run_id, l.step_id, l.attempt_id
             LIMIT $4",
        )
        .bind(&r0)
        .bind(&s0)
        .bind(&a0)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        out.next.legacy = (rows.len() as u32 >= limit)
            .then(|| rows.last().map(log_unit_id))
            .flatten();
        out.reads.extend(rows.iter().map(|r| read(r, false)));

        // Step attempts claimed since the epoch (less the clock allowance)
        // and within the window, with no ledger: through the
        // `attempts (started_at)` index (0100).
        let (at0, (r0, s0, a0)) = match &cursor.recent {
            Some((at, k)) => (*at, key(&Some(k.clone()))),
            None => (i64::MIN, key(&None)),
        };
        let rows = sqlx::query(&format!(
            "SELECT a.run_id, a.step_id, a.attempt_id, a.handle, a.started_at, 1 AS stream_count,
                    (a.execution_started_at IS NOT NULL OR EXISTS (
                       SELECT 1 FROM log_chunks c WHERE c.run_id = a.run_id
                         AND c.step_id = a.step_id AND c.attempt_id = a.attempt_id))
                    AS started
             FROM attempts a
             LEFT JOIN log_streams s ON s.run_id = a.run_id AND s.step_id = a.step_id
                                    AND s.attempt_id = a.attempt_id
             WHERE a.started_at >= GREATEST(
                     (SELECT at FROM log_store_epoch WHERE id = 1) - $5, $6 - $7)
               AND (a.started_at, a.run_id, a.step_id, a.attempt_id) > ($8, $1, $2, $3)
               AND NOT {ATTEMPT_IS_RUNNING}
               AND (s.state IS NULL OR s.state = 'open')
               AND NOT EXISTS (SELECT 1 FROM log_units u WHERE u.run_id = a.run_id
                                 AND u.step_id = a.step_id AND u.attempt_id = a.attempt_id)
               AND NOT EXISTS (SELECT 1 FROM log_legacy_units l WHERE l.run_id = a.run_id
                                 AND l.step_id = a.step_id AND l.attempt_id = a.attempt_id)
               AND NOT EXISTS (SELECT 1 FROM log_prune_pending p WHERE p.run_id = a.run_id)
             ORDER BY a.started_at, a.run_id, a.step_id, a.attempt_id
             LIMIT $4"
        ))
        .bind(&r0)
        .bind(&s0)
        .bind(&a0)
        .bind(i64::from(limit))
        .bind(scarab_engine::PENDING_EPOCH_SKEW_MS)
        .bind(now.0)
        .bind(scarab_engine::PENDING_RECENT_WINDOW_MS)
        .bind(at0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        out.next.recent = (rows.len() as u32 >= limit)
            .then(|| {
                rows.last()
                    .map(|r| (r.get::<i64, _>("started_at"), log_unit_id(r)))
            })
            .flatten();
        out.reads.extend(rows.iter().map(|r| read(r, false)));
        Ok(out)
    }

    async fn forget_log_legacy_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<(), DbError> {
        sqlx::query(
            "DELETE FROM log_legacy_units WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&unit.run.0)
        .bind(&unit.step.0)
        .bind(&unit.attempt.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
