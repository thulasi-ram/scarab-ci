//! `impl SecretInputStore for InMemoryDb`: the `run_secret_inputs` rows.

use async_trait::async_trait;
use scarab_engine::ports::{
    NewSecretInput, RetentionPeriods, SealedSecretInput, SecretInput, SecretInputStore,
};
use scarab_engine::{DbError, RunId, Timestamp};

use super::{InMemoryDb, InMemoryState};

/// One stored row: what people see, and the sealed value while it is kept.
pub(super) type Row = (String, Option<Vec<u8>>);

impl InMemoryState {
    /// Due and not pinned, with a value left.
    fn holds_due_secret_inputs(&self, run: &RunId, clock: i64, periods: &RetentionPeriods) -> bool {
        self.secret_inputs
            .iter()
            .any(|((r, _), (_, sealed))| *r == run.0 && sealed.is_some())
            && !self.snapshot_pins.contains_key(run)
            && self.files_due(run, clock, periods).is_some()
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
        let mut state = self.state();
        let mut names = std::collections::BTreeSet::new();
        for r in rows {
            let key = (run.0.clone(), r.name.clone());
            if state.secret_inputs.contains_key(&key) || !names.insert(&r.name) {
                return Err(DbError::Conflict);
            }
        }
        for r in rows {
            state.secret_inputs.insert(
                (run.0.clone(), r.name.clone()),
                (r.shown.clone(), Some(r.sealed.clone())),
            );
        }
        Ok(())
    }

    async fn secret_inputs(&self, run: &RunId) -> Result<Vec<SecretInput>, DbError> {
        Ok(self
            .state()
            .secret_inputs
            .iter()
            .filter(|((r, _), _)| *r == run.0)
            .map(|((_, name), (shown, sealed))| SecretInput {
                name: name.clone(),
                shown: shown.clone(),
                stored: sealed.is_some(),
            })
            .collect())
    }

    async fn sealed_secret_inputs(&self, run: &RunId) -> Result<Vec<(String, Vec<u8>)>, DbError> {
        Ok(self
            .state()
            .secret_inputs
            .iter()
            .filter(|((r, _), _)| *r == run.0)
            .filter_map(|((_, name), (_, sealed))| Some((name.clone(), sealed.clone()?)))
            .collect())
    }

    async fn runs_with_due_secret_inputs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError> {
        let clock = now.0.min(self.store_now());
        let state = self.state();
        let runs: std::collections::BTreeSet<&String> =
            state.secret_inputs.keys().map(|(run, _)| run).collect();
        Ok(runs
            .into_iter()
            .map(|run| RunId(run.clone()))
            .filter(|run| state.holds_due_secret_inputs(run, clock, periods))
            .take(limit as usize)
            .collect())
    }

    async fn delete_due_secret_inputs(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<u64, DbError> {
        let clock = now.0.min(self.store_now());
        let mut state = self.state();
        if !state.holds_due_secret_inputs(run, clock, periods) {
            return Ok(0);
        }
        Ok(state
            .secret_inputs
            .iter_mut()
            .filter(|((r, _), _)| *r == run.0)
            .filter_map(|(_, (_, sealed))| sealed.take())
            .count() as u64)
    }

    async fn secret_inputs_not_sealed_with(
        &self,
        seal_prefix: &[u8],
        after: Option<(&RunId, &str)>,
        limit: u32,
    ) -> Result<Vec<SealedSecretInput>, DbError> {
        Ok(self
            .state()
            .secret_inputs
            .iter()
            .filter(|((run, name), _)| {
                after.is_none_or(|(r, n)| (run.as_str(), name.as_str()) > (r.0.as_str(), n))
            })
            .filter_map(|((run, name), (_, sealed))| {
                let sealed = sealed.clone().filter(|s| !s.starts_with(seal_prefix))?;
                Some(SealedSecretInput {
                    run: RunId(run.clone()),
                    name: name.clone(),
                    sealed,
                })
            })
            .take(limit as usize)
            .collect())
    }

    async fn reseal_secret_input(
        &self,
        old: &SealedSecretInput,
        sealed: &[u8],
    ) -> Result<bool, DbError> {
        let mut state = self.state();
        let key = (old.run.0.clone(), old.name.clone());
        Ok(match state.secret_inputs.get_mut(&key) {
            Some((_, Some(stored))) if *stored == old.sealed => {
                *stored = sealed.to_vec();
                true
            }
            _ => false,
        })
    }
}
