//! `impl RetentionStore for InMemoryDb`: the retention sweeps' work lists
//! and deletes, and snapshot pins.

use async_trait::async_trait;
use scarab_engine::ports::{DueFiles, OutboxPrune, RetentionPeriods};
use scarab_engine::stores::RetentionStore;
use scarab_engine::{
    AttemptId, DbError, EventKind, OutboxId, RunId, StepId, Timestamp, REFUSAL_STATUS,
};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn prune_webhook_deliveries(
        &mut self,
        before: Timestamp,
        limit: u32,
        now: i64,
    ) -> Result<u64, DbError> {
        let mut gone: Vec<((String, String), i64)> = self
            .webhook_deliveries
            .iter()
            // A delivery a try holds stays (ADR-0083 §8).
            .filter(|(_, row)| row.at < before.0 && row.try_until.is_none_or(|u| u < now))
            .map(|(k, row)| (k.clone(), row.at))
            .collect();
        gone.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        gone.truncate(limit as usize);
        for ((forge, id), _) in &gone {
            self.webhook_deliveries.remove(&(forge.clone(), id.clone()));
            self.delivery_outcomes
                .retain(|(_, d, _), (f, _)| !(d == id && f == forge));
        }
        Ok(gone.len() as u64)
    }

    /// A Run ended when it was created here, as for the other sweeps. `clock` is
    /// the store's own.
    fn prune_sent_outbox(
        &mut self,
        after: OutboxId,
        until: i64,
        clock: i64,
        limit: u32,
    ) -> OutboxPrune {
        let window: Vec<(OutboxId, i64)> = self
            .outbox
            .iter()
            .filter(|e| e.msg.id.0 > after.0)
            .take(limit as usize)
            .map(|e| (e.msg.id, e.msg.at.0))
            .collect();
        let before = self.outbox.len();
        let (runs, created) = (&self.runs, &self.run_created);
        self.outbox.retain(|e| {
            let due = window.iter().any(|(id, _)| *id == e.msg.id)
                && e.dispatched
                && !e.dead_lettered
                && e.msg.kind != REFUSAL_STATUS
                && runs.get(&e.msg.run).is_some_and(|s| s.is_terminal())
                && created.get(&e.msg.run).is_some_and(|at| at.0 <= until);
            !due
        });
        let goes_on = window.iter().any(|(_, at)| *at <= until || *at > clock);
        let more = window.len() == limit as usize && goes_on;
        OutboxPrune {
            deleted: (before - self.outbox.len()) as u64,
            next: window.last().filter(|_| more).map(|(id, _)| *id),
        }
    }

    /// The files of `run`, with no keys yet, when it has ended and its period of
    /// `periods` is over at `clock`, counted from when it was created here.
    pub(super) fn files_due(
        &self,
        run: &RunId,
        clock: i64,
        periods: &RetentionPeriods,
    ) -> Option<DueFiles> {
        self.runs.get(run).filter(|status| status.is_terminal())?;
        let ended_at = self.run_created.get(run).map_or(0, |at| at.0);
        let ir = self.run_ir.get(run);
        let profile = ir.and_then(|ir| ir["retention_profile"].as_str());
        periods.files_due(profile.map(str::to_string), ended_at, clock)
    }

    /// The Runs of which `holds` is true and that [`Self::files_due`] finds due.
    fn runs_due(
        &self,
        clock: i64,
        periods: &RetentionPeriods,
        limit: u32,
        holds: impl Fn(&RunId) -> bool,
    ) -> Vec<RunId> {
        let mut out: Vec<RunId> = self
            .runs
            .keys()
            .filter(|&run| holds(run) && self.files_due(run, clock, periods).is_some())
            .cloned()
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.truncate(limit as usize);
        out
    }

    fn artifact_runs_due(&self, clock: i64, periods: &RetentionPeriods, limit: u32) -> Vec<RunId> {
        self.runs_due(clock, periods, limit, |run| {
            self.artifacts.keys().any(|(r, _, _, _)| r == run)
        })
    }

    fn log_runs_due(&self, clock: i64, periods: &RetentionPeriods, limit: u32) -> Vec<RunId> {
        self.runs_due(clock, periods, limit, |run| {
            self.logs.keys().any(|(r, _, _)| r == run)
        })
    }

    fn artifacts_due(
        &self,
        run: &RunId,
        clock: i64,
        periods: &RetentionPeriods,
    ) -> Option<DueFiles> {
        let mut files = self.files_due(run, clock, periods)?;
        let of_run = self.artifacts.iter().filter(|((r, _, _, _), _)| r == run);
        files.object_keys = of_run.map(|(_, a)| a.meta.object_key.clone()).collect();
        files.object_keys.sort();
        files.object_keys.dedup();
        Some(files)
    }

    fn delete_artifacts_of_run(&mut self, run: &RunId, object_keys: &[String]) {
        self.artifacts
            .retain(|(r, _, _, _), a| r != run || !object_keys.contains(&a.meta.object_key));
    }

    fn run_settlements(
        &self,
        runs: &[RunId],
    ) -> Result<Vec<scarab_engine::RunSettlement>, DbError> {
        Ok(runs
            .iter()
            .filter_map(|run| {
                let status = *self.runs.get(run)?;
                Some(scarab_engine::RunSettlement {
                    run: run.clone(),
                    status,
                    // The fake tracks only creation time; the retention
                    // sweeps above use it as the settle clock too.
                    settled_at: self.run_created.get(run).copied().unwrap_or(Timestamp(0)),
                })
            })
            .collect())
    }

    fn prune_log_run(
        &mut self,
        run: &RunId,
        now: Timestamp,
        clock: i64,
        periods: &RetentionPeriods,
    ) -> Option<DueFiles> {
        let mut files = self.files_due(run, clock, periods)?;
        let rows = self.logs.iter().filter(|((r, _, _), _)| r == run);
        files.object_keys = rows
            .flat_map(|(_, rows)| rows.iter().filter_map(|row| row.object_key.clone()))
            .collect();
        let keys: Vec<(RunId, StepId, AttemptId)> = self
            .logs
            .keys()
            .filter(|(r, _, _)| r == run)
            .cloned()
            .collect();
        for k in keys {
            self.stream_row(&k, now);
        }
        for unit in self.log_units_of(run) {
            self.stream_row(&unit, now);
        }
        for ((r, _, _), s) in self.log_streams.iter_mut() {
            if r == run {
                s.state = scarab_engine::LogStreamState::Closed;
                s.pruned = true;
            }
        }
        self.log_unit_values.retain(|(r, _, _), _| r != run);
        self.log_units.retain(|(r, _, _), _| r != run);
        self.log_legacy_units.retain(|(r, _, _)| r != run);
        self.logs.retain(|(r, _, _), _| r != run);
        self.log_redeletes.insert(run.clone(), now);
        Some(files)
    }

    fn log_runs_to_redelete(&self, before: Timestamp, limit: u32) -> Result<Vec<RunId>, DbError> {
        let mut out: Vec<RunId> = self
            .log_redeletes
            .iter()
            .filter(|(_, at)| at.0 < before.0)
            .map(|(r, _)| r.clone())
            .collect();
        out.truncate(limit as usize);
        Ok(out)
    }

    /// Every log unit `run` has now: its Attempts, the shared services of its
    /// Takes, and what has a ledger.
    fn log_units_of(&self, run: &RunId) -> Vec<(RunId, StepId, AttemptId)> {
        let attempts = self.steps.iter().flat_map(|((r, step), rec)| {
            rec.attempts
                .iter()
                .map(move |a| (r.clone(), step.clone(), a.id.clone()))
        });
        let services = self.run_services.keys().map(|(r, take, name)| {
            (
                r.clone(),
                StepId(format!("service:{name}")),
                AttemptId(format!("t{take}")),
            )
        });
        attempts
            .chain(services)
            .chain(self.log_units.keys().cloned())
            .chain(self.log_legacy_units.iter().cloned())
            .filter(|(r, _, _)| r == run)
            .collect()
    }

    fn pruned_log_streams(&self, run: &RunId) -> Vec<scarab_engine::LogStreamId> {
        self.log_streams
            .iter()
            .filter(|((r, _, _), s)| r == run && s.pruned)
            .map(|((r, step, attempt), _)| scarab_engine::LogStreamId::new(r, step, attempt))
            .collect()
    }

    fn forget_log_run_redelete(&mut self, run: &RunId) -> Result<(), DbError> {
        self.log_redeletes.remove(run);
        Ok(())
    }

    fn gc_workspace_roots(
        &self,
        terminal_cutoff: Timestamp,
    ) -> Result<Vec<(String, Timestamp)>, DbError> {
        // Third disjunct, matching the Postgres mark query (ADR-0061 s5): a
        // PINNED run's roots are marked unconditionally, so its whole transitive
        // tree survives the sweep.
        let run_live = |run: &RunId| {
            self.runs.get(run).is_some_and(|status| {
                !status.is_terminal()
                    || self.run_created.get(run).copied().unwrap_or(Timestamp(0)).0
                        >= terminal_cutoff.0
                    || self.snapshot_pins.contains_key(run)
            })
        };
        // The pair's second half is the root's RECORDING clock — the sweeper's
        // torn-cold suppression window. The fake keeps no per-row write stamp,
        // so it reports run creation time, the same clock its TTL arm above
        // already uses; earliest wins when several runs share a root, matching
        // the Postgres `MIN` (one old recording proves the flush had time).
        let recorded = |run: &RunId| self.run_created.get(run).copied().unwrap_or(Timestamp(0));
        // Latest denorm roots + EVERY attempt's root (ADR-0056): an old
        // Take's workspace must never race the sweeper.
        let mut roots: std::collections::BTreeMap<String, Timestamp> =
            std::collections::BTreeMap::new();
        let mut note = |root: &String, at: Timestamp| {
            roots
                .entry(root.clone())
                .and_modify(|t| {
                    if at.0 < t.0 {
                        *t = at;
                    }
                })
                .or_insert(at);
        };
        for ((run, _), rec) in &self.steps {
            if let Some(root) = &rec.output {
                if run_live(run) {
                    note(root, recorded(run));
                }
            }
        }
        for ((run, _, _), e) in &self.attempt_evidence {
            if let Some(root) = &e.output {
                if run_live(run) {
                    note(root, recorded(run));
                }
            }
        }
        Ok(roots.into_iter().collect())
    }

    fn pin_run_snapshots(
        &mut self,
        run: &RunId,
        by: Option<&str>,
        at: Timestamp,
        event: &EventKind,
    ) -> Result<bool, DbError> {
        if !self.runs.contains_key(run) {
            return Ok(false);
        }
        self.append_event(event)?;
        self.snapshot_pins
            .insert(run.clone(), (by.map(str::to_string), at));
        Ok(true)
    }

    fn unpin_run_snapshots(&mut self, run: &RunId, event: &EventKind) -> Result<bool, DbError> {
        if !self.runs.contains_key(run) {
            return Ok(false);
        }
        if self.snapshot_pins.contains_key(run) {
            self.append_event(event)?;
            self.snapshot_pins.remove(run);
        }
        Ok(true)
    }

    fn run_snapshot_retention(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::SnapshotRetention>, DbError> {
        let Some(status) = self.runs.get(run).copied() else {
            return Ok(None);
        };
        let pin = self.snapshot_pins.get(run).cloned();
        Ok(Some(scarab_engine::SnapshotRetention {
            terminal: status.is_terminal(),
            // The fake tracks only creation time, and `gc_workspace_roots` above
            // already uses it as the TTL clock — so the two agree here too. The
            // real adapter uses `updated_at` (the settle instant).
            settled_at: self.run_created.get(run).copied().unwrap_or(Timestamp(0)),
            pinned_at: pin.as_ref().map(|(_, at)| *at),
            pinned_by: pin.and_then(|(by, _)| by),
        }))
    }

    fn forget_workspace_root(&mut self, root: &str) -> Result<u32, DbError> {
        let mut cleared = 0u32;
        for rec in self.steps.values_mut() {
            if rec.output.as_deref() == Some(root) {
                rec.output = None;
                cleared += 1;
            }
        }
        for e in self.attempt_evidence.values_mut() {
            if e.output.as_deref() == Some(root) {
                e.output = None;
                cleared += 1;
            }
        }
        Ok(cleared)
    }
}

#[async_trait]
impl RetentionStore for InMemoryDb {
    /// What a test put there: only Postgres takes a request.
    async fn run_file_deletions(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::RunFileDeletion>, DbError> {
        let all = self.file_deletions.lock().unwrap();
        Ok(all.iter().filter(|d| &d.run == run).cloned().collect())
    }

    async fn prune_webhook_deliveries(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<u64, DbError> {
        let now = self.store_now();
        self.state().prune_webhook_deliveries(before, limit, now)
    }

    async fn prune_sent_outbox(
        &self,
        after: OutboxId,
        now: Timestamp,
        kept_ms: i64,
        limit: u32,
    ) -> Result<OutboxPrune, DbError> {
        let clock = self.store_now();
        let until = now.0.min(clock) - kept_ms;
        Ok(self.state().prune_sent_outbox(after, until, clock, limit))
    }

    async fn prunable_artifact_runs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let clock = now.0.min(self.store_now());
        Ok(self.state().artifact_runs_due(clock, periods, limit))
    }

    async fn artifacts_due(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<DueFiles>, DbError> {
        let clock = now.0.min(self.store_now());
        Ok(self.state().artifacts_due(run, clock, periods))
    }

    async fn delete_artifacts_of_run(
        &self,
        run: &RunId,
        object_keys: &[String],
    ) -> Result<(), DbError> {
        self.state().delete_artifacts_of_run(run, object_keys);
        Ok(())
    }

    async fn prunable_log_runs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let clock = now.0.min(self.store_now());
        Ok(self.state().log_runs_due(clock, periods, limit))
    }

    async fn run_settlements(
        &self,
        runs: &[RunId],
    ) -> Result<Vec<scarab_engine::RunSettlement>, DbError> {
        self.state().run_settlements(runs)
    }

    async fn prune_log_run(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<Option<DueFiles>, DbError> {
        let clock = now.0.min(self.store_now());
        Ok(self.state().prune_log_run(run, now, clock, periods))
    }

    async fn log_runs_to_redelete(
        &self,
        before: Timestamp,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        self.state().log_runs_to_redelete(before, limit)
    }

    async fn pruned_log_streams(
        &self,
        run: &RunId,
    ) -> Result<Vec<scarab_engine::LogStreamId>, DbError> {
        Ok(self.state().pruned_log_streams(run))
    }

    /// No older server writes to this store.
    async fn adopt_old_log_prunes(&self, _before: Timestamp, _limit: u32) -> Result<(), DbError> {
        Ok(())
    }

    async fn forget_log_run_redelete(&self, run: &RunId) -> Result<(), DbError> {
        self.state().forget_log_run_redelete(run)
    }

    async fn gc_workspace_roots(
        &self,
        terminal_cutoff: Timestamp,
    ) -> Result<Vec<(String, Timestamp)>, DbError> {
        self.state().gc_workspace_roots(terminal_cutoff)
    }

    async fn pin_run_snapshots(
        &self,
        run: &RunId,
        by: Option<&str>,
        at: Timestamp,
        event: &EventKind,
    ) -> Result<bool, DbError> {
        self.state().pin_run_snapshots(run, by, at, event)
    }

    async fn unpin_run_snapshots(&self, run: &RunId, event: &EventKind) -> Result<bool, DbError> {
        self.state().unpin_run_snapshots(run, event)
    }

    async fn run_snapshot_retention(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::SnapshotRetention>, DbError> {
        self.state().run_snapshot_retention(run)
    }

    async fn forget_workspace_root(&self, root: &str) -> Result<u32, DbError> {
        self.state().forget_workspace_root(root)
    }
}
