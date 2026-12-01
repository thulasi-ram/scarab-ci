//! `impl RunStore for InMemoryDb`: Run status, transitions, lists and
//! shared services.

use std::collections::HashMap;

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::RunStore;
use scarab_engine::{
    DbError, EventKind, OutboxMessage, RunId, RunService, RunStatus, RunSummary, ServiceStatus,
    StepId, StepStatus, Timestamp,
};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn create_run_service(
        &mut self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        at: Timestamp,
    ) -> Result<(), DbError> {
        // Idempotent on {run, take, name}: an existing row is left untouched.
        self.holds_leader_term_if(leader)?;
        self.run_services
            .entry((run.clone(), take, name.to_string()))
            .or_insert((ServiceStatus::Starting, None, at));
        Ok(())
    }

    fn set_run_service(
        &mut self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        status: ServiceStatus,
        handle: Option<&str>,
    ) -> Result<(), DbError> {
        self.holds_leader_term_if(leader)?;
        if let Some(rec) = self
            .run_services
            .get_mut(&(run.clone(), take, name.to_string()))
        {
            rec.0 = status;
            // Preserve an already-recorded handle if this update carries none.
            if let Some(h) = handle {
                rec.1 = Some(h.to_string());
            }
        }
        Ok(())
    }

    fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError> {
        let mut out: Vec<RunService> = self
            .run_services
            .iter()
            .filter(|((r, _, _), _)| r == run)
            .map(|((r, take, name), (status, handle, created))| RunService {
                run: r.clone(),
                take: *take,
                name: name.clone(),
                status: *status,
                handle: handle.clone(),
                created_at: *created,
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.take.cmp(&b.take)));
        Ok(out)
    }

    fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        Ok(self.runs.get(run).copied())
    }

    fn run_reopen_generation(&self, run: &RunId) -> Result<u64, DbError> {
        Ok(self.run_reopen_generations.get(run).copied().unwrap_or(0))
    }

    fn active_runs(&self) -> Result<Vec<RunId>, DbError> {
        let mut out: Vec<RunId> = self
            .runs
            .iter()
            .filter(|(r, s)| !s.is_terminal() && !self.creating.contains(*r))
            .map(|(r, _)| r.clone())
            .collect();
        // Priority desc, then creation order, then id — matches the adapter so
        // admission hands capacity to higher-priority runs first.
        out.sort_by(|a, b| {
            let pa = self.run_priority.get(a).copied().unwrap_or(0);
            let pb = self.run_priority.get(b).copied().unwrap_or(0);
            let ca = self.run_created.get(a).copied().unwrap_or(Timestamp(0));
            let cb = self.run_created.get(b).copied().unwrap_or(Timestamp(0));
            pb.cmp(&pa).then(ca.cmp(&cb)).then(a.0.cmp(&b.0))
        });
        Ok(out)
    }

    fn list_runs(&self, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let mut out: Vec<RunSummary> = self
            .runs
            .iter()
            .map(|(run, status)| self.run_summary(run, *status))
            .collect();
        // Newest first, then id — matches the adapter's ORDER BY.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    fn list_runs_for_org(&self, org: &str, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let mut out: Vec<RunSummary> = self
            .runs
            .iter()
            .filter(|(run, _)| self.run_tenant.get(*run).is_some_and(|(o, _)| o == org))
            .map(|(run, status)| self.run_summary(run, *status))
            .collect();
        // Newest first, then id — matches the adapter's ORDER BY.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    fn list_runs_for_tenant(
        &mut self,
        org: &str,
        project: &str,
        filter: &scarab_engine::RunListFilter,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        let want = (org.to_string(), project.to_string());
        let mut out: Vec<RunSummary> = self
            .runs
            .iter()
            .filter(|(run, _)| self.run_tenant.get(*run) == Some(&want))
            .map(|(run, status)| self.run_summary(run, *status))
            .filter(|s| {
                filter
                    .environment
                    .as_ref()
                    .is_none_or(|e| s.environment.as_ref() == Some(e))
                    && filter.deploy.is_none_or(|d| s.deploy == d)
            })
            .collect();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    fn projects_with_runs_in(&self, org: &str, environment: &str) -> Result<Vec<String>, DbError> {
        let mut projects: Vec<String> = self
            .run_deploy
            .values()
            .filter(|d| d.org == org && d.environment == environment)
            .map(|d| d.project.clone())
            .collect();
        projects.sort();
        projects.dedup();
        Ok(projects)
    }

    fn record_transition(
        &mut self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<(), DbError> {
        // A run first seen here is assumed `Pending`; the recorded `from` must
        // match the current status or the transition is a stale/duplicate write
        // (e.g. a crashed worker re-driving) and is rejected as a conflict.
        let current = self.runs.get(run).copied().unwrap_or(RunStatus::Pending);
        if current != from {
            return Err(DbError::Conflict);
        }
        self.runs.insert(run.clone(), to);
        self.bump_reopen_generation(run, from);
        Ok(())
    }

    fn commit_run_transition(
        &mut self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
        generation: u64,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        // One lock = the Postgres transaction: every check (including the
        // leader fence and the crash injector) runs before the first mutation.
        self.holds_leader_term_if(leader)?;
        let current = self.runs.get(run).copied().unwrap_or(RunStatus::Pending);
        // The Postgres CAS's generation guard: a run reopened since the
        // caller read `generation` is a miss, never an ABA hit.
        let current_generation = self.run_reopen_generations.get(run).copied().unwrap_or(0);
        if current != from || current_generation != generation {
            return Err(DbError::Conflict);
        }
        self.take_event_append_failure(events)?;
        self.runs.insert(run.clone(), to);
        self.bump_reopen_generation(run, from);
        self.events.extend(events.iter().cloned());
        for msg in outbox {
            self.enqueue_outbox(msg);
        }
        Ok(())
    }

    fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError> {
        let mut counts: HashMap<String, u64> = HashMap::new();
        for status in self.runs.values() {
            *counts
                .entry(format!("{status:?}").to_lowercase())
                .or_default() += 1;
        }
        let mut out: Vec<_> = counts.into_iter().collect();
        out.sort();
        Ok(out)
    }
}

#[async_trait]
impl RunStore for InMemoryDb {
    async fn create_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        at: Timestamp,
    ) -> Result<(), DbError> {
        self.state().create_run_service(leader, run, take, name, at)
    }

    async fn set_run_service(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        status: ServiceStatus,
        handle: Option<&str>,
    ) -> Result<(), DbError> {
        self.state()
            .set_run_service(leader, run, take, name, status, handle)
    }

    async fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError> {
        self.state().run_services(run)
    }

    async fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        self.state().run_status(run)
    }

    async fn run_reopen_generation(&self, run: &RunId) -> Result<u64, DbError> {
        self.state().run_reopen_generation(run)
    }

    async fn active_runs(&self) -> Result<Vec<RunId>, DbError> {
        self.state().active_runs()
    }

    async fn list_runs(&self, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        self.state().list_runs(limit)
    }

    async fn list_runs_for_org(&self, org: &str, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        self.state().list_runs_for_org(org, limit)
    }

    async fn list_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        filter: &scarab_engine::RunListFilter,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        self.state()
            .list_runs_for_tenant(org, project, filter, limit)
    }

    async fn projects_with_runs_in(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<String>, DbError> {
        self.state().projects_with_runs_in(org, environment)
    }

    async fn record_transition(
        &self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<(), DbError> {
        self.state().record_transition(run, from, to)
    }

    async fn commit_run_transition(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
        generation: u64,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        self.state()
            .commit_run_transition(leader, run, from, to, generation, events, outbox)
    }

    async fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError> {
        self.state().run_status_counts()
    }
}

impl InMemoryState {
    /// [`holds_leader_term`](Self::holds_leader_term) when the write is a leader's; a no-op otherwise.
    fn holds_leader_term_if(&self, leader: Option<&LeaderTerm>) -> Result<(), DbError> {
        leader.map_or(Ok(()), |l| self.holds_leader_term(l))
    }

    /// Build a [`RunSummary`] from the in-memory state, projecting the stored
    /// origin facts — the fake's counterpart to the postgres `run_summary_from_row`.
    /// The fake has no clock at transition time, so duration is reported as zero
    /// (`updated_at == created_at`).
    fn run_summary(&self, run: &RunId, status: RunStatus) -> RunSummary {
        let created = self.run_created.get(run).copied().unwrap_or(Timestamp(0));
        // Ordered by when each moved to `Failed`, then by id, as Postgres orders
        // by `step_runs.updated_at`.
        let mut failed: Vec<(u64, StepId)> =
            if matches!(status, RunStatus::Failed | RunStatus::DeadLettered) {
                self.steps
                    .iter()
                    .filter(|((r, _), rec)| r == run && rec.status == Some(StepStatus::Failed))
                    .map(|((_, step), rec)| (rec.status_changed, step.clone()))
                    .collect()
            } else {
                Vec::new()
            };
        failed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1 .0.cmp(&b.1 .0)));
        let environment_approval_gates: Vec<StepId> = match (
            status,
            self.run_deploy.contains_key(run),
            self.run_ir.get(run),
        ) {
            (RunStatus::Suspended, true, Some(ir)) => ir["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|s| {
                    s["gate"] == "manual"
                        && s["environment_approval_gate"] != serde_json::Value::Bool(false)
                        && !s["origin"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|o| o["kind"] == scarab_pipeline::FORK_RUN_APPROVAL_GATE_KIND)
                })
                .filter_map(|s| s["id"].as_str().map(|id| StepId(id.to_string())))
                .collect(),
            _ => Vec::new(),
        };
        let origin = self.run_origin.get(run);
        RunSummary {
            run: run.clone(),
            status,
            created_at: created,
            updated_at: created,
            tenant: self.run_tenant.get(run).cloned(),
            trigger_kind: origin.map(|o| o.0.clone()),
            actor: origin.and_then(|o| o.1.clone()),
            git_ref: origin.and_then(|o| o.2.clone()),
            sha: origin.and_then(|o| o.3.clone()),
            pr_number: origin.and_then(|o| o.4),
            pr_base: origin.and_then(|o| o.5.clone()),
            pr_head: origin.and_then(|o| o.6.clone()),
            run_number: self.run_number.get(run).copied(),
            pipeline: self.run_pipeline.get(run).cloned(),
            trigger_title: self.run_trigger_title.get(run).cloned(),
            environment: self.run_deploy.get(run).map(|d| d.environment.clone()),
            deploy: self.deploy_runs.contains_key(run),
            replaced_by: (status == RunStatus::Cancelled)
                .then(|| self.run_superseded_by.get(run).cloned())
                .flatten(),
            failed_step: failed.first().map(|(_, step)| step.clone()),
            failed_steps: failed.len() as u32,
            environment_approval_gates,
        }
    }
}
