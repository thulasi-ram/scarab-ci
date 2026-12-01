//! `impl CacheStore for InMemoryDb`: keyed-cache rows and each Run's cache
//! scope.

use async_trait::async_trait;
use scarab_engine::stores::CacheStore;
use scarab_engine::{AttemptId, DbError, RunId, StepId, Timestamp};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn set_run_cache_scope(&mut self, run: &RunId, scope: &scarab_engine::CacheScope) {
        self.run_cache_scope.insert(run.clone(), scope.clone());
    }

    fn run_cache_scope(&self, run: &RunId) -> Option<scarab_engine::CacheScope> {
        self.run_cache_scope.get(run).cloned()
    }

    #[allow(clippy::too_many_arguments)]
    fn cache_record(
        &mut self,
        project: &str,
        key: &str,
        dir: &str,
        tree_root: &str,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        now: Timestamp,
    ) {
        self.cache_entries.insert(
            (project.to_string(), key.to_string(), dir.to_string()),
            (
                tree_root.to_string(),
                now,
                run.clone(),
                step.clone(),
                attempt.clone(),
            ),
        );
    }

    fn cache_lookup(&self, project: &str, key: &str) -> Vec<(String, String)> {
        let mut rows: Vec<(String, String)> = self
            .cache_entries
            .iter()
            .filter(|((p, k, _), _)| p == project && k == key)
            .map(|((_, _, dir), (root, ..))| (dir.clone(), root.clone()))
            .collect();
        rows.sort();
        rows
    }
}

#[async_trait]
impl CacheStore for InMemoryDb {
    async fn set_run_cache_scope(
        &self,
        run: &RunId,
        scope: &scarab_engine::CacheScope,
    ) -> Result<(), DbError> {
        self.state().set_run_cache_scope(run, scope);
        Ok(())
    }

    async fn run_cache_scope(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::CacheScope>, DbError> {
        Ok(self.state().run_cache_scope(run))
    }

    async fn cache_record(
        &self,
        project: &str,
        key: &str,
        dir: &str,
        tree_root: &str,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        now: Timestamp,
    ) -> Result<(), DbError> {
        self.state()
            .cache_record(project, key, dir, tree_root, run, step, attempt, now);
        Ok(())
    }

    async fn cache_lookup(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Vec<(String, String)>, DbError> {
        Ok(self.state().cache_lookup(project, key))
    }
}
