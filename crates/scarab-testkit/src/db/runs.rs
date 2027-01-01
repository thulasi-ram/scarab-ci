//! `impl RunStore for InMemoryDb`: Run status, transitions, lists and
//! shared services.

use std::collections::HashMap;

use async_trait::async_trait;
use scarab_engine::lease::LeaderTerm;
use scarab_engine::stores::RunStore;
use scarab_engine::{
    AttemptOutcome, DbError, EventKind, InterventionWrite, OutboxMessage, ProjectCommit, RunGuard,
    RunId, RunIntervention, RunService, RunStatus, RunSummary, ServiceStatus, StatusClaim, StepId,
    StepStatus, Timestamp,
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
            // A torn-down row stays torn down (see the port).
            if rec.0 != ServiceStatus::TornDown {
                rec.0 = status;
            }
            // Preserve an already-recorded handle if this update carries none.
            if let Some(h) = handle {
                rec.1 = Some(h.to_string());
            }
        }
        Ok(())
    }

    fn record_service_handle(
        &mut self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        handle: &str,
        teardown: &OutboxMessage,
    ) -> Result<bool, DbError> {
        self.holds_leader_term_if(leader)?;
        let Some(rec) = self
            .run_services
            .get_mut(&(run.clone(), take, name.to_string()))
        else {
            return Ok(false);
        };
        rec.1 = Some(handle.to_string());
        // A terminal row, or a row of a terminal Run, owes the unit's
        // teardown (see the port).
        let service_live = !rec.0.is_terminal();
        let live = service_live && self.runs.get(run).is_some_and(|s| !s.is_terminal());
        if !live {
            self.enqueue_outbox(teardown);
        }
        Ok(live)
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

    fn run_status(&mut self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        if std::mem::take(&mut self.run_status_read_failure) {
            return Err(DbError::Other("the run could not be read (test)".into()));
        }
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

    fn list_runs_in(
        &self,
        tenants: &scarab_engine::TenantScope,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        let mut out: Vec<RunSummary> = self
            .runs
            .iter()
            .filter(|(run, _)| match self.run_tenant.get(*run) {
                Some((org, project)) => tenants.holds(org, project),
                None => tenants.holds_every(),
            })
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
        // The Project name compares ignoring ASCII case, as in Postgres.
        let mut out: Vec<RunSummary> = self
            .runs
            .iter()
            .filter(|(run, _)| {
                self.run_tenant
                    .get(*run)
                    .is_some_and(|(o, p)| o == org && p.eq_ignore_ascii_case(project))
            })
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

    fn recent_runs_by_pipeline(
        &mut self,
        org: &str,
        project: &str,
        after: &str,
        pipelines: u32,
        runs: u32,
    ) -> Result<Vec<scarab_engine::PipelineRecentRuns>, DbError> {
        let all = self.list_runs_for_tenant(org, project, &Default::default(), u32::MAX)?;
        let mut by_name: std::collections::BTreeMap<String, Vec<_>> = Default::default();
        for s in all {
            if let Some(name) = s
                .pipeline
                .filter(|n| n.chars().count() <= 200 && n.as_str() > after)
            {
                by_name
                    .entry(name)
                    .or_default()
                    .push(scarab_engine::PipelineRecentRun {
                        run: s.run,
                        run_number: s.run_number,
                        status: s.status,
                        created_at: s.created_at,
                        updated_at: s.updated_at,
                    });
            }
        }
        Ok(by_name
            .into_iter()
            .take(pipelines as usize)
            .map(|(pipeline, mut of_it)| {
                of_it.truncate(runs as usize);
                scarab_engine::PipelineRecentRuns {
                    pipeline,
                    runs: of_it,
                }
            })
            .collect())
    }

    fn runs_started_by_hand(
        &mut self,
        org: &str,
        project: &str,
        actor: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::HandStartedRun>, DbError> {
        Ok(self
            .list_runs_for_tenant(org, project, &Default::default(), u32::MAX)?
            .into_iter()
            .filter(|s| {
                s.trigger_kind.as_deref() == Some("manual") && s.actor.as_deref() == Some(actor)
            })
            .take(limit as usize)
            .map(|s| scarab_engine::HandStartedRun {
                run: s.run,
                pipeline: s.pipeline,
                git_ref: s.git_ref,
                created_at: s.created_at,
            })
            .collect())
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
        self.write_run_status(run, to);
        self.bump_reopen_generation(run, from);
        Ok(())
    }

    fn run_guard(&self, run: &RunId) -> Result<Option<RunGuard>, DbError> {
        Ok(self.runs.get(run).map(|status| RunGuard {
            status: *status,
            generation: self.run_reopen_generations.get(run).copied().unwrap_or(0),
            rearm_seq: self.rearm_seq(run),
        }))
    }

    fn status_claims(
        &self,
        run: &RunId,
        commit: ProjectCommit<'_>,
        after: Option<&StatusClaim>,
        limit: u32,
    ) -> Vec<StatusClaim> {
        let rival = |r: &RunId, status: RunStatus| {
            let same_commit = self
                .run_origin
                .get(r)
                .is_some_and(|(_, _, _, s, _, _, _)| s.as_deref() == Some(commit.sha));
            let of_the_commit = (commit.org.to_string(), commit.project.to_string());
            let tenant = match self.runs.contains_key(run) {
                true => self.run_tenant.get(run),
                false => Some(&of_the_commit),
            };
            let id = match self.runs.contains_key(run) {
                true => self.run_repository_id.get(run),
                false => self.forge_repo_ids.get(&of_the_commit).map(|(id, _)| id),
            };
            let same_repository = match (tenant, self.run_tenant.get(r)) {
                (Some((org, project)), Some((its_org, its_project))) => {
                    org == its_org
                        && (project == its_project
                            || (id.is_some() && id == self.run_repository_id.get(r)))
                }
                _ => false,
            };
            same_commit
                && same_repository
                && !(self.creating.contains(r) && status == RunStatus::Pending)
        };
        let mut claims: Vec<StatusClaim> = self
            .runs
            .iter()
            .filter(|&(r, status)| r == run || rival(r, *status))
            .filter(|&(r, _)| !self.run_replaced_by.contains_key(r))
            .map(|(r, _)| StatusClaim {
                run: r.clone(),
                pipeline: self.run_pipeline.get(r).cloned(),
                at: self.run_status_claimed.get(r).copied().unwrap_or_default(),
            })
            .collect();
        let newest_first =
            |a: &StatusClaim, b: &StatusClaim| (b.at, &b.run.0).cmp(&(a.at, &a.run.0));
        claims.sort_by(newest_first);
        claims
            .into_iter()
            .filter(|c| after.is_none_or(|a| newest_first(a, c).is_lt()))
            .take(limit as usize)
            .collect()
    }

    /// The Postgres guarded CAS: `run` still matches `guard`.
    fn holds_run_guard(&self, run: &RunId, guard: &RunGuard) -> Result<(), DbError> {
        if self.run_guard(run)?.as_ref() != Some(guard) {
            return Err(DbError::Conflict);
        }
        Ok(())
    }

    /// Move `run` out of `from` into `to` after its guard was checked: the
    /// reopen bump, and into a terminal status the services' retirement
    /// (mirrors the Postgres `cas_run_status` and `retire_run_services`).
    fn move_run(&mut self, run: &RunId, from: RunStatus, to: RunStatus) {
        self.write_run_status(run, to);
        self.bump_reopen_generation(run, from);
        if to.is_terminal() {
            for ((r, _, _), rec) in self.run_services.iter_mut() {
                if r == run && !rec.0.is_terminal() {
                    rec.0 = ServiceStatus::TornDown;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_run_transition(
        &mut self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        guard: &RunGuard,
        to: RunStatus,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        // One lock = the Postgres transaction: every check (including the
        // leader fence and the crash injector) runs before the first mutation.
        self.holds_leader_term_if(leader)?;
        self.holds_run_guard(run, guard)?;
        self.take_event_append_failure(events)?;
        self.move_run(run, guard.status, to);
        self.events.extend(events.iter().cloned());
        for msg in outbox {
            self.enqueue_outbox(msg);
        }
        Ok(())
    }

    /// [`RunStore::commit_intervention`] under one lock: every precondition,
    /// the leader fence and the crash injector are checked against the state
    /// before the first write, so a miss leaves nothing behind (the Postgres
    /// rollback). The seams [`InMemoryDb::arm_toctou_race`] and
    /// [`InMemoryDb::arm_gate_resolve_race`] fire first, as a peer's commit
    /// that landed before this one.
    ///
    /// [`RunStore::commit_intervention`]: scarab_engine::stores::RunStore::commit_intervention
    /// [`InMemoryDb::arm_toctou_race`]: super::InMemoryDb::arm_toctou_race
    /// [`InMemoryDb::arm_gate_resolve_race`]: super::InMemoryDb::arm_gate_resolve_race
    fn commit_intervention(
        &mut self,
        leader: Option<&LeaderTerm>,
        iv: &RunIntervention,
    ) -> Result<(), DbError> {
        let run = &iv.run;
        for w in &iv.writes {
            match w {
                InterventionWrite::Step(c) => self.check_step_transition(run, &c.step, c.from)?,
                InterventionWrite::CloseWait { step, .. } => self.land_gate_resolve_race(run, step),
                _ => {}
            }
        }
        self.holds_leader_term_if(leader)?;
        self.holds_run_guard(run, &iv.guard)?;
        for w in &iv.writes {
            let holds = match w {
                InterventionWrite::Step(c) => {
                    let rec = self.steps.get(&(run.clone(), c.step.clone()));
                    rec.is_some_and(|r| {
                        r.status == Some(c.from)
                            && r.attempts
                                .iter()
                                .max_by_key(|a| super::attempt_order_key(a))
                                .map(|a| &a.id)
                                == c.frontier.as_ref()
                    })
                }
                InterventionWrite::CloseWait { step, attempt, .. } => self
                    .steps
                    .get(&(run.clone(), step.clone()))
                    .and_then(|r| r.attempts.iter().find(|a| &a.id == attempt))
                    .is_some_and(|a| a.outcome == AttemptOutcome::Running),
                InterventionWrite::BirthService { take, name } => !self
                    .run_services
                    .contains_key(&(run.clone(), *take, name.clone())),
                InterventionWrite::Journal(_)
                | InterventionWrite::ClearInput(_)
                | InterventionWrite::ClaimStatusName(_)
                | InterventionWrite::Run { .. } => true,
            };
            if !holds {
                return Err(DbError::Conflict);
            }
        }
        let events: Vec<EventKind> = iv.events().into_iter().cloned().collect();
        self.take_event_append_failure(&events)?;
        for w in &iv.writes {
            match w {
                InterventionWrite::Journal(e) => self.events.push(e.clone()),
                InterventionWrite::Step(c) => {
                    let rec = self
                        .steps
                        .get_mut(&(run.clone(), c.step.clone()))
                        .expect("checked above");
                    if c.from != c.to {
                        rec.set_status(c.to);
                    }
                    if let Some((attempt, stamp)) = &c.stamp {
                        self.stamp_attempt(run, &c.step, attempt, stamp);
                    }
                    self.events.extend(c.events.iter().cloned());
                    for m in &c.outbox {
                        self.enqueue_outbox(m);
                    }
                }
                InterventionWrite::CloseWait {
                    step,
                    attempt,
                    outcome,
                    event,
                } => {
                    if let Some(a) = self
                        .steps
                        .get_mut(&(run.clone(), step.clone()))
                        .and_then(|r| r.attempts.iter_mut().find(|a| &a.id == attempt))
                    {
                        a.outcome = *outcome;
                    }
                    self.events.extend(event.iter().cloned());
                }
                InterventionWrite::ClearInput(step) => {
                    if let Some(rec) = self.steps.get_mut(&(run.clone(), step.clone())) {
                        rec.input = None;
                    }
                }
                InterventionWrite::BirthService { take, name } => {
                    self.run_services.insert(
                        (run.clone(), *take, name.clone()),
                        (ServiceStatus::Starting, None, iv.at),
                    );
                }
                InterventionWrite::ClaimStatusName(message) => {
                    self.run_status_claimed.insert(run.clone(), iv.at);
                    self.enqueue_outbox(message);
                }
                InterventionWrite::Run { to, events, outbox } => {
                    self.move_run(run, iv.guard.status, *to);
                    self.events.extend(events.iter().cloned());
                    let newest = self
                        .run_services
                        .keys()
                        .filter(|(r, _, _)| r == run)
                        .map(|(_, take, _)| *take)
                        .max();
                    for m in outbox {
                        if to.is_terminal() {
                            self.enqueue_outbox(&scarab_engine::ending_outbox_message(m, newest));
                        } else {
                            self.enqueue_outbox(m);
                        }
                    }
                }
            }
        }
        *self.run_rearm_seqs.entry(run.clone()).or_default() += 1;
        Ok(())
    }

    fn retire_run_services(
        &mut self,
        run: &RunId,
        guard: &RunGuard,
    ) -> Result<Option<i64>, DbError> {
        if self.run_guard(run)?.as_ref() != Some(guard) || !guard.status.is_terminal() {
            return Ok(None);
        }
        let mut through = 1;
        for ((r, take, _), rec) in self.run_services.iter_mut() {
            if r == run {
                through = through.max(*take);
                if !rec.0.is_terminal() {
                    rec.0 = ServiceStatus::TornDown;
                }
            }
        }
        Ok(Some(through))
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
        self.interleave_point("create_run_service").await;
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

    async fn record_service_handle(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        take: i64,
        name: &str,
        handle: &str,
        teardown: &OutboxMessage,
    ) -> Result<bool, DbError> {
        self.interleave_point("record_service_handle").await;
        self.state()
            .record_service_handle(leader, run, take, name, handle, teardown)
    }

    async fn run_services(&self, run: &RunId) -> Result<Vec<RunService>, DbError> {
        self.interleave_point("run_services").await;
        let st = self.state();
        st.services_readable(run)?;
        st.run_services(run)
    }

    async fn run_status(&self, run: &RunId) -> Result<Option<RunStatus>, DbError> {
        self.interleave_point("run_status").await;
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

    async fn list_runs_in(
        &self,
        tenants: &scarab_engine::TenantScope,
        limit: u32,
    ) -> Result<Vec<RunSummary>, DbError> {
        self.state().list_runs_in(tenants, limit)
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

    async fn recent_runs_by_pipeline(
        &self,
        org: &str,
        project: &str,
        after: &str,
        pipelines: u32,
        runs: u32,
    ) -> Result<Vec<scarab_engine::PipelineRecentRuns>, DbError> {
        self.state()
            .recent_runs_by_pipeline(org, project, after, pipelines, runs)
    }

    async fn runs_started_by_hand(
        &self,
        org: &str,
        project: &str,
        actor: &str,
        limit: u32,
    ) -> Result<Vec<scarab_engine::HandStartedRun>, DbError> {
        self.state()
            .runs_started_by_hand(org, project, actor, limit)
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

    async fn run_guard(&self, run: &RunId) -> Result<Option<RunGuard>, DbError> {
        self.state().run_guard(run)
    }

    async fn status_claims(
        &self,
        run: &RunId,
        commit: ProjectCommit<'_>,
        after: Option<&StatusClaim>,
        limit: u32,
    ) -> Result<Vec<StatusClaim>, DbError> {
        Ok(self.state().status_claims(run, commit, after, limit))
    }

    async fn commit_run_transition(
        &self,
        leader: Option<&LeaderTerm>,
        run: &RunId,
        guard: &RunGuard,
        to: RunStatus,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        self.interleave_point("commit_run_transition").await;
        self.state()
            .commit_run_transition(leader, run, guard, to, events, outbox)
    }

    async fn commit_intervention(
        &self,
        leader: Option<&LeaderTerm>,
        intervention: &RunIntervention,
    ) -> Result<(), DbError> {
        self.interleave_point("commit_intervention").await;
        self.state().commit_intervention(leader, intervention)
    }

    async fn retire_run_services(
        &self,
        run: &RunId,
        guard: &RunGuard,
    ) -> Result<Option<i64>, DbError> {
        self.state().retire_run_services(run, guard)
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
                    .filter(|((r, _), rec)| {
                        r == run
                            && rec.status == Some(StepStatus::Failed)
                            && !rec.is_allowed_failure()
                    })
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
                    scarab_pipeline::stored_gate(s).is_some_and(|g| g.kind() == Some("manual"))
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
        // The gate verdict that stopped a failed run, from the run's failed
        // steps in the order above, as Postgres decides it.
        let gate_stop = if status == RunStatus::Failed && !failed.is_empty() {
            let events: Vec<EventKind> = self
                .events
                .iter()
                .filter(|e| &e.run == run)
                .cloned()
                .collect();
            let steps = self.steps_of_run(run).unwrap_or_default();
            let ids: Vec<StepId> = failed.iter().map(|(_, step)| step.clone()).collect();
            scarab_engine::gate_stop(&ids, &scarab_engine::failed_gate_verdicts(&steps, &events))
        } else {
            None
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
            replaced_while: (status == RunStatus::Cancelled)
                .then(|| self.run_replaced_while.get(run).copied())
                .flatten(),
            failed_step: failed.first().map(|(_, step)| step.clone()),
            failed_steps: failed.len() as u32,
            allowed_failures: self
                .steps
                .iter()
                .filter(|((r, _), rec)| r == run && rec.is_allowed_failure())
                .count() as u32,
            environment_approval_gates,
            gate_stop,
        }
    }
}
