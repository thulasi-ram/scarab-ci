//! `impl AdmissionStore for InMemoryDb`: concurrency slots, supersede marks
//! and fairness counts.

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::AdmissionStore;
use scarab_engine::{
    ConcurrencyPolicy, DbError, ReplacedWhile, RunId, RunStatus, StepId, Timestamp,
};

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

    /// Whether `holder` keeps the slot it holds, as Postgres decides it.
    fn keeps_slot(&self, holder: &RunId) -> bool {
        match self.runs.get(holder) {
            None => false,
            Some(status) if !status.is_terminal() => true,
            Some(_) => {
                self.concurrency
                    .get(holder)
                    .is_none_or(|(_, policy)| policy.keeps_slot_for_step_pods())
                    && self.outbox.iter().any(|e| {
                        &e.msg.run == holder
                            && scarab_engine::STEP_TEARDOWNS.contains(&e.msg.kind.as_str())
                            && !e.dispatched
                            && !e.dead_lettered
                    })
            }
        }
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
            Some(h) if self.keeps_slot(&h) => Ok(Some(h)),
            Some(_) => {
                self.slots.insert(group.to_string(), run.clone());
                Ok(None)
            }
        }
    }

    fn release_slot(&mut self, group: &str, run: &RunId) -> Result<(), DbError> {
        if self.slots.get(group) == Some(run) && !self.keeps_slot(run) {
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
            self.run_replaced_while.remove(run);
        }
        Ok(())
    }

    fn set_run_commit_points(
        &mut self,
        run: &RunId,
        points: &[StepId],
        arrived_at: Option<Timestamp>,
    ) -> Result<(), DbError> {
        self.run_commit_points.insert(run.clone(), points.to_vec());
        // `None`: when the Run was created, this store's clock.
        if let Some(at) = arrived_at {
            self.run_arrived_at.insert(run.clone(), at);
        }
        Ok(())
    }

    fn run_commit_points(&self, run: &RunId) -> Result<Option<Vec<StepId>>, DbError> {
        Ok(self.run_commit_points.get(run).cloned())
    }

    /// As Postgres, by Environment name alone, and no Environment refuses:
    /// this store keeps no Environments.
    fn replaceable_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        let Some((group, ConcurrencyPolicy::ReplaceWaiting)) = self.concurrency.get(run) else {
            return Ok(Vec::new());
        };
        let created = |r: &RunId| self.run_created.get(r).copied().unwrap_or(Timestamp(0));
        let order = |r: &RunId| {
            let at = created(r);
            (self.run_arrived_at.get(r).copied().unwrap_or(at), at)
        };
        let environment = |r: &RunId| self.run_deploy.get(r).map(|d| d.environment.clone());
        let reopened = |r: &RunId| self.run_reopen_generations.get(r).is_some_and(|g| *g > 0);
        let mut older: Vec<RunId> = self
            .concurrency
            .iter()
            .filter(|(r, (g, p))| {
                *r != run && g == group && *p == ConcurrencyPolicy::ReplaceWaiting
            })
            .filter(|(r, _)| order(r) < order(run))
            .filter(|(r, _)| self.runs.get(*r).is_some_and(|s| !s.is_terminal()))
            .filter(|(r, _)| !reopened(r) && environment(r) == environment(run))
            .filter(|(r, _)| {
                self.deploy_runs.contains_key(*r) == self.deploy_runs.contains_key(run)
            })
            .map(|(r, _)| r.clone())
            .collect();
        older.sort_by(|a, b| order(a).cmp(&order(b)).then_with(|| a.0.cmp(&b.0)));
        Ok(older)
    }

    fn mark_run_replaced(
        &mut self,
        run: &RunId,
        by: &RunId,
        stage: Option<ReplacedWhile>,
    ) -> Result<(), DbError> {
        if self.runs.get(run).is_some_and(|s| !s.is_terminal()) {
            self.run_superseded_by.insert(run.clone(), by.clone());
            match stage {
                Some(stage) => self.run_replaced_while.insert(run.clone(), stage),
                None => self.run_replaced_while.remove(run),
            };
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

    async fn set_run_commit_points(
        &self,
        run: &RunId,
        points: &[StepId],
        arrived_at: Option<Timestamp>,
    ) -> Result<(), DbError> {
        self.state().set_run_commit_points(run, points, arrived_at)
    }

    async fn run_commit_points(&self, run: &RunId) -> Result<Option<Vec<StepId>>, DbError> {
        self.state().run_commit_points(run)
    }

    async fn replaceable_by(&self, run: &RunId) -> Result<Vec<RunId>, DbError> {
        self.state().replaceable_by(run)
    }

    async fn mark_run_replaced(
        &self,
        run: &RunId,
        by: &RunId,
        stage: Option<ReplacedWhile>,
    ) -> Result<(), DbError> {
        self.state().mark_run_replaced(run, by, stage)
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
