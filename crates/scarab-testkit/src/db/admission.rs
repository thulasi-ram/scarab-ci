//! `impl AdmissionStore for InMemoryDb`: concurrency slots, supersede marks
//! and fairness counts.

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::AdmissionStore;
use scarab_engine::{ConcurrencyPolicy, DbError, RunId, RunStatus, Timestamp};

use super::{holds_leader_term, InMemoryDb};

#[async_trait]
impl AdmissionStore for InMemoryDb {
    async fn set_run_concurrency(
        &self,
        run: &RunId,
        group: &str,
        policy: ConcurrencyPolicy,
    ) -> Result<(), DbError> {
        self.interleave_point("set_run_concurrency").await;
        self.state
            .lock()
            .unwrap()
            .concurrency
            .insert(run.clone(), (group.to_string(), policy));
        Ok(())
    }

    async fn run_concurrency(
        &self,
        run: &RunId,
    ) -> Result<Option<(String, ConcurrencyPolicy)>, DbError> {
        Ok(self.state.lock().unwrap().concurrency.get(run).cloned())
    }

    async fn acquire_slot(
        &self,
        leader: &LeaderTerm,
        group: &str,
        run: &RunId,
    ) -> Result<Option<RunId>, DbError> {
        let mut st = self.state.lock().unwrap();
        holds_leader_term(&st, leader)?;
        match st.slots.get(group).cloned() {
            None => {
                st.slots.insert(group.to_string(), run.clone());
                Ok(None)
            }
            Some(h) if &h == run => Ok(None),
            Some(h) => {
                // Reclaim if the current holder has settled (or vanished).
                let terminal = st.runs.get(&h).map(|s| s.is_terminal()).unwrap_or(true);
                if terminal {
                    st.slots.insert(group.to_string(), run.clone());
                    Ok(None)
                } else {
                    Ok(Some(h))
                }
            }
        }
    }

    async fn release_slot(&self, group: &str, run: &RunId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if st.slots.get(group) == Some(run) {
            st.slots.remove(group);
        }
        Ok(())
    }

    async fn set_supersede_key(&self, run: &RunId, key: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .supersede_keys
            .insert(run.clone(), key.to_string());
        Ok(())
    }

    async fn set_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        self.interleave_point("set_run_superseded_by").await;
        self.state
            .lock()
            .unwrap()
            .run_superseded_by
            .entry(run.clone())
            .or_insert_with(|| by.clone());
        Ok(())
    }

    async fn clear_run_superseded_by(&self, run: &RunId, by: &RunId) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if st.run_superseded_by.get(run) == Some(by) {
            st.run_superseded_by.remove(run);
        }
        Ok(())
    }

    async fn superseded_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        if st.poisoned_runs.contains(run) {
            return Err(DbError::Other(format!(
                "injected: run {} is poisoned (admit leg)",
                run.0
            )));
        }
        let Some(key) = st.supersede_keys.get(run) else {
            return Ok(Vec::new());
        };
        let my_created = st.run_created.get(run).copied().unwrap_or(Timestamp(0));
        let mut older: Vec<RunId> = st
            .supersede_keys
            .iter()
            .filter(|(r, k)| *r != run && *k == key)
            .filter(|(r, _)| st.run_created.get(*r).copied().unwrap_or(Timestamp(0)) < my_created)
            .filter(|(r, _)| st.runs.get(*r).map(|s| !s.is_terminal()).unwrap_or(false))
            .map(|(r, _)| r.clone())
            .collect();
        older.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(older)
    }

    async fn set_run_scheduling(
        &self,
        run: &RunId,
        project: &str,
        priority: i32,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        st.run_project.insert(run.clone(), project.to_string());
        st.run_priority.insert(run.clone(), priority);
        Ok(())
    }

    async fn run_project(&self, run: &RunId) -> Result<Option<String>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st.run_project.get(run).cloned())
    }

    async fn count_in_flight_runs(&self, project: Option<&str>) -> Result<u32, DbError> {
        let st = self.state.lock().unwrap();
        let n = st
            .runs
            .iter()
            .filter(|(_, s)| matches!(s, RunStatus::Running | RunStatus::Suspended))
            .filter(|(r, _)| {
                project.is_none_or(|p| st.run_project.get(*r).map(String::as_str) == Some(p))
            })
            .count();
        Ok(n as u32)
    }

    async fn count_running_runs(&self, project: &str) -> Result<u32, DbError> {
        let st = self.state.lock().unwrap();
        let n = st
            .runs
            .iter()
            .filter(|(_, s)| matches!(s, RunStatus::Running))
            .filter(|(r, _)| st.run_project.get(*r).map(String::as_str) == Some(project))
            .count();
        Ok(n as u32)
    }
}
