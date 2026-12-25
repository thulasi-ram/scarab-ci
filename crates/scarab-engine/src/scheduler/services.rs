//! A Run's shared services: launching them, holding them behind a Fork Run approval
//! gate, and tearing them down.

use super::gates::{fork_run_approval_gate_ids, gate_released_at, NeedsGraph};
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

/// The `event` of the [`EventPayload::Raw`] entry a shared service's
/// failure journals: `{event, take, service, reason}`. A Raw entry, so a
/// binary that predates it reads the log as before.
pub(super) const SHARED_SERVICE_FAILED: &str = "SharedServiceFailed";

/// The most bytes of a shared service's failure reason the journal keeps,
/// as a step's refusal is cut: the reason quotes the backend (a refusal's
/// reason, the scheduler's message), and the Run's author reads it.
const JOURNALLED_REASON_MAX_BYTES: usize = 1024;

/// `why` cut on a char boundary to [`JOURNALLED_REASON_MAX_BYTES`].
fn journalled_reason(why: &str) -> &str {
    let mut end = why.len().min(JOURNALLED_REASON_MAX_BYTES);
    while !why.is_char_boundary(end) {
        end -= 1;
    }
    &why[..end]
}

/// Why each shared service of `take` failed, by name, from the
/// [`SHARED_SERVICE_FAILED`] entries of `events`; the latest wins.
pub(super) fn shared_service_failures(events: &[EventKind], take: i64) -> BTreeMap<String, String> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventPayload::Raw(v)
                if v["event"] == SHARED_SERVICE_FAILED && v["take"].as_i64() == Some(take) =>
            {
                Some((
                    v["service"].as_str()?.to_string(),
                    v["reason"].as_str()?.to_string(),
                ))
            }
            _ => None,
        })
        .collect()
}

/// The engine's "current Take" for a run's shared services: the max stored
/// generation, or `1` when none have been born yet (ADR-0058). A Rerun
/// advances it by birthing rows at `max + 1` in [`rerun_step`].
pub(super) fn current_service_take(rows: &[crate::RunService]) -> i64 {
    rows.iter().map(|r| r.take).max().unwrap_or(1)
}

/// The [`CANCEL_SERVICES`] intent of a Run's ending commit: tear down its
/// shared services (ADR-0058), which no Attempt names. It names no step
/// unit and the drain touches none.
///
/// It names the newest service Take the ending stops (`through_take`,
/// git-bug 8335544), the services twin of an attempt-scoped intent: a
/// Rerun after the Run ended births a later Take, which the drain never
/// touches. A Take born after the ending read the services came with an
/// intervention, which made the ending's commit a `Conflict`, so every Take
/// the commit retired is at most `through_take`.
///
/// Its key needs no determinism — it rides the Run's status CAS, which one
/// writer wins, so it lands exactly once per ending — but it must be unique
/// per ending: a deterministic per-run (or per-generation) key collided with
/// an earlier cancel's dispatched row and silently wrote nothing (red team
/// A1, R2-E8). A per-call random nonce never does.
pub(super) fn cancel_services_intent(
    run: &RunId,
    through_take: i64,
    now: Timestamp,
) -> OutboxMessage {
    services_intent(
        run,
        serde_json::json!({ "services": true, "through_take": through_take }),
        now,
    )
}

/// The [`CANCEL_SERVICES`] intent of an ending that could not read the
/// Run's shared services (a dead-letter, which must land whatever fails):
/// it cannot name the newest Take, so the store's commit names it
/// ([`ending_outbox_message`](crate::ending_outbox_message), git-bug
/// 9e01721). It also names the Run's intervention count after the ending's
/// commit (`ended_rearm_seq`), which only a binary that wrote no
/// `through_take` relied on
/// (`unread_ending_through` in the teardown drain).
pub(super) fn unread_services_intent(
    run: &RunId,
    ended_rearm_seq: u64,
    now: Timestamp,
) -> OutboxMessage {
    services_intent(
        run,
        serde_json::json!({ "services": true, "ended_rearm_seq": ended_rearm_seq }),
        now,
    )
}

/// The [`CANCEL_SERVICES`] intent of one shared-service unit, `{take,
/// name}` of `run`, launched after its row turned terminal (git-bug
/// 7f46a1a): the drain tears down that unit only.
pub(super) fn service_unit_teardown_intent(
    run: &RunId,
    take: i64,
    name: &str,
    now: Timestamp,
) -> OutboxMessage {
    services_intent(
        run,
        serde_json::json!({ "services": true, "take": take, "name": name }),
        now,
    )
}

fn services_intent(run: &RunId, payload: serde_json::Value, now: Timestamp) -> OutboxMessage {
    use std::hash::{BuildHasher, Hasher};
    // `RandomState` is seeded randomly per process and advanced per
    // instance: a dependency-free nonce.
    let mut nonce = std::collections::hash_map::RandomState::new().build_hasher();
    nonce.write_i64(now.0);
    OutboxMessage {
        id: crate::OutboxId(0),
        run: run.clone(),
        kind: CANCEL_SERVICES.to_string(),
        payload,
        idempotency_key: format!("cancel:{}:services:{:016x}", run.0, nonce.finish()),
        at: now,
    }
}

/// `msg` as a store writes it in the commit that moves a Run into a
/// terminal status, given `newest_take`, the newest Take of the Run's
/// shared services in that same commit (`None`: it has none). A services
/// teardown intent ([`CANCEL_SERVICES`]) that names no Take, the one a
/// dead-letter writes when it could not read the Run's services, is given
/// that Take as its `through_take` (`1` when there is none), so its drain
/// tears down exactly the Takes the ending stopped. The drain used to work
/// that out later from the Run's intervention count, which a Retry, or a
/// Rerun that births no Take, also changes: it then left the ended Take
/// running (git-bug 9e01721). Every other message is written as it is.
///
pub fn ending_outbox_message(msg: &OutboxMessage, newest_take: Option<i64>) -> OutboxMessage {
    let mut msg = msg.clone();
    if msg.kind == CANCEL_SERVICES && msg.payload.get("through_take").is_none() {
        if let Some(fields) = msg.payload.as_object_mut() {
            fields.insert(
                "through_take".to_string(),
                serde_json::json!(newest_take.unwrap_or(1)),
            );
        }
    }
    msg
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
    /// upstream of that Step, through `needs`, has Succeeded
    /// ([`NeedsGraph::fork_gates_upstream`]), which is when admission may
    /// promote it (a Step behind a Skipped or Failed gate is Skipped). A gate
    /// runs nothing, so its own `uses:` starts nothing. A service no Step
    /// uses waits until every such gate has Succeeded. A Run
    /// whose IR has no such gate holds nothing, and its step rows are not
    /// read.
    async fn fork_approval_hold(
        &self,
        run: &RunId,
        ir: &serde_json::Value,
        services: &[scarab_pipeline::SharedServiceSpec],
    ) -> Result<ForkApprovalHold, SchedulerError> {
        let gates = fork_run_approval_gate_ids(ir);
        if gates.is_empty() {
            return Ok(ForkApprovalHold::default());
        }
        let rows = self.db.steps_of_run(run).await?;
        let released = |g: &StepId| {
            rows.iter()
                .any(|r| &r.step == g && r.status == StepStatus::Succeeded)
        };
        let graph = NeedsGraph::of_ir(ir);
        let mut used: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        // For each service, the upstream gates of each Step that uses it
        // and may run now.
        let mut runnable_users: BTreeMap<String, Vec<Vec<StepId>>> = BTreeMap::new();
        for s in ir
            .get("steps")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
        {
            // A gate launches no Pod: its `uses:` needs no service.
            if s.get("gate").is_some_and(|g| !g.is_null()) {
                continue;
            }
            let Some(id) = s.get("id").and_then(|i| i.as_str()) else {
                continue;
            };
            let upstream: Vec<StepId> = graph
                .fork_gates_upstream(id, &gates)
                .into_iter()
                .cloned()
                .collect();
            let may_run = upstream.iter().all(released);
            let uses = s
                .get("uses")
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten();
            for name in uses.filter_map(|v| v.as_str()) {
                if may_run {
                    runnable_users
                        .entry(name.to_string())
                        .or_default()
                        .push(upstream.clone());
                }
                used.insert(name.to_string());
            }
        }
        let all_released = gates.iter().all(released);
        let mut hold = ForkApprovalHold::default();
        for svc in services {
            let by: Vec<Vec<StepId>> = match runnable_users.get(&svc.name) {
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
    /// this same tick), else `None` (left `Starting`, newly `Failed`, or
    /// launched after the Run ended and torn down again). This is
    /// the launch-error twin of the readiness budget — no separate counter/clock.
    async fn launch_service_bounded(
        &self,
        run: &RunId,
        org: Option<&str>,
        take: i64,
        svc: &scarab_pipeline::SharedServiceSpec,
        created_at: Timestamp,
        now: Timestamp,
    ) -> Result<Option<ExecHandle>, SchedulerError> {
        match self
            .executor
            .launch_service(run, take, &svc.name, &svc.spec, org)
            .await
        {
            Ok(handle) => {
                let teardown = service_unit_teardown_intent(run, take, &svc.name, now);
                let recorded = self
                    .db
                    .record_service_handle(
                        self.leader.as_ref(),
                        run,
                        take,
                        &svc.name,
                        &handle.0,
                        &teardown,
                    )
                    .await?;
                if !recorded {
                    // The Run ended (or the service failed) between the
                    // launch and this write, and the ending's teardown read
                    // no handle for this row. The write enqueued this unit's
                    // own teardown, which the drain retries until the unit
                    // is gone (git-bug 7f46a1a); this is its first try.
                    if let Err(e) = self.executor.teardown_service(&handle).await {
                        tracing::warn!(unit = %handle.0, error = %e,
                            "a shared service could not be torn down; it is tried again");
                    }
                    return Ok(None);
                }
                Ok(Some(handle))
            }
            // A refusal comes from the backend's own checks (on k8s, the
            // operator's placement layers are ones a service Pod may not
            // take, or Scarab's `scarab-step-pods` admission policy denied
            // the Pod) and is permanent until someone acts, as for a Step:
            // the service fails now, with the reason, rather than at the
            // readiness deadline. Any other error, another admission
            // policy's denial included, is retried until that deadline.
            Err(ExecError::Refused(why)) => {
                self.fail_service(
                    run,
                    take,
                    &svc.name,
                    &format!("its launch was refused: {why}"),
                    None,
                )
                .await?;
                Ok(None)
            }
            Err(e) if now.0 - created_at.0 > self.cfg.service_ready_timeout_ms => {
                // Launch kept erroring past the readiness budget → fail-closed,
                // unified with the readiness-timeout path (git-bug 6825830).
                // The error is the cluster's own text, which can name other
                // objects and nodes: the server log keeps it, the journal
                // the Run's author reads does not.
                self.fail_service(
                    run,
                    take,
                    &svc.name,
                    &format!(
                        "its launch kept failing for {} s; the server log has the error",
                        self.cfg.service_ready_timeout_ms / 1000
                    ),
                    Some(&e),
                )
                .await?;
                Ok(None)
            }
            Err(e) => {
                // Within the startup window: swallow and retry next tick. The
                // durable `Starting` row (its `created_at` already ticking) is
                // left untouched so the next tick's `Starting` arm relaunches it.
                // Each try logs at debug; the WARN comes once, when the
                // deadline fails the service (git-bug 0f1ebb2).
                tracing::debug!(
                    run = %run.0,
                    take,
                    service = %svc.name,
                    error = %e,
                    "shared service launch failed; retried until its readiness deadline"
                );
                Ok(None)
            }
        }
    }

    /// Mark the shared service `{run, take, name}` `Failed`, journal why,
    /// and log it at WARN (git-bug 0f1ebb2). The service row has no reason
    /// of its own: the journalled [`SHARED_SERVICE_FAILED`] event is where
    /// `admit` reads it for the failure of each Step that uses the service,
    /// which the author reads, and the log line is where an operator does.
    /// `error`, the backend's error text, goes on the log line only.
    async fn fail_service(
        &self,
        run: &RunId,
        take: i64,
        name: &str,
        why: &str,
        error: Option<&ExecError>,
    ) -> Result<(), SchedulerError> {
        self.db
            .set_run_service(
                self.leader.as_ref(),
                run,
                take,
                name,
                crate::ServiceStatus::Failed,
                None,
            )
            .await?;
        tracing::warn!(
            run = %run.0,
            take,
            service = %name,
            reason = %why,
            error = error.map(tracing::field::display),
            "shared service failed; the Steps that use it fail"
        );
        // Best effort: the row is `Failed` already, and no later tick comes
        // back here. Without the entry (an append error, a crash between the
        // writes) the Steps fail with "never became ready", as before.
        let now = self.clock.now().await;
        let journalled = self
            .append(
                run,
                EventPayload::Raw(serde_json::json!({
                    "event": SHARED_SERVICE_FAILED,
                    "take": take,
                    "service": name,
                    "reason": journalled_reason(why),
                })),
                now,
            )
            .await;
        if let Err(e) = journalled {
            tracing::warn!(
                run = %run.0,
                take,
                service = %name,
                error = %e,
                "shared service failure not journalled; the Steps that use it fail without \
                 its reason"
            );
        }
        Ok(())
    }

    /// What the backend reports about the unit behind `handle` that keeps
    /// it from running (a Pod the scheduler cannot place, an image it
    /// cannot pull), for a failed service's reason. A service handle
    /// names its unit as a step handle does, so
    /// [`Executor::infra_condition`] reads it. Best effort: no condition
    /// says so, and an error that it could not be read, with the error
    /// logged at WARN and kept out of the reason, as a launch error is.
    async fn service_condition(&self, handle: &ExecHandle) -> String {
        match self.executor.infra_condition(handle).await {
            Ok(Some(c)) => match c.message {
                Some(m) => format!("{}: {m}", c.reason),
                None => c.reason,
            },
            Ok(None) => "the backend reports nothing keeping it from running (its readiness probe \
                 did not pass, or its unit is gone)"
                .to_string(),
            Err(e) => {
                tracing::warn!(
                    unit = %handle.0,
                    error = %e,
                    "shared service condition could not be read"
                );
                "its condition could not be read; the server log has the error".to_string()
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
        let Some((ir, org)) = self.db.run_ir_and_org(run).await? else {
            return Ok(());
        };
        let services = Self::pipeline_services(&ir);
        if services.is_empty() {
            return Ok(());
        }
        let guard = self
            .db
            .run_guard(run)
            .await?
            .ok_or_else(|| SchedulerError::RunNotFound(run.clone()))?;
        // Terminal run → ride namespace-per-run teardown (not a refcount),
        // only while the Run is still as this read it: the Takes retired are
        // the ones it had then, never one a Rerun births after (9e01721).
        if guard.status.is_terminal() {
            // Reached when the Run ended after this tick read the active
            // set, which lists no ended Run. The process that ended it runs
            // `after_run_ended`, which logs the teardown, and nothing here
            // tells whether it has: `retire_run_services` answers the same
            // either way (the ending's commit already marked the rows), and
            // a unit `after_run_ended` deleted may still be terminating. So
            // this try logs nothing, and an ending is not logged twice.
            // After a crash between the ending's commit and
            // `after_run_ended`, the teardown is this try or the
            // `CANCEL_SERVICES` drain's, and neither logs it at INFO: the
            // drain logs a failed try at WARN.
            if let Some(through) = self.db.retire_run_services(run, &guard).await? {
                self.teardown_service_units(run, through).await?;
            }
            return Ok(());
        }

        let rows = self.db.run_services(run).await?;
        let take = current_service_take(&rows);
        let now = self.clock.now().await;

        // A Rerun advanced the Take: tear down every earlier Take's instance so
        // the fresh Take never shares state with it.
        // A teardown that keeps the earlier Take's Service for one of its
        // Steps still running owes a retry, which the drain makes once that
        // Step is gone (git-bug 4f40f09).
        for r in &rows {
            if r.take < take && !r.status.is_terminal() {
                let mut held = false;
                if let Some(h) = self.service_unit(run, r) {
                    if !self.executor.teardown_service(&h).await? {
                        held = true;
                        self.db
                            .enqueue_outbox(&service_unit_teardown_intent(
                                run, r.take, &r.name, now,
                            ))
                            .await?;
                    }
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
                // One line per unit, with what this pass did to it.
                if held {
                    tracing::info!(
                        run = %run.0,
                        take = r.take,
                        service = %r.name,
                        "shared service retired: a Rerun started Take {take}; its Pod is \
                         deleted and its Service kept while a Step that uses it may still \
                         run, and removed after"
                    );
                } else {
                    tracing::info!(
                        run = %run.0,
                        take = r.take,
                        service = %r.name,
                        "shared service torn down: a Rerun started Take {take}"
                    );
                }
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
                    self.launch_service_bounded(run, org.as_deref(), take, svc, now, now)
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
                            self.launch_service_bounded(run, org.as_deref(), take, svc, born, now)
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
                        // A Pod that never scheduled fails here too: its
                        // condition says so.
                        let why = format!(
                            "not ready within {} s: {}",
                            self.cfg.service_ready_timeout_ms / 1000,
                            self.service_condition(&handle).await
                        );
                        self.fail_service(run, take, &svc.name, &why, None).await?;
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
                        let h = ExecHandle(h.clone());
                        if !self.executor.service_ready(&h).await? {
                            let why = format!(
                                "it stopped being ready after it was ready: {}",
                                self.service_condition(&h).await
                            );
                            self.fail_service(run, take, &svc.name, &why, None).await?;
                        }
                    }
                }
                Some(_) => {} // torn-down / already-failed — nothing to do.
            }
        }
        Ok(())
    }

    /// The unit of the shared-service row `svc` of `run`: its recorded
    /// handle or, when none is recorded, the one the backend derives for
    /// `{run, take, name}` ([`Executor::service_unit_handle`]). A crash
    /// between a launch and its handle write leaves a unit with no handle
    /// recorded, which the teardown of an ended Take still reaches this way
    /// (git-bug 7f46a1a); tearing down a unit never launched costs one
    /// idempotent call.
    pub(super) fn service_unit(&self, run: &RunId, svc: &crate::RunService) -> Option<ExecHandle> {
        svc.handle
            .clone()
            .map(ExecHandle)
            .or_else(|| self.executor.service_unit_handle(run, svc.take, &svc.name))
    }

    /// Tear down the unit of every shared service of `run` of a Take up to
    /// `through` (ADR-0058), whatever its row says: a Run's ending marks
    /// the rows `TornDown` in its own commit, before the units are gone.
    /// Idempotent (teardown_service is). A later Take, a Rerun's, is never
    /// touched. Returns `None` when the Run has no service of those Takes
    /// (a cancel writes `through` whether or not any was born), else the
    /// services whose Service a Step may still reach was kept
    /// (`teardown_service` answered `false`), which the Run's
    /// [`CANCEL_SERVICES`] intent removes later. Logs nothing: the caller
    /// that ended the Run logs once.
    pub(super) async fn teardown_service_units(
        &self,
        run: &RunId,
        through: i64,
    ) -> Result<Option<Vec<String>>, SchedulerError> {
        let mut held = None;
        for r in self.db.run_services(run).await? {
            if r.take > through {
                continue;
            }
            let held = held.get_or_insert_with(Vec::new);
            if let Some(h) = self.service_unit(run, &r) {
                if !self.executor.teardown_service(&h).await? {
                    held.push(format!("`{}` (Take {})", r.name, r.take));
                }
            }
        }
        Ok(held)
    }

    /// What follows a won commit that ended `run`: tear down its services'
    /// units of Takes up to `services_through` and free its concurrency
    /// slot, unless it keeps it for its step Pods
    /// ([`release_slot`](crate::stores::AdmissionStore::release_slot)). The
    /// teardown is a first try: the commit's [`CANCEL_SERVICES`]
    /// intent retries it until each unit is gone, so an executor error here
    /// is left to it (the Run has already left the active set, and no tick
    /// would retry it otherwise).
    pub(super) async fn after_run_ended(
        &self,
        run: &RunId,
        ended: RunStatus,
        services_through: Option<i64>,
    ) -> Result<(), SchedulerError> {
        // The one line for the ending's teardown, after it was tried: the
        // drain retries what is left, and logs at debug while a Service is
        // kept and at WARN when a try fails.
        if let Some(through) = services_through {
            match self.teardown_service_units(run, through).await {
                Ok(None) => {}
                Ok(Some(held)) if held.is_empty() => tracing::info!(
                    run = %run.0,
                    "shared services torn down: the Run ended {ended:?}"
                ),
                Ok(Some(held)) => tracing::info!(
                    run = %run.0,
                    held = %held.join(", "),
                    "shared services torn down: the Run ended {ended:?}; the Services of the \
                     held ones are kept while a Step that uses them may still run, and removed \
                     after"
                ),
                Err(e) => tracing::warn!(
                    run = %run.0,
                    error = %e,
                    "shared services teardown failed after the Run ended {ended:?}; retried"
                ),
            }
        }
        if let Some((group, _)) = self.db.run_concurrency(run).await? {
            self.db.release_slot(&group, run).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{journalled_reason, shared_service_failures, SHARED_SERVICE_FAILED};
    use crate::{EventKind, EventPayload, RunId, Timestamp};

    fn failed(take: i64, service: &str, reason: &str) -> EventKind {
        EventKind {
            version: 1,
            run: RunId("run-1".into()),
            kind: EventPayload::Raw(serde_json::json!({
                "event": SHARED_SERVICE_FAILED,
                "take": take,
                "service": service,
                "reason": reason,
            })),
            at: Timestamp(0),
        }
    }

    /// A Rerun's Take reads only its own service failures: the earlier
    /// Take's `db` failed, and the newer Take's `db`, failed with no entry
    /// journalled, has no reason (its Steps say "never became ready"); an
    /// earlier Take's entry journalled after the newer Take's does not
    /// replace it.
    /// Kills: a Step of the newer Take whose failure gives the earlier
    /// Take's reason.
    #[test]
    fn a_take_reads_only_its_own_service_failures() {
        let older = failed(1, "db", "its launch was refused: Take 1");
        assert!(shared_service_failures(std::slice::from_ref(&older), 2).is_empty());
        let events = [
            older.clone(),
            failed(2, "db", "not ready within 300 s: Take 2"),
            failed(1, "db", "its launch was refused: Take 1, again"),
        ];
        let newer = shared_service_failures(&events, 2);
        assert_eq!(newer.len(), 1);
        assert_eq!(newer["db"], "not ready within 300 s: Take 2");
        assert_eq!(
            shared_service_failures(&events, 1)["db"],
            "its launch was refused: Take 1, again"
        );
    }

    /// The journal keeps at most 1 KB of a failure reason, cut on a char
    /// boundary: a reason whose 1024th byte is inside a character keeps
    /// the characters before it.
    /// Kills: a cut at byte 1024 that panics inside a multibyte character.
    #[test]
    fn a_journalled_reason_is_cut_to_1_kb_on_a_char_boundary() {
        let short = "not ready within 300 s: Unschedulable";
        assert_eq!(journalled_reason(short), short);
        // 1023 ASCII bytes, then 'é' (2 bytes) straddles byte 1024.
        let reason = format!("{}é and more", "a".repeat(1023));
        assert!(!reason.is_char_boundary(1024));
        let cut = journalled_reason(&reason);
        assert_eq!(cut.len(), 1023);
        assert_eq!(cut, "a".repeat(1023));
        // A 3-byte character at bytes 1022..1025 is dropped whole.
        let reason = format!("{}€", "a".repeat(1022));
        assert_eq!(journalled_reason(&reason), "a".repeat(1022));
        // Exactly 1 KB of 2-byte characters is kept whole.
        let reason = "é".repeat(512);
        assert_eq!(journalled_reason(&reason), reason);
    }
}
