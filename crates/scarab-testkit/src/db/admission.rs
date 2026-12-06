//! `impl AdmissionStore for InMemoryDb`: concurrency slots, supersede marks
//! and fairness counts.

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::AdmissionStore;
use scarab_engine::{ConcurrencyPolicy, DbError, RunId, RunStatus, Timestamp};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn set_run_concurrency(
        &mut self,
        run: &RunId,
        group: &str,
        policy: ConcurrencyPolicy,
    ) -> Result<(), DbError> {
        self.concurrency
            .insert(run.clone(), (group.to_string(), policy));
        Ok(())
    }

    fn run_concurrency(&self, run: &RunId) -> Result<Option<(String, ConcurrencyPolicy)>, DbError> {
        Ok(self.concurrency.get(run).cloned())
    }

    fn acquire_slot(
        &mut self,
        leader: &LeaderTerm,
        group: &str,
        run: &RunId,
    ) -> Result<Option<RunId>, DbError> {
        self.holds_leader_term(leader)?;
        match self.slots.get(group).cloned() {
            None => {
                self.slots.insert(group.to_string(), run.clone());
                Ok(None)
            }
            Some(h) if &h == run => Ok(None),
            Some(h) => {
                // Reclaim if the current holder has settled (or vanished).
                let terminal = self.runs.get(&h).map(|s| s.is_terminal()).unwrap_or(true);
                if terminal {
                    self.slots.insert(group.to_string(), run.clone());
                    Ok(None)
                } else {
                    Ok(Some(h))
                }
            }
        }
    }

    fn release_slot(&mut self, group: &str, run: &RunId) -> Result<(), DbError> {
        if self.slots.get(group) == Some(run) {
            self.slots.remove(group);
        }
        Ok(())
    }

    fn set_supersede_key(&mut self, run: &RunId, key: &str) -> Result<(), DbError> {
        self.supersede_keys.insert(run.clone(), key.to_string());
        Ok(())
    }

    fn set_run_superseded_by(&mut self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        self.run_superseded_by
            .entry(run.clone())
            .or_insert_with(|| by.clone());
        Ok(())
    }

    fn clear_run_superseded_by(&mut self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        if self.run_superseded_by.get(run) == Some(by) {
            self.run_superseded_by.remove(run);
        }
        Ok(())
    }

    fn superseded_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        if self.poisoned_runs.contains(run) {
            return Err(DbError::Other(format!(
                "injected: run {} is poisoned (admit leg)",
                run.0
            )));
        }
        let Some(key) = self.supersede_keys.get(run) else {
            return Ok(Vec::new());
        };
        let my_created = self.run_created.get(run).copied().unwrap_or(Timestamp(0));
        let mut older: Vec<RunId> = self
            .supersede_keys
            .iter()
            .filter(|(r, k)| *r != run && *k == key)
            .filter(|(r, _)| self.run_created.get(*r).copied().unwrap_or(Timestamp(0)) < my_created)
            .filter(|(r, _)| self.runs.get(*r).map(|s| !s.is_terminal()).unwrap_or(false))
            .map(|(r, _)| r.clone())
            .collect();
        older.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(older)
    }

    fn set_run_scheduling(
        &mut self,
        run: &RunId,
        project: &str,
        priority: i32,
    ) -> Result<(), DbError> {
        self.run_project.insert(run.clone(), project.to_string());
        self.run_priority.insert(run.clone(), priority);
        Ok(())
    }

    fn run_project(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.run_project.get(run).cloned())
    }

    /// Is the Run `r` in `project` (`owner/name`): the owner as written and
    /// the name ignoring ASCII case, as in Postgres.
    fn in_project(&self, r: &RunId, project: &str) -> bool {
        self.run_project.get(r).is_some_and(|p| {
            p.split('/').next() == project.split('/').next() && p.eq_ignore_ascii_case(project)
        })
    }

    fn count_in_flight_runs(&self, project: Option<&str>) -> Result<u32, DbError> {
        let n = self
            .runs
            .iter()
            .filter(|(_, s)| matches!(s, RunStatus::Running | RunStatus::Suspended))
            .filter(|(r, _)| project.is_none_or(|p| self.in_project(r, p)))
            .count();
        Ok(n as u32)
    }

    fn count_running_runs(&self, project: &str) -> Result<u32, DbError> {
        let n = self
            .runs
            .iter()
            .filter(|(_, s)| matches!(s, RunStatus::Running))
            .filter(|(r, _)| self.in_project(r, project))
            .count();
        Ok(n as u32)
    }
}

#[async_trait]
impl AdmissionStore for InMemoryDb {
    async fn set_run_concurrency(
        &self,
        run: &RunId,
        group: &str,
        policy: ConcurrencyPolicy,
    ) -> Result<(), DbError> {
        self.interleave_point("set_run_concurrency").await;
        self.state().set_run_concurrency(run, group, policy)
    }

    async fn run_concurrency(
        &self,
        run: &RunId,
    ) -> Result<Option<(String, ConcurrencyPolicy)>, DbError> {
        self.state().run_concurrency(run)
    }

    async fn acquire_slot(
        &self,
        leader: &LeaderTerm,
        group: &str,
        run: &RunId,
    ) -> Result<Option<RunId>, DbError> {
        self.state().acquire_slot(leader, group, run)
    }

    async fn release_slot(&self, group: &str, run: &RunId) -> Result<(), DbError> {
        self.state().release_slot(group, run)
    }

    async fn set_supersede_key(&self, run: &RunId, key: &str) -> Result<(), DbError> {
        self.state().set_supersede_key(run, key)
    }

    async fn set_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        self.interleave_point("set_run_superseded_by").await;
        self.state().set_run_superseded_by(run, by)
    }

    async fn clear_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        self.state().clear_run_superseded_by(run, by)
    }

    async fn superseded_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        self.state().superseded_by(run)
    }

    async fn set_run_scheduling(
        &self,
        run: &RunId,
        project: &str,
        priority: i32,
    ) -> Result<(), DbError> {
        self.state().set_run_scheduling(run, project, priority)
    }

    async fn run_project(&self, run: &RunId) -> Result<Option<String>, DbError> {
        self.state().run_project(run)
    }

    async fn count_in_flight_runs(&self, project: Option<&str>) -> Result<u32, DbError> {
        self.state().count_in_flight_runs(project)
    }

    async fn count_running_runs(&self, project: &str) -> Result<u32, DbError> {
        self.state().count_running_runs(project)
    }
}
