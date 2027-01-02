//! `impl LogStore for InMemoryDb`: the log index, stream states and unit
//! ledgers.

use async_trait::async_trait;
use scarab_engine::stores::LogStore;
use scarab_engine::{AttemptId, DbError, LogChunkMeta, RunId, StepId, Timestamp};

use super::{log_key, InMemoryDb, InMemoryState};

impl InMemoryState {
    fn append_log_row(
        &mut self,
        stream: &scarab_engine::LogStreamId,
        row: &scarab_engine::NewLogRow,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<LogChunkMeta, scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        if self.holds_leader_term(&writer.fence(stream)).is_err() {
            return Err(LogAppendError::NotWriter);
        }
        let key = log_key(stream);
        let Some(s) = self.open_stream_row(&key, now) else {
            return Err(LogAppendError::Closed);
        };
        if s.state != scarab_engine::LogStreamState::Open {
            return Err(LogAppendError::Closed);
        }
        if row.kind == scarab_engine::LogRowKind::Output {
            let unit = stream.unit();
            match self.log_units.get(&log_key(&unit)) {
                None => return Err(LogAppendError::NoLedger),
                Some(u) if u.purged => return Err(LogAppendError::LedgerPurged),
                Some(u) if row.values_gen != Some(u.gen) => {
                    return Err(LogAppendError::ValuesChanged { gen: u.gen })
                }
                Some(_) => {}
            }
        }
        let meta = LogChunkMeta {
            seq: s.next_seq,
            byte_offset: s.byte_len,
            len: row.body.as_ref().map_or(0, |b| b.len),
            object_key: row.body.as_ref().map(|b| b.object_key.clone()),
            kind: row.kind,
            reason: row.reason,
            digest: row.body.as_ref().map(|b| b.sha256.clone()),
        };
        let chunks = self.logs.entry(key.clone()).or_default();
        if chunks.iter().any(|c| c.seq == meta.seq) {
            return Err(LogAppendError::Db(DbError::Other(format!(
                "log row {} exists",
                meta.seq
            ))));
        }
        chunks.push(meta.clone());
        let s = self.log_streams.get_mut(&key).expect("created above");
        s.next_seq += 1;
        s.byte_len += meta.len;
        if row.kind == scarab_engine::LogRowKind::SourceRestarted {
            s.part_start_seq = s.next_seq;
        }
        if let Some(then) = row.then {
            s.state = then;
        }
        Ok(meta)
    }

    fn set_log_stream_state(
        &mut self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        state: scarab_engine::LogStreamState,
        now: Timestamp,
    ) -> Result<(), scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        if self.holds_leader_term(&writer.fence(stream)).is_err() {
            return Err(LogAppendError::NotWriter);
        }
        let key = log_key(stream);
        let Some(s) = self.open_stream_row(&key, now) else {
            return Err(LogAppendError::Closed);
        };
        if s.state != scarab_engine::LogStreamState::Open {
            return Err(LogAppendError::Closed);
        }
        self.log_streams.get_mut(&key).expect("created above").state = state;
        Ok(())
    }

    fn start_log_final_budget(
        &mut self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<i64, scarab_engine::LogAppendError> {
        use scarab_engine::LogAppendError;
        if self.holds_leader_term(&writer.fence(stream)).is_err() {
            return Err(LogAppendError::NotWriter);
        }
        let key = log_key(stream);
        let Some(s) = self.open_stream_row(&key, now) else {
            return Err(LogAppendError::Closed);
        };
        if s.state != scarab_engine::LogStreamState::Open {
            return Err(LogAppendError::Closed);
        }
        let s = self.log_streams.get_mut(&key).expect("created above");
        Ok(*s.final_since.get_or_insert(now.0))
    }

    fn log_stream_row(
        &self,
        stream: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogStreamRow>, DbError> {
        Ok(self.log_streams.get(&log_key(stream)).cloned())
    }

    fn log_chunks_from(
        &mut self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        from_seq: u64,
    ) -> Result<Vec<LogChunkMeta>, DbError> {
        Ok(self
            .logs
            .get(&(run.clone(), step.clone(), attempt.clone()))
            .map(|chunks| {
                chunks
                    .iter()
                    .filter(|c| c.seq >= from_seq)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default())
    }

    fn write_log_unit(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        handle: Option<&str>,
        expected_gen: i64,
        sealed: Option<&[u8]>,
        now: Timestamp,
    ) -> Result<i64, DbError> {
        let key = log_key(unit);
        let u = self
            .log_units
            .entry(key.clone())
            .or_insert_with(|| scarab_engine::LogUnitRow {
                gen: 0,
                handle: None,
                started_at: None,
                settled_at: None,
                revoke_attempted_at: None,
                purged: false,
                created_at: now.0,
                stream_count: 1,
                revoke_failures: 0,
                revoke_retry_at: None,
            });
        if let Some(h) = handle {
            u.handle = Some(h.to_string());
        }
        if u.purged {
            return Err(DbError::Conflict);
        }
        let Some(sealed) = sealed else {
            return Ok(u.gen);
        };
        if u.gen != expected_gen {
            return Err(DbError::Conflict);
        }
        u.gen += 1;
        // A new generation holds tokens no revocation has seen.
        u.revoke_attempted_at = None;
        let gen = u.gen;
        self.log_unit_values
            .entry(key)
            .or_default()
            .push(scarab_engine::SealedGeneration {
                gen,
                sealed: sealed.to_vec(),
                created_at: now.0,
                revoked_at: None,
            });
        Ok(gen)
    }

    fn log_unit_ledger(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogLedgerRows>, DbError> {
        let key = log_key(unit);
        Ok(self
            .log_units
            .get(&key)
            .map(|u| scarab_engine::LogLedgerRows {
                unit: u.clone(),
                generations: self.log_unit_values.get(&key).cloned().unwrap_or_default(),
            }))
    }

    fn log_unit_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<scarab_engine::LogStreamId>, DbError> {
        // The newest row, as Postgres orders it.
        let found = self
            .log_units
            .iter()
            .filter(|(_, u)| u.handle.as_deref() == Some(handle))
            .max_by(|(ka, a), (kb, b)| {
                (a.created_at, &ka.0 .0, &ka.1 .0, &ka.2 .0).cmp(&(
                    b.created_at,
                    &kb.0 .0,
                    &kb.1 .0,
                    &kb.2 .0,
                ))
            })
            .map(|(k, _)| k);
        Ok(found.map(|(r, s, a)| scarab_engine::LogStreamId::new(r, s, a)))
    }

    fn mark_log_unit_started(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        if let Some(u) = self.log_units.get_mut(&log_key(unit)) {
            u.started_at.get_or_insert(at.0);
        }
        Ok(())
    }

    fn count_log_values_not_sealed_with(&self, seal_prefix: &[u8]) -> Result<u64, DbError> {
        Ok(self
            .log_unit_values
            .values()
            .flatten()
            .filter(|g| !g.sealed.starts_with(seal_prefix))
            .count() as u64)
    }

    fn mark_log_generation_revoked(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        gen: i64,
        at: Timestamp,
    ) -> Result<(), DbError> {
        if let Some(g) = self
            .log_unit_values
            .get_mut(&log_key(unit))
            .and_then(|gens| gens.iter_mut().find(|g| g.gen == gen))
        {
            g.revoked_at.get_or_insert(at.0);
        }
        Ok(())
    }

    fn record_log_unit_revoke_failure(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        if let Some(u) = self.log_units.get_mut(&log_key(unit)) {
            u.revoke_failures += 1;
            u.revoke_retry_at =
                Some(now.0 + scarab_engine::ledger_revoke_backoff_ms(u.revoke_failures));
        }
        Ok(())
    }

    fn mark_log_unit_revoked(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // Only while every generation is marked revoked (as Postgres).
        let key = log_key(unit);
        let revoked = self.log_unit_values.get(&key).map_or(0, |gens| {
            gens.iter().filter(|g| g.revoked_at.is_some()).count()
        });
        if let Some(u) = self.log_units.get_mut(&key) {
            if u.gen == revoked as i64 {
                u.revoke_attempted_at.get_or_insert(at.0);
            }
        }
        Ok(())
    }

    fn settle_log_units(&mut self, now: Timestamp) -> Result<u64, DbError> {
        let settled: Vec<(RunId, StepId, AttemptId)> = self
            .log_units
            .iter()
            .filter(|(k, u)| u.settled_at.is_none() && !self.unit_running(k))
            .map(|(k, _)| k.clone())
            .collect();
        for k in &settled {
            self.log_units.get_mut(k).expect("listed above").settled_at = Some(now.0);
        }
        Ok(settled.len() as u64)
    }

    fn purge_log_unit(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        through_gen: i64,
    ) -> Result<bool, DbError> {
        let key = log_key(unit);
        // Only at the generation the caller decided on (as Postgres).
        match self.log_units.get_mut(&key) {
            Some(u) if !u.purged && u.gen == through_gen => u.purged = true,
            _ => return Ok(false),
        }
        self.log_unit_values.remove(&key);
        Ok(true)
    }

    fn set_log_unit_stream_count(
        &mut self,
        unit: &scarab_engine::LogStreamId,
        count: i32,
    ) -> Result<(), DbError> {
        if let Some(u) = self.log_units.get_mut(&log_key(unit)) {
            u.stream_count = count;
        }
        Ok(())
    }

    fn log_unit_streams_all_terminal(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<bool, DbError> {
        let Some(u) = self.log_units.get(&log_key(unit)) else {
            return Ok(false);
        };
        let (terminal, open) = self.unit_streams(&log_key(unit));
        Ok(terminal >= u.stream_count as usize && open == 0)
    }

    fn log_units_to_purge(
        &self,
        now: Timestamp,
        hard_cap_ms: i64,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PurgeCandidate>, DbError> {
        let keep = scarab_engine::LEDGER_SETTLED_KEEP_MS;
        let mut out = Vec::new();
        for (k, u) in &self.log_units {
            if u.purged {
                continue;
            }
            let running = self.unit_running(k);
            let oldest = self
                .log_unit_values
                .get(k)
                .and_then(|g| g.iter().map(|g| g.created_at).min());
            let past_cap = !running && oldest.is_some_and(|o| o < now.0 - hard_cap_ms);
            let run_ended = self.runs.get(&k.0).filter(|s| s.is_terminal()).map(|_| {
                self.run_created
                    .get(&k.0)
                    .copied()
                    .unwrap_or(Timestamp(0))
                    .0
            });
            let due = u.settled_at.is_some_and(|s| s < now.0 - keep)
                || run_ended.is_some_and(|e| e < now.0 - keep)
                || past_cap;
            let backing_off = u.revoke_retry_at.is_some_and(|at| at > now.0);
            if due && (!backing_off || past_cap) {
                out.push(scarab_engine::PurgeCandidate {
                    unit: scarab_engine::LogStreamId::new(&k.0, &k.1, &k.2),
                    row: u.clone(),
                    past_cap,
                });
            }
        }
        // Oldest first, as Postgres orders them.
        out.sort_by(|a, b| {
            (
                a.row.settled_at.unwrap_or(0),
                &a.unit.run.0,
                &a.unit.step.0,
                &a.unit.attempt.0,
            )
                .cmp(&(
                    b.row.settled_at.unwrap_or(0),
                    &b.unit.run.0,
                    &b.unit.step.0,
                    &b.unit.attempt.0,
                ))
        });
        out.truncate(limit as usize);
        Ok(out)
    }

    fn pending_final_reads(
        &mut self,
        now: Timestamp,
        cursor: &scarab_engine::PendingReadCursor,
        limit: u32,
    ) -> Result<scarab_engine::PendingReads, DbError> {
        type Key = (RunId, StepId, AttemptId);
        let after = |k: &Key, c: &Option<scarab_engine::LogStreamId>| {
            c.as_ref()
                .is_none_or(|c| (&k.0 .0, &k.1 .0, &k.2 .0) > (&c.run.0, &c.step.0, &c.attempt.0))
        };
        let id = |k: &Key| scarab_engine::LogStreamId::new(&k.0, &k.1, &k.2);
        let open = |k: &Key| {
            self.log_streams
                .get(k)
                .is_none_or(|s| s.state == scarab_engine::LogStreamState::Open)
        };
        let has_chunks = |k: &Key| self.logs.get(k).is_some_and(|c| !c.is_empty());
        let mut out = scarab_engine::PendingReads::default();

        let mut ledger: Vec<(&Key, &scarab_engine::LogUnitRow)> = self
            .log_units
            .iter()
            .filter(|(k, u)| {
                u.settled_at.is_some()
                    && !u.purged
                    && after(k, &cursor.ledger)
                    && self.unit_streams(k).0 < u.stream_count as usize
                    && !self.log_unit_pruned(k)
            })
            .collect();
        ledger.sort_by(|a, b| {
            (&a.0 .0 .0, &a.0 .1 .0, &a.0 .2 .0).cmp(&(&b.0 .0 .0, &b.0 .1 .0, &b.0 .2 .0))
        });
        ledger.truncate(limit as usize);
        out.next.ledger = (ledger.len() as u32 >= limit)
            .then(|| ledger.last().map(|(k, _)| id(k)))
            .flatten();
        for (k, u) in ledger {
            out.reads.push(scarab_engine::PendingFinalRead {
                unit: id(k),
                handle: u
                    .handle
                    .clone()
                    .or_else(|| self.attempt_handles.get(k).cloned()),
                has_ledger: true,
                started: u.started_at.is_some(),
                stream_count: u.stream_count,
            });
        }

        let mut legacy: Vec<&Key> = self
            .log_legacy_units
            .iter()
            .filter(|k| {
                after(k, &cursor.legacy)
                    && !self.log_units.contains_key(*k)
                    && !self.log_unit_pruned(k)
                    && !self.unit_running(k)
            })
            .collect();
        legacy.sort_by(|a, b| (&a.0 .0, &a.1 .0, &a.2 .0).cmp(&(&b.0 .0, &b.1 .0, &b.2 .0)));
        legacy.truncate(limit as usize);
        out.next.legacy = (legacy.len() as u32 >= limit)
            .then(|| legacy.last().map(|k| id(k)))
            .flatten();
        for k in legacy {
            out.reads.push(scarab_engine::PendingFinalRead {
                unit: id(k),
                handle: self.attempt_handles.get(k).cloned(),
                has_ledger: false,
                started: self.attempt_execution_started.contains_key(k) || has_chunks(k),
                stream_count: 1,
            });
        }

        let floor = (self.log_store_epoch - scarab_engine::PENDING_EPOCH_SKEW_MS)
            .max(now.0 - scarab_engine::PENDING_RECENT_WINDOW_MS);
        let mut recent: Vec<(i64, Key)> = Vec::new();
        for ((run, step), rec) in &self.steps {
            for a in &rec.attempts {
                let k = (run.clone(), step.clone(), a.id.clone());
                let at = a.started_at.0;
                let past = cursor.recent.as_ref().is_none_or(|(c_at, c)| {
                    (at, &run.0, &step.0, &a.id.0) > (*c_at, &c.run.0, &c.step.0, &c.attempt.0)
                });
                if at >= floor
                    && past
                    && a.outcome != scarab_engine::AttemptOutcome::Running
                    && open(&k)
                    && !self.log_units.contains_key(&k)
                    && !self.log_legacy_units.contains(&k)
                    && !self.log_unit_pruned(&k)
                {
                    recent.push((at, k));
                }
            }
        }
        recent.sort_by(|a, b| {
            (a.0, &a.1 .0 .0, &a.1 .1 .0, &a.1 .2 .0)
                .cmp(&(b.0, &b.1 .0 .0, &b.1 .1 .0, &b.1 .2 .0))
        });
        recent.truncate(limit as usize);
        out.next.recent = (recent.len() as u32 >= limit)
            .then(|| recent.last().map(|(at, k)| (*at, id(k))))
            .flatten();
        for (_, k) in &recent {
            out.reads.push(scarab_engine::PendingFinalRead {
                unit: id(k),
                handle: self.attempt_handles.get(k).cloned(),
                has_ledger: false,
                started: self.attempt_execution_started.contains_key(k) || has_chunks(k),
                stream_count: 1,
            });
        }
        Ok(out)
    }

    fn forget_log_legacy_unit(&mut self, unit: &scarab_engine::LogStreamId) -> Result<(), DbError> {
        self.log_legacy_units.remove(&log_key(unit));
        Ok(())
    }
}

#[async_trait]
impl LogStore for InMemoryDb {
    async fn append_log_row(
        &self,
        stream: &scarab_engine::LogStreamId,
        row: &scarab_engine::NewLogRow,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<LogChunkMeta, scarab_engine::LogAppendError> {
        self.state().append_log_row(stream, row, writer, now)
    }

    async fn set_log_stream_state(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        state: scarab_engine::LogStreamState,
        now: Timestamp,
    ) -> Result<(), scarab_engine::LogAppendError> {
        self.state()
            .set_log_stream_state(stream, writer, state, now)
    }

    async fn start_log_final_budget(
        &self,
        stream: &scarab_engine::LogStreamId,
        writer: &scarab_engine::LogWriter,
        now: Timestamp,
    ) -> Result<i64, scarab_engine::LogAppendError> {
        self.state().start_log_final_budget(stream, writer, now)
    }

    async fn log_stream_row(
        &self,
        stream: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogStreamRow>, DbError> {
        self.state().log_stream_row(stream)
    }

    async fn log_chunks_from(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        from_seq: u64,
    ) -> Result<Vec<LogChunkMeta>, DbError> {
        self.state().log_chunks_from(run, step, attempt, from_seq)
    }

    async fn write_log_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
        handle: Option<&str>,
        expected_gen: i64,
        sealed: Option<&[u8]>,
        now: Timestamp,
    ) -> Result<i64, DbError> {
        self.state()
            .write_log_unit(unit, handle, expected_gen, sealed, now)
    }

    async fn log_unit_ledger(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<Option<scarab_engine::LogLedgerRows>, DbError> {
        self.state().log_unit_ledger(unit)
    }

    async fn log_unit_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<scarab_engine::LogStreamId>, DbError> {
        self.state().log_unit_by_handle(handle)
    }

    async fn mark_log_unit_started(
        &self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.state().mark_log_unit_started(unit, at)
    }

    async fn count_log_values_not_sealed_with(&self, seal_prefix: &[u8]) -> Result<u64, DbError> {
        self.state().count_log_values_not_sealed_with(seal_prefix)
    }

    async fn mark_log_generation_revoked(
        &self,
        unit: &scarab_engine::LogStreamId,
        gen: i64,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.state().mark_log_generation_revoked(unit, gen, at)
    }

    async fn record_log_unit_revoke_failure(
        &self,
        unit: &scarab_engine::LogStreamId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        self.state().record_log_unit_revoke_failure(unit, now)
    }

    async fn mark_log_unit_revoked(
        &self,
        unit: &scarab_engine::LogStreamId,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.state().mark_log_unit_revoked(unit, at)
    }

    async fn settle_log_units(&self, now: Timestamp) -> Result<u64, DbError> {
        self.state().settle_log_units(now)
    }

    async fn purge_log_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
        through_gen: i64,
    ) -> Result<bool, DbError> {
        self.state().purge_log_unit(unit, through_gen)
    }

    async fn set_log_unit_stream_count(
        &self,
        unit: &scarab_engine::LogStreamId,
        count: i32,
    ) -> Result<(), DbError> {
        self.state().set_log_unit_stream_count(unit, count)
    }

    async fn log_unit_streams_all_terminal(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<bool, DbError> {
        self.state().log_unit_streams_all_terminal(unit)
    }

    async fn log_units_to_purge(
        &self,
        now: Timestamp,
        hard_cap_ms: i64,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PurgeCandidate>, DbError> {
        self.state().log_units_to_purge(now, hard_cap_ms, limit)
    }

    async fn pending_final_reads(
        &self,
        now: Timestamp,
        cursor: &scarab_engine::PendingReadCursor,
        limit: u32,
    ) -> Result<scarab_engine::PendingReads, DbError> {
        self.state().pending_final_reads(now, cursor, limit)
    }

    async fn forget_log_legacy_unit(
        &self,
        unit: &scarab_engine::LogStreamId,
    ) -> Result<(), DbError> {
        self.state().forget_log_legacy_unit(unit)
    }
}

impl InMemoryState {
    /// The stream's `log_streams` row, created from its stored rows when
    /// missing (as the Postgres append function does). `None`: it is missing
    /// and the log of its unit was pruned, so no stream row is made.
    fn open_stream_row(
        &mut self,
        key: &(RunId, StepId, AttemptId),
        now: Timestamp,
    ) -> Option<scarab_engine::LogStreamRow> {
        if let Some(s) = self.log_streams.get(key) {
            return Some(s.clone());
        }
        let unit = log_key(&scarab_engine::LogStreamId::new(&key.0, &key.1, &key.2).unit());
        if self.log_unit_pruned(&unit) {
            return None;
        }
        Some(self.stream_row(key, now))
    }

    /// Whether the log of the unit `k` was pruned.
    fn log_unit_pruned(&self, k: &(RunId, StepId, AttemptId)) -> bool {
        self.log_streams.get(k).is_some_and(|s| s.pruned)
    }

    /// How many streams of the unit `k` (its main stream and its sidecar
    /// streams) have a row that is terminal, and how many one that is open.
    fn unit_streams(&self, k: &(RunId, StepId, AttemptId)) -> (usize, usize) {
        let sidecar = format!("{}::service-", k.1 .0);
        let mut out = (0, 0);
        for ((r, s, a), row) in &self.log_streams {
            if r == &k.0 && a == &k.2 && (s == &k.1 || s.0.starts_with(&sidecar)) {
                if row.state == scarab_engine::LogStreamState::Open {
                    out.1 += 1;
                } else {
                    out.0 += 1;
                }
            }
        }
        out
    }

    /// Whether a unit is still running in the store: its run is not terminal,
    /// and its step attempt has no outcome, or its shared service is live.
    fn unit_running(&self, k: &(RunId, StepId, AttemptId)) -> bool {
        if self.runs.get(&k.0).is_some_and(|s| s.is_terminal()) {
            return false;
        }
        if let Some(name) = k.1 .0.strip_prefix("service:") {
            let take = k.2 .0.strip_prefix('t').and_then(|t| t.parse::<i64>().ok());
            return take.is_some_and(|take| {
                self.run_services
                    .get(&(k.0.clone(), take, name.to_string()))
                    .is_some_and(|(status, _, _)| !status.is_terminal())
            });
        }
        self.steps
            .get(&(k.0.clone(), k.1.clone()))
            .and_then(|rec| rec.attempts.iter().find(|a| a.id == k.2))
            .is_some_and(|a| a.outcome == scarab_engine::AttemptOutcome::Running)
    }
}
