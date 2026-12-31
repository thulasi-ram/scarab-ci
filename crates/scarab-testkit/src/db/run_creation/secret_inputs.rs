//! `impl SecretInputStore for InMemoryDb`: the `run_secret_inputs` rows, which
//! a dispatch writes once the Run's first row exists.

use std::collections::BTreeSet;

use async_trait::async_trait;
use scarab_engine::ports::{
    NewSecretInput, RetentionPeriods, SealedSecretInput, SecretInput, SecretInputStore,
};
use scarab_engine::{DbError, RunId, Timestamp};

use crate::db::{InMemoryDb, InMemoryState};

/// One stored row: what people see, and the sealed value while it is kept.
pub(in crate::db) struct SecretInputRow {
    shown: String,
    sealed: Option<Vec<u8>>,
}

impl InMemoryState {
    fn insert_secret_inputs(
        &mut self,
        run: &RunId,
        rows: &[NewSecretInput],
    ) -> Result<(), DbError> {
        let mut names = BTreeSet::new();
        for r in rows {
            let key = (run.0.clone(), r.name.clone());
            if self.secret_inputs.contains_key(&key) || !names.insert(&r.name) {
                return Err(DbError::Conflict);
            }
        }
        for r in rows {
            let row = SecretInputRow {
                shown: r.shown.clone(),
                sealed: Some(r.sealed.clone()),
            };
            self.secret_inputs
                .insert((run.0.clone(), r.name.clone()), row);
        }
        Ok(())
    }

    /// The rows of `run`, with their names, by name.
    fn secret_inputs_of<'a>(
        &'a self,
        run: &'a RunId,
    ) -> impl Iterator<Item = (&'a String, &'a SecretInputRow)> {
        self.secret_inputs
            .iter()
            .filter(|((r, _), _)| *r == run.0)
            .map(|((_, name), row)| (name, row))
    }

    /// With a value left, and due and not pinned, or never fully created.
    fn holds_due_secret_inputs(&self, run: &RunId, clock: i64, periods: &RetentionPeriods) -> bool {
        self.secret_inputs_of(run).any(|(_, r)| r.sealed.is_some())
            && (self.ended_while_created(run)
                || !self.snapshot_pins.contains_key(run)
                    && self.files_due(run, clock, periods).is_some())
    }

    fn runs_with_due_secret_inputs(
        &self,
        clock: i64,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Vec<RunId> {
        let runs: BTreeSet<&String> = self.secret_inputs.keys().map(|(run, _)| run).collect();
        runs.into_iter()
            .map(|run| RunId(run.clone()))
            .filter(|run| self.holds_due_secret_inputs(run, clock, periods))
            .take(limit as usize)
            .collect()
    }

    fn delete_due_secret_inputs(
        &mut self,
        run: &RunId,
        clock: i64,
        periods: &RetentionPeriods,
    ) -> u64 {
        if !self.holds_due_secret_inputs(run, clock, periods) {
            return 0;
        }
        let rows = self.secret_inputs.iter_mut();
        rows.filter(|((r, _), _)| *r == run.0)
            .filter_map(|(_, row)| row.sealed.take())
            .count() as u64
    }

    fn secret_inputs_not_sealed_with(
        &self,
        seal_prefix: &[u8],
        after: Option<(&RunId, &str)>,
        limit: u32,
    ) -> Vec<SealedSecretInput> {
        self.secret_inputs
            .iter()
            .filter(|((run, name), _)| {
                after.is_none_or(|(r, n)| (run.as_str(), name.as_str()) > (r.0.as_str(), n))
            })
            .filter_map(|((run, name), row)| {
                let sealed = row.sealed.clone().filter(|s| !s.starts_with(seal_prefix))?;
                Some(SealedSecretInput {
                    run: RunId(run.clone()),
                    name: name.clone(),
                    sealed,
                })
            })
            .take(limit as usize)
            .collect()
    }

    /// Whether the row still held the value `old` has.
    fn reseal_secret_input(&mut self, old: &SealedSecretInput, sealed: &[u8]) -> bool {
        let key = (old.run.0.clone(), old.name.clone());
        let held = self.secret_inputs.get_mut(&key);
        match held.filter(|row| row.sealed.as_deref() == Some(&old.sealed)) {
            Some(row) => {
                row.sealed = Some(sealed.to_vec());
                true
            }
            None => false,
        }
    }
}

#[async_trait]
impl SecretInputStore for InMemoryDb {
    async fn insert_secret_inputs(
        &self,
        run: &RunId,
        rows: &[NewSecretInput],
        _now: Timestamp,
    ) -> Result<(), DbError> {
        self.state().insert_secret_inputs(run, rows)
    }

    async fn secret_inputs(&self, run: &RunId) -> Result<Vec<SecretInput>, DbError> {
        let state = self.state();
        let rows = state.secret_inputs_of(run);
        Ok(rows
            .map(|(name, row)| SecretInput {
                name: name.clone(),
                shown: row.shown.clone(),
                stored: row.sealed.is_some(),
            })
            .collect())
    }

    async fn sealed_secret_inputs(&self, run: &RunId) -> Result<Vec<(String, Vec<u8>)>, DbError> {
        let state = self.state();
        let rows = state.secret_inputs_of(run);
        Ok(rows
            .filter_map(|(name, row)| Some((name.clone(), row.sealed.clone()?)))
            .collect())
    }

    async fn runs_with_due_secret_inputs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let clock = now.0.min(self.store_now());
        Ok(self
            .state()
            .runs_with_due_secret_inputs(clock, periods, limit))
    }

    async fn delete_due_secret_inputs(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<u64, DbError> {
        let clock = now.0.min(self.store_now());
        Ok(self.state().delete_due_secret_inputs(run, clock, periods))
    }

    async fn secret_inputs_not_sealed_with(
        &self,
        seal_prefix: &[u8],
        after: Option<(&RunId, &str)>,
        limit: u32,
    ) -> Result<Vec<SealedSecretInput>, DbError> {
        Ok(self
            .state()
            .secret_inputs_not_sealed_with(seal_prefix, after, limit))
    }

    async fn reseal_secret_input(
        &self,
        old: &SealedSecretInput,
        sealed: &[u8],
    ) -> Result<bool, DbError> {
        Ok(self.state().reseal_secret_input(old, sealed))
    }
}
