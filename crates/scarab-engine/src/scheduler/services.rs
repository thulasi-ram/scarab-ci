//! A Run's shared services: launching them, holding them behind a Fork Run approval
//! gate, and tearing them down.

use super::gates::{gate_released_at, is_fork_run_approval_gate};
use super::*;

/// The shared services a Fork Run approval gate (ADR-0086 §9) holds in one
/// services reconcile pass. Empty for a Run with no such gate.
#[derive(Debug, Default)]
struct ForkApprovalHold {
    /// The services not to birth or launch yet.
    held: std::collections::BTreeSet<String>,
    /// For each service such a gate held until now, the gates whose release
    /// let it start: one list per Step that uses it and may now run (for a
    /// service no Step uses, every such gate). Its readiness deadline runs
    /// from the first of those Steps to become runnable. A service a Step
    /// with no such gate upstream uses was never held, and has no entry.
    released_by: BTreeMap<String, Vec<Vec<StepId>>>,
}

/// The engine's "current Take" for a run's shared services: the max stored
/// generation, or `1` when none have been born yet (ADR-0058). A Rerun
/// advances it by birthing rows at `max + 1` in [`rerun_step`].
pub(super) fn current_service_take(rows: &[crate::RunService]) -> i64 {
    rows.iter().map(|r| r.take).max().unwrap_or(1)
}

impl<'a> Scheduler<'a> {
    /// The pipeline-level shared services declared in the run's stored `ir`
    /// (ADR-0058), read the same way per-step config is (self-describing runs,
    /// ADR-0022). Tolerant: a malformed IR yields none.
    fn pipeline_services(ir: &serde_json::Value) -> Vec<scarab_pipeline::SharedServiceSpec> {
        ir.get("services")
            .and_then(|s| s.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Which of `services` a Fork Run approval gate (ADR-0086 §9) still holds,
    /// read from the Run's stored `ir` as JSON, as
    /// [`pipeline_services`](Self::pipeline_services) is. A service may start
    /// once a Step that `uses:` it may run: once every Fork Run approval gate
    /// upstream of that Step, through `needs`, has Succeeded, which is when
    /// admission may promote it (a Step behind a Skipped or Failed gate is
    /// Skipped). A gate runs nothing, so its own `uses:` starts nothing. A
    /// service no Step uses waits until every such gate has Succeeded. A Run
    /// whose IR has no such gate holds nothing, and its step rows are not
    /// read.
    async fn fork_approval_hold(
        &self,
        run: &RunId,
        ir: &serde_json::Value,
        services: &[scarab_pipeline::SharedServiceSpec],
    ) -> Result<ForkApprovalHold, SchedulerError> {
        fn id_of(s: &serde_json::Value) -> Option<&str> {
            s.get("id").and_then(|i| i.as_str())
        }
        fn strings(s: &serde_json::Value, field: &str) -> Vec<String> {
            s.get(field)
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        }
        // The Fork Run approval gates upstream of `step`, through `needs`.
        fn upstream_gates<'a>(
            step: &str,
            needs: &'a HashMap<&str, Vec<String>>,
            gates: &[&str],
        ) -> Vec<&'a str> {
            let mut seen: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
            let mut found: Vec<&'a str> = Vec::new();
            let mut stack: Vec<&'a str> = needs
                .get(step)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect();
            while let Some(id) = stack.pop() {
                if !seen.insert(id) {
                    continue;
                }
                if gates.contains(&id) {
                    found.push(id);
                }
                stack.extend(needs.get(id).into_iter().flatten().map(String::as_str));
            }
            found
        }
        let ir_steps: Vec<&serde_json::Value> = ir
            .get("steps")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .collect();
        let gates: Vec<&str> = ir_steps
            .iter()
            .copied()
            .filter(|s| is_fork_run_approval_gate(s))
            .filter_map(id_of)
            .collect();
        if gates.is_empty() {
            return Ok(ForkApprovalHold::default());
        }
        let rows = self.db.steps_of_run(run).await?;
        let released = |g: &str| {
            rows.iter()
                .any(|r| r.step.0 == g && r.status == StepStatus::Succeeded)
        };
        let needs: HashMap<&str, Vec<String>> = ir_steps
            .iter()
            .copied()
            .filter_map(|s| Some((id_of(s)?, strings(s, "needs"))))
            .collect();
        let mut used: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        // For each service, the upstream gates of each Step that uses it
        // and may run now.
        let mut runnable_users: BTreeMap<String, Vec<Vec<&str>>> = BTreeMap::new();
        for s in ir_steps.iter().copied() {
            // A gate launches no Pod: its `uses:` needs no service.
            if s.get("gate").is_some_and(|g| !g.is_null()) {
                continue;
            }
            let Some(id) = id_of(s) else {
                continue;
            };
            let upstream = upstream_gates(id, &needs, &gates);
            let may_run = upstream.iter().all(|&g| released(g));
            for name in strings(s, "uses") {
                if may_run {
                    runnable_users
                        .entry(name.clone())
                        .or_default()
                        .push(upstream.clone());
                }
                used.insert(name);
            }
        }
        let all_released = gates.iter().all(|&g| released(g));
        let mut hold = ForkApprovalHold::default();
        for svc in services {
            let by: Vec<Vec<&str>> = match runnable_users.get(&svc.name) {
                Some(users) => users.clone(),
                None if !used.contains(&svc.name) && all_released => vec![gates.clone()],
                None => {
                    hold.held.insert(svc.name.clone());
                    continue;
                }
            };
            if by.iter().any(|gs| gs.is_empty()) {
                continue;
            }
            let by = by
                .into_iter()
                .map(|gs| gs.into_iter().map(|g| StepId(g.to_string())).collect())
                .collect();
            hold.released_by.insert(svc.name.clone(), by);
        }
        Ok(hold)
    }

    /// When the `Starting` service `name`'s readiness deadline starts: its
    /// birth or, for a service a Fork Run approval gate held after its birth
    /// (a Rerun of the gate births the next Take's rows at once, and the
    /// hold keeps them unlaunched), the moment the first Step that uses it
    /// became runnable: the latest release among that Step's upstream gates.
    /// A service launched before then keeps its deadline from its birth. The
    /// event log is read at most once per pass, and only for a service such
    /// a gate held.
    async fn service_clock_start(
        &self,
        run: &RunId,
        name: &str,
        created_at: Timestamp,
        hold: &ForkApprovalHold,
        events: &mut Option<Vec<EventKind>>,
    ) -> Result<Timestamp, SchedulerError> {
        let Some(by) = hold.released_by.get(name) else {
            return Ok(created_at);
        };
        if events.is_none() {
            *events = Some(self.db.events(run).await?);
        }
        let log = events.as_deref().unwrap_or_default();
        // A gate with no release on the log (a crash between its CAS and its
        // event) moves no deadline.
        let runnable_at = by
            .iter()
            .map(|gates| {
                gates
                    .iter()
                    .filter_map(|g| gate_released_at(log, g))
                    .max()
                    .unwrap_or(Timestamp(i64::MIN))
            })
            .min()
            .unwrap_or(Timestamp(i64::MIN));
        Ok(runnable_at.max(created_at))
    }

    /// Launch (or relaunch) the current Take's shared-service unit, bounding a
    /// launch **error** by the SAME readiness deadline as the readiness probe
    /// (ADR-0058, git-bug 6825830). A launch `Err` is CAUGHT here, never
    /// `?`-propagated out of [`reconcile_services`] — a propagated launch error
    /// would abort the whole tick and retry the launch forever:
    ///
    /// * within the startup window (`now - created_at <= service_ready_timeout_ms`)
    ///   the error is swallowed, leaving the durable `Starting` row in place to
    ///   retry next tick. This is the resilient path: a transient / since-fixed
    ///   error (a decorator/RBAC blip) recovers on a later tick.
    /// * past the deadline the service is marked `Failed` — the same fail-closed
    ///   verdict as the readiness-timeout, so `admit` fails the opt-in step, its
    ///   descendants cascade (ADR-0027), and the run makes forward progress
    ///   instead of the tick spinning on the launch forever.
    ///
    /// Returns the launch handle on success (so the caller can readiness-poll it
    /// this same tick), else `None` (left `Starting`, or newly `Failed`). This is
    /// the launch-error twin of the readiness budget — no separate counter/clock.
    async fn launch_service_bounded(
        &self,
        run: &RunId,
        take: i64,
        svc: &scarab_pipeline::SharedServiceSpec,
        created_at: Timestamp,
        now: Timestamp,
    ) -> Result<Option<ExecHandle>, SchedulerError> {
        match self
            .executor
            .launch_service(run, take, &svc.name, &svc.spec)
            .await
        {
            Ok(handle) => {
                self.db
                    .set_run_service(
                        self.leader.as_ref(),
                        run,
                        take,
                        &svc.name,
                        crate::ServiceStatus::Starting,
                        Some(&handle.0),
                    )
                    .await?;
                Ok(Some(handle))
            }
            Err(_) if now.0 - created_at.0 > self.cfg.service_ready_timeout_ms => {
                // Launch kept erroring past the readiness budget → fail-closed,
                // unified with the readiness-timeout path (git-bug 6825830).
                self.db
                    .set_run_service(
                        self.leader.as_ref(),
                        run,
                        take,
                        &svc.name,
                        crate::ServiceStatus::Failed,
                        None,
                    )
                    .await?;
                Ok(None)
            }
            Err(_) => {
                // Within the startup window: swallow and retry next tick. The
                // durable `Starting` row (its `created_at` already ticking) is
                // left untouched so the next tick's `Starting` arm relaunches it.
                // No engine log: this pure domain crate surfaces the transient
                // launch retry only through the service STATUS (`Starting`), the
                // same way slice-3 surfaces readiness-timeout / mid-run-death —
                // status only, never an engine-side log line.
                Ok(None)
            }
        }
    }

    /// Reconcile a run's shared services (ADR-0058): eagerly birth + launch the
    /// current Take's instances, poll their readiness (fail-closed at the
    /// timeout), tear down stale Takes a Rerun left behind, and tear everything
    /// down once the run is terminal. Leader-only + executor-owning, like the
    /// launch reconcile. A run with no `services:` is a no-op.
    pub async fn reconcile_services(&self, run: &RunId) -> Result<(), SchedulerError> {
        self.reconcile_services_leg(run).await.map(|_| ())
    }

    pub(super) async fn reconcile_services_leg(&self, run: &RunId) -> Result<Leg, SchedulerError> {
        let Some(term) = self.leader_term().await? else {
            return Ok(Leg::Done);
        };
        leader_leg(self.as_leader(term).reconcile_services_as_leader(run).await)
    }

    async fn reconcile_services_as_leader(&self, run: &RunId) -> Result<(), SchedulerError> {
        let Some(ir) = self.db.run_ir(run).await? else {
            return Ok(());
        };
        let services = Self::pipeline_services(&ir);
        if services.is_empty() {
            return Ok(());
        }
        let status = self
            .db
            .run_status(run)
            .await?
            .ok_or_else(|| SchedulerError::RunNotFound(run.clone()))?;
        // Terminal run → ride namespace-per-run teardown (not a refcount).
        if status.is_terminal() {
            self.teardown_services(run).await?;
            return Ok(());
        }

        let rows = self.db.run_services(run).await?;
        let take = current_service_take(&rows);
        let now = self.clock.now().await;

        // A Rerun advanced the Take: tear down every earlier Take's instance so
        // the fresh Take never shares state with it.
        for r in &rows {
            if r.take < take && !r.status.is_terminal() {
                if let Some(h) = &r.handle {
                    self.executor
                        .teardown_service(&ExecHandle(h.clone()))
                        .await?;
                }
                self.db
                    .set_run_service(
                        self.leader.as_ref(),
                        run,
                        r.take,
                        &r.name,
                        crate::ServiceStatus::TornDown,
                        None,
                    )
                    .await?;
            }
        }

        // A Run of fork code waiting at its Fork Run approval gate starts
        // nothing before the gate is released, its shared services included
        // (ADR-0086 §9): a held service is neither born nor launched. Its
        // Steps already wait on the gate through `needs`.
        let hold = self.fork_approval_hold(run, &ir, &services).await?;
        let mut events: Option<Vec<EventKind>> = None;

        // Birth (eager) + launch + readiness-poll the current Take.
        for svc in &services {
            let row = rows.iter().find(|r| r.take == take && r.name == svc.name);
            let held = hold.held.contains(&svc.name);
            match row {
                None if held => {}
                None => {
                    // Eager birth at Run start, then launch the standalone unit.
                    // `create_run_service` persists the `Starting` row (with
                    // `created_at`) FIRST, so a caught first-launch error leaves a
                    // durable `Starting` row whose readiness deadline is already
                    // ticking — the next tick's `Starting` arm relaunches it, and
                    // a launch that keeps erroring fails-closed at the deadline
                    // (git-bug 6825830). No `?` on the launch: a launch error must
                    // not abort the whole tick.
                    self.db
                        .create_run_service(self.leader.as_ref(), run, take, &svc.name, now)
                        .await?;
                    self.launch_service_bounded(run, take, svc, now, now)
                        .await?;
                }
                // Born but not launched while a Fork Run approval gate holds
                // it: it stays so until the gate is released.
                Some(r)
                    if r.status == crate::ServiceStatus::Starting && r.handle.is_none() && held => {
                }
                Some(r) if r.status == crate::ServiceStatus::Starting => {
                    // The readiness deadline runs from the birth, or from the
                    // release of a Fork Run approval gate that held the service.
                    let born = self
                        .service_clock_start(run, &svc.name, r.created_at, &hold, &mut events)
                        .await?;
                    // Resolve the handle (relaunch idempotently if a crash lost it).
                    // A relaunch error is bounded by the readiness deadline, not
                    // `?`-propagated (git-bug 6825830): within the window it leaves
                    // the row `Starting` (→ `None` here, poll skipped this tick);
                    // past the deadline it fails-closed to `Failed` inside the
                    // helper (→ `None`, readiness-timeout branch below is moot).
                    let handle = match &r.handle {
                        Some(h) => Some(ExecHandle(h.clone())),
                        None => {
                            self.launch_service_bounded(run, take, svc, born, now)
                                .await?
                        }
                    };
                    let Some(handle) = handle else {
                        continue;
                    };
                    if self.executor.service_ready(&handle).await? {
                        self.db
                            .set_run_service(
                                self.leader.as_ref(),
                                run,
                                take,
                                &svc.name,
                                crate::ServiceStatus::Ready,
                                None,
                            )
                            .await?;
                    } else if now.0 - born.0 > self.cfg.service_ready_timeout_ms {
                        // Startup flake, fail-closed (ADR-0058): nothing has been
                        // written yet, so the flaky Pod is auto-retried in place —
                        // the k8s `restartPolicy: Always` restarts it, and *this*
                        // readiness budget (`service_ready_timeout_ms`) is the
                        // bound on that retry, no separate counter. Exhausted → the
                        // service Failed; its opt-in steps then fail with an
                        // unbound-dependency diagnostic in `admit`, failing the Run.
                        self.db
                            .set_run_service(
                                self.leader.as_ref(),
                                run,
                                take,
                                &svc.name,
                                crate::ServiceStatus::Failed,
                                None,
                            )
                            .await?;
                    }
                }
                Some(r)
                    if matches!(
                        r.status,
                        crate::ServiceStatus::Ready | crate::ServiceStatus::Running
                    ) =>
                {
                    // Mid-run death, fail-closed (ADR-0058): a previously-HEALTHY
                    // shared service that stops being ready has died. Mark it
                    // Failed — the opt-in steps then fail with an unbound-dependency
                    // diagnostic in `admit` and their descendants cascade
                    // (ADR-0027); steps that never `uses:` it proceed untouched.
                    // The engine does NOT auto-restart it (a fresh instance would
                    // be silently empty — a green retry over lost state) and does
                    // NOT fork a Take: honest recovery re-runs every writer against
                    // a fresh instance, which *is* a human Rerun (ADR-0056), never
                    // an engine auto-rerun.
                    if let Some(h) = &r.handle {
                        if !self.executor.service_ready(&ExecHandle(h.clone())).await? {
                            self.db
                                .set_run_service(
                                    self.leader.as_ref(),
                                    run,
                                    take,
                                    &svc.name,
                                    crate::ServiceStatus::Failed,
                                    None,
                                )
                                .await?;
                        }
                    }
                }
                Some(_) => {} // torn-down / already-failed — nothing to do.
            }
        }
        Ok(())
    }

    /// Tear down every non-terminal shared-service instance of a run (ADR-0058),
    /// riding the Run/Take-terminal teardown. Idempotent (teardown_service is).
    pub(super) async fn teardown_services(&self, run: &RunId) -> Result<(), SchedulerError> {
        for r in self.db.run_services(run).await? {
            if !r.status.is_terminal() {
                if let Some(h) = &r.handle {
                    self.executor
                        .teardown_service(&ExecHandle(h.clone()))
                        .await?;
                }
                self.db
                    .set_run_service(
                        self.leader.as_ref(),
                        run,
                        r.take,
                        &r.name,
                        crate::ServiceStatus::TornDown,
                        None,
                    )
                    .await?;
            }
        }
        Ok(())
    }
}
