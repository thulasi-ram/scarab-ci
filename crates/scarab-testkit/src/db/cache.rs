//! `impl CacheStore for InMemoryDb`: keyed-cache rows and each Run's cache
//! scope.

use async_trait::async_trait;
use scarab_engine::stores::CacheStore;
use scarab_engine::{AttemptId, DbError, RunId, StepId, Timestamp};

use super::InMemoryDb;

#[async_trait]
impl CacheStore for InMemoryDb {
    async fn set_run_cache_scope(
        &self,
        run: &RunId,
        scope: &scarab_engine::CacheScope,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_cache_scope
            .insert(run.clone(), scope.clone());
        Ok(())
    }

    async fn run_cache_scope(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::CacheScope>, DbError> {
        Ok(self.state.lock().unwrap().run_cache_scope.get(run).cloned())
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
        self.state.lock().unwrap().cache_entries.insert(
            (project.to_string(), key.to_string(), dir.to_string()),
            (
                tree_root.to_string(),
                now,
                run.clone(),
                step.clone(),
                attempt.clone(),
            ),
        );
        Ok(())
    }

    async fn cache_lookup(
        &self,
        project: &str,
        key: &str,
    ) -> Result<Vec<(String, String)>, DbError> {
        let st = self.state.lock().unwrap();
        let mut rows: Vec<(String, String)> = st
            .cache_entries
            .iter()
            .filter(|((p, k, _), _)| p == project && k == key)
            .map(|((_, _, dir), (root, ..))| (dir.clone(), root.clone()))
            .collect();
        rows.sort();
        Ok(rows)
    }
}
