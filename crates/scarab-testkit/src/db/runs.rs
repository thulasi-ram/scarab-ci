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

use super::{
    bump_reopen_generation_locked, enqueue_outbox_locked, holds_leader_term,
    take_event_append_failure, InMemoryDb, InMemoryState,
};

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
        // Idempotent on {run, take, name}: an existing row is left untouched.
        let mut st = self.state.lock().unwrap();
        holds_leader_term_if(&st, leader)?;
        st.run_services
            .entry((run.clone(), take, name.to_string()))
            .or_insert((ServiceStatus::Starting, None, at));
        Ok(())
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
        let mut st = self.state.lock().unwrap();
        holds_leader_term_if(&st, leader)?;
        if let Some(rec) = st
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

    async fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunService> = st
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

    async fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        Ok(self.state.lock().unwrap().runs.get(run).copied())
    }

    async fn run_reopen_generation(&self, run: &RunId) -> Result<u64, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st.run_reopen_generations.get(run).copied().unwrap_or(0))
    }

    async fn active_runs(&self) -> Result<Vec<RunId>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunId> = st
            .runs
            .iter()
            .filter(|(r, s)| !s.is_terminal() && !st.creating.contains(*r))
            .map(|(r, _)| r.clone())
            .collect();
        // Priority desc, then creation order, then id — matches the adapter so
        // admission hands capacity to higher-priority runs first.
        out.sort_by(|a, b| {
            let pa = st.run_priority.get(a).copied().unwrap_or(0);
            let pb = st.run_priority.get(b).copied().unwrap_or(0);
            let ca = st.run_created.get(a).copied().unwrap_or(Timestamp(0));
            let cb = st.run_created.get(b).copied().unwrap_or(Timestamp(0));
            pb.cmp(&pa).then(ca.cmp(&cb)).then(a.0.cmp(&b.0))
        });
        Ok(out)
    }

    async fn list_runs(&self, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunSummary> = st
            .runs
            .iter()
            .map(|(run, status)| fake_run_summary(&st, run, *status))
            .collect();
        // Newest first, then id — matches the adapter's ORDER BY.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn list_runs_for_org(&self, org: &str, limit: u32) -> Result<Vec<RunSummary>, DbError> {
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunSummary> = st
            .runs
            .iter()
            .filter(|(run, _)| st.run_tenant.get(*run).is_some_and(|(o, _)| o == org))
            .map(|(run, status)| fake_run_summary(&st, run, *status))
            .collect();
        // Newest first, then id — matches the adapter's ORDER BY.
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.run.0.cmp(&a.run.0)));
        out.truncate(limit as usize);
        Ok(out)
    }

    async fn list_runs_for_tenant(
        &self,
        org: &str,
        project: &str,
        filter: &scarab_engine::RunListFilter,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        let want = (org.to_string(), project.to_string());
        let st = self.state.lock().unwrap();
        let mut out: Vec<RunSummary> = st
            .runs
            .iter()
            .filter(|(run, _)| st.run_tenant.get(*run) == Some(&want))
            .map(|(run, status)| fake_run_summary(&st, run, *status))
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

    async fn projects_with_runs_in(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<String>, DbError> {
        let st = self.state.lock().unwrap();
        let mut projects: Vec<String> = st
            .run_deploy
            .values()
            .filter(|d| d.org == org && d.environment == environment)
            .map(|d| d.project.clone())
            .collect();
        projects.sort();
        projects.dedup();
        Ok(projects)
    }

    async fn record_transition(
        &self,
        run: &RunId,
        from: RunStatus,
        to: RunStatus,
    ) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        // A run first seen here is assumed `Pending`; the recorded `from` must
        // match the current status or the transition is a stale/duplicate write
        // (e.g. a crashed worker re-driving) and is rejected as a conflict.
        let current = st.runs.get(run).copied().unwrap_or(RunStatus::Pending);
        if current != from {
            return Err(DbError::Conflict);
        }
        st.runs.insert(run.clone(), to);
        bump_reopen_generation_locked(&mut st, run, from);
        Ok(())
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
        // One lock = the Postgres transaction: every check (including the
        // leader fence and the crash injector) runs before the first mutation.
        let mut st = self.state.lock().unwrap();
        holds_leader_term_if(&st, leader)?;
        let current = st.runs.get(run).copied().unwrap_or(RunStatus::Pending);
        // The Postgres CAS's generation guard: a run reopened since the
        // caller read `generation` is a miss, never an ABA hit.
        let current_generation = st.run_reopen_generations.get(run).copied().unwrap_or(0);
        if current != from || current_generation != generation {
            return Err(DbError::Conflict);
        }
        take_event_append_failure(&mut st, events)?;
        st.runs.insert(run.clone(), to);
        bump_reopen_generation_locked(&mut st, run, from);
        st.events.extend(events.iter().cloned());
        for msg in outbox {
            enqueue_outbox_locked(&mut st, msg);
        }
        Ok(())
    }

    async fn run_status_counts(&self) -> Result<Vec<(String, u64)>, DbError> {
        let st = self.state.lock().unwrap();
        let mut counts: HashMap<String, u64> = HashMap::new();
        for status in st.runs.values() {
            *counts
                .entry(format!("{status:?}").to_lowercase())
                .or_default() += 1;
        }
        let mut out: Vec<_> = counts.into_iter().collect();
        out.sort();
        Ok(out)
    }
}

/// [`holds_leader_term`] when the write is a leader's; a no-op otherwise.
fn holds_leader_term_if(st: &InMemoryState, leader: Option<&LeaderTerm>) -> Result<(), DbError> {
    leader.map_or(Ok(()), |l| holds_leader_term(st, l))
}

/// Build a [`RunSummary`] from the in-memory state, projecting the stored
/// origin facts — the fake's counterpart to the postgres `run_summary_from_row`.
/// The fake has no clock at transition time, so duration is reported as zero
/// (`updated_at == created_at`).
fn fake_run_summary(st: &InMemoryState, run: &RunId, status: RunStatus) -> RunSummary {
    let created = st.run_created.get(run).copied().unwrap_or(Timestamp(0));
    // Ordered by when each moved to `Failed`, then by id, as Postgres orders
    // by `step_runs.updated_at`.
    let mut failed: Vec<(u64, StepId)> =
        if matches!(status, RunStatus::Failed | RunStatus::DeadLettered) {
            st.steps
                .iter()
                .filter(|((r, _), rec)| r == run && rec.status == Some(StepStatus::Failed))
                .map(|((_, step), rec)| (rec.status_changed, step.clone()))
                .collect()
        } else {
            Vec::new()
        };
    failed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1 .0.cmp(&b.1 .0)));
    let environment_approval_gates: Vec<StepId> =
        match (status, st.run_deploy.contains_key(run), st.run_ir.get(run)) {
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
    let origin = st.run_origin.get(run);
    RunSummary {
        run: run.clone(),
        status,
        created_at: created,
        updated_at: created,
        tenant: st.run_tenant.get(run).cloned(),
        trigger_kind: origin.map(|o| o.0.clone()),
        actor: origin.and_then(|o| o.1.clone()),
        git_ref: origin.and_then(|o| o.2.clone()),
        sha: origin.and_then(|o| o.3.clone()),
        pr_number: origin.and_then(|o| o.4),
        pr_base: origin.and_then(|o| o.5.clone()),
        pr_head: origin.and_then(|o| o.6.clone()),
        run_number: st.run_number.get(run).copied(),
        pipeline: st.run_pipeline.get(run).cloned(),
        trigger_title: st.run_trigger_title.get(run).cloned(),
        environment: st.run_deploy.get(run).map(|d| d.environment.clone()),
        deploy: st.deploy_runs.contains_key(run),
        replaced_by: (status == RunStatus::Cancelled)
            .then(|| st.run_superseded_by.get(run).cloned())
            .flatten(),
        failed_step: failed.first().map(|(_, step)| step.clone()),
        failed_steps: failed.len() as u32,
        environment_approval_gates,
    }
}
