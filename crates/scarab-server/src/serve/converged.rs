//! Converged in-process driver (ADR-0016): run the scheduler + executor roles as
//! a background loop in the same process as the API. Postgres (the outbox) is the
//! coordination bus, so "scale out" later is just running these roles as separate
//! replicas — no code change.
//!
//! The loop repeatedly ticks the pure [`Scheduler`] across every active run:
//! admit ready work → reconcile launch intents on the executor → advance runs to
//! terminal. Each tick reads durable state, so it is crash-safe and idempotent.
//! Launching and following Steps runs in tasks beside the loop
//! ([`LaunchTasks`]), and so does posting commit statuses ([`StatusPosts`]):
//! a slow save or a forge that does not answer holds up no Run.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use scarab_engine::{
    AttemptWakes, Clock, Db, Executor, LaunchSlots, SchedulerError, ServiceStatus, StepStatus,
    Supervision, TickHealth, WorkspaceSnapshots,
};
use scarab_forge::ForgePort;
use scarab_identity::IdentityStore;

use crate::exec::infra_observer::{live_fences, InfraObserver};
use crate::exec::log_tail::LogTailer;
use crate::launch::forge_status::{drain_forge_statuses, drain_forge_statuses_telling};
use crate::logs::LogService;
use crate::serve::launch_tasks::{LaunchTasks, SchedulerParts};
use crate::state::health::{DriverHealth, LoopHealth};

/// Run one converged cycle across all active runs: tick the scheduler, ensure a
/// live log tail is running for every in-flight step (if a `tailer` is wired),
/// then (if a `forge` is wired) post any pending commit statuses back, naming
/// people in them by their handle in `identities`. Launches are driven inside
/// the cycle, one after another, and the statuses are posted when it returns.
/// The driver does both beside its cycle ([`spawn_driver`]).
// Wiring seam: all inputs are distinct composition-root dependencies (see
// `spawn_driver`); a config struct would only add indirection.
#[allow(clippy::too_many_arguments)]
pub async fn tick_once(
    db: &Arc<dyn Db>,
    clock: &Arc<dyn Clock>,
    executor: &Arc<dyn Executor>,
    snapshots: Option<&Arc<dyn WorkspaceSnapshots>>,
    forge: Option<&Arc<dyn ForgePort>>,
    identities: &Arc<dyn IdentityStore>,
    tailer: Option<&LogTailer>,
    observer: Option<&InfraObserver>,
    owner: &str,
    visibility_ms: i64,
    step_timeout_ms: i64,
    project_run_cap: Option<u32>,
    public_url: &str,
    supervision: &Supervision,
    health: &TickHealth,
) -> Result<(), SchedulerError> {
    let parts = SchedulerParts {
        db: db.clone(),
        clock: clock.clone(),
        executor: executor.clone(),
        snapshots: snapshots.cloned(),
        owner: owner.to_string(),
        visibility_ms,
        step_timeout_ms,
        project_run_cap,
        depot_outage_wait_ms: scarab_engine::DEFAULT_DEPOT_OUTAGE_WAIT_MS,
        collects_results: true,
        supervision: supervision.clone(),
        health: health.clone(),
        wakes: AttemptWakes::new(),
    };
    tick_cycle(&LoopHealth::new(), &parts, None, tailer, observer).await?;
    if let Some(forge) = forge {
        drain_forge_statuses(
            &**forge,
            &**identities,
            &**db,
            owner,
            STATUS_BATCH,
            STATUS_VISIBILITY_MS,
            public_url,
        )
        .await?;
    }
    Ok(())
}

/// [`tick_once`] without the commit statuses, recording in `driver` which
/// part of the cycle runs (so a cycle cut off at its deadline can say where it
/// stalled) and whether this replica holds the scheduler lease (git-bug
/// afa9f07). Launches go to `slots` when it is given.
async fn tick_cycle(
    driver: &LoopHealth,
    parts: &SchedulerParts,
    slots: Option<&dyn LaunchSlots>,
    tailer: Option<&LogTailer>,
    observer: Option<&InfraObserver>,
) -> Result<(), SchedulerError> {
    let db = &parts.db;
    // Per-run tick errors the engine isolated (ADR-0059; originally git-bug
    // 6825830 for reconcile_services alone) come back here — the pure engine
    // does not log; the driver, which owns tracing, surfaces them without
    // aborting the tick.
    driver.enter("scheduler tick");
    let isolated = parts
        .scheduler()
        .with_leader_pulse(driver.pulse())
        .with_launch_slots(slots)
        .tick_all()
        .await?;
    for (run, e) in &isolated {
        tracing::warn!(
            run = %run.0, error = %e,
            "per-run tick leg failed; run skipped this cycle, retried next \
             (dead-letters if it keeps failing — ADR-0059)"
        );
    }
    // Log tail (ADR-0013): pull each running step's stdout/stderr into the log
    // pipeline. Best-effort and idempotent per fence — the tailer dedups, so
    // re-ensuring every tick just no-ops for streams already in flight.
    if let Some(tailer) = tailer {
        driver.enter("log tails");
        let steps = ensure_log_tails(db, tailer).await;
        if let Err(e) = &steps {
            tracing::warn!(error = %e, "ensuring log tails failed");
        }
        // Shared-service log tails (ADR-0058 evidence): same best-effort channel,
        // keyed on the service instance instead of a step fence.
        let services = ensure_service_tails(db, tailer).await;
        if let Err(e) = &services {
            tracing::warn!(error = %e, "ensuring service log tails failed");
        }
        // Read once more each tail whose unit ended since the last pass, so a
        // short step that finished during a retry backoff keeps its output
        // (git-bug 1dee2f3).
        tailer.end_pass(steps.is_ok() && services.is_ok());
        // Every 30 s: settle units that left Running and read once more the
        // units no tail here saw end. Database work and spawned reads only.
        tailer.sweep().await;
    }
    // Infra observation (ADR-0068): narrate why an in-flight step has no logs
    // yet. Runs on its own 30s cadence inside the observer, so calling it every
    // tick is cheap; best-effort, and it never influences a verdict.
    if let Some(observer) = observer {
        driver.enter("infra observation");
        if let Err(e) = observe_infra(db, observer).await {
            tracing::warn!(error = %e, "infra observation failed");
        }
    }
    Ok(())
}

/// How many messages of each kind one pass of the status drain claims.
const STATUS_BATCH: u32 = 32;

/// How long a status whose post failed waits for its next try.
const STATUS_VISIBILITY_MS: i64 = 30_000;

/// The longest the status drain waits for a cycle to end before it runs
/// anyway: a cycle can take minutes over many Runs, or hang.
const LONGEST_STATUS_PAUSE: Duration = Duration::from_secs(2);

/// What posts the pending commit statuses (git-bug 31b826c). Every replica
/// has one, scheduler leader or not: the claim on a message keeps two of them
/// off it, and [`drain_forge_statuses_telling`] says what else holds when
/// several post at once. The driver runs it in a task of its own, since a
/// forge that drops packets costs each post its connect timeout.
struct StatusPosts {
    forge: Arc<dyn ForgePort>,
    identities: Arc<dyn IdentityStore>,
    db: Arc<dyn Db>,
    owner: String,
    public_url: String,
}

impl StatusPosts {
    /// Post one batch, recording each post in `health` as progress. What fails
    /// stays on the outbox for a later pass (at-least-once, idempotent).
    async fn pass(&self, health: &LoopHealth) {
        const LEG: &str = "forge status drain";
        health.enter(LEG);
        if let Err(e) = drain_forge_statuses_telling(
            &*self.forge,
            &*self.identities,
            &*self.db,
            &self.owner,
            STATUS_BATCH,
            STATUS_VISIBILITY_MS,
            &self.public_url,
            &|| health.enter(LEG),
        )
        .await
        {
            tracing::warn!(error = %e, "forge status drain failed");
        }
    }
}

/// Ensure a log tail is running for every currently-running step across all
/// active runs. Reads durable state each tick, so it re-attaches a tail after a
/// control-plane restart (the tailer's dedup keeps it from starting twice).
async fn ensure_log_tails(db: &Arc<dyn Db>, tailer: &LogTailer) -> Result<(), SchedulerError> {
    for run in db.active_runs().await? {
        for step in db.steps_of_run(&run).await? {
            if step.status == StepStatus::Running {
                tailer.ensure(&step);
                // Also tail each authored sidecar service (ADR-0058), co-located in
                // the step's Pod as container `service-{i}`. Enumerating the step
                // spec's `services:` and addressing `service-{i}` by index
                // naturally excludes the framework sidecars (results-egress
                // `scarab-results-egress`, workspace `scarab-workspace-*`), which
                // carry distinct names — so their output never mixes into a step's
                // sidecar streams. Best-effort + idempotent per fence (the tailer
                // dedups), like `ensure` itself; a step with no stored spec (a gate)
                // has no services.
                if let Some(spec) = db.step_spec(&run, &step.step).await? {
                    for i in 0..spec.services.len() {
                        tailer.ensure_sidecar(&step, i);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Observe the backend condition of every in-flight step across all active runs,
/// then retire the fences that are no longer in flight (ADR-0068).
///
/// The retire pass is not bookkeeping — it is what emits the closing event for a
/// step that ended *while* wedged, which is the usual way a wedged step ends: the
/// retry budget or the timeout kills it rather than it recovering. Computing the
/// live set from the same pass that observed keeps the two consistent within a
/// tick.
async fn observe_infra(db: &Arc<dyn Db>, observer: &InfraObserver) -> Result<(), SchedulerError> {
    let mut live = Vec::new();
    for run in db.active_runs().await? {
        for step in db.steps_of_run(&run).await? {
            if step.status == StepStatus::Running {
                if let Err(e) = observer.observe(&step).await {
                    tracing::warn!(
                        run = %run.0, step = %step.step.0, error = %e,
                        "observing infra condition failed; retried next cycle"
                    );
                }
                live.push(step);
            }
        }
    }
    if let Err(e) = observer.retire(&live_fences(&live)).await {
        tracing::warn!(error = %e, "retiring infra observations failed");
    }
    Ok(())
}

/// Ensure a best-effort log tail for every **live shared service** of the
/// current Take across all active runs (ADR-0058). Only the current Take's
/// instances are tailed (a Rerun's prior Take is being torn down); an instance
/// without a launch handle, or not yet ready, is skipped and picked up a later
/// tick. Idempotent per instance — the tailer dedups.
async fn ensure_service_tails(db: &Arc<dyn Db>, tailer: &LogTailer) -> Result<(), SchedulerError> {
    for run in db.active_runs().await? {
        let services = db.run_services(&run).await?;
        let Some(current_take) = services.iter().map(|s| s.take).max() else {
            continue;
        };
        for s in services {
            if s.take != current_take {
                continue;
            }
            // A tail needs a launched Pod; readiness is when the container is up
            // and producing logs. `Starting` has no Pod-log yet; terminal states
            // have nothing more to add.
            if !matches!(s.status, ServiceStatus::Ready | ServiceStatus::Running) {
                continue;
            }
            if let Some(handle) = &s.handle {
                tailer.ensure_service(&run, s.take, &s.name, handle);
            }
        }
    }
    Ok(())
}

/// Spawn the background driver: tick, sleep `interval`, repeat. Returns the task
/// handle (abort it to stop). A failed tick is logged and retried next interval —
/// forward progress resumes from durable state.
///
/// When `logs` is supplied the driver also runs the log-tail source (ADR-0013):
/// each tick it ensures a best-effort tail into that [`LogService`] for every
/// running step, using the same `executor` as the launch path.
///
/// When `forge` is supplied a second task posts the commit statuses: one pass
/// at the end of each cycle, as soon as when the cycle did it itself, and one
/// every [`LONGEST_STATUS_PAUSE`] while a cycle goes on for longer. A cycle
/// that ends during a pass is followed by one more. The pass has the driver's
/// stall cutoff to itself. Its progress is apart from the cycle's, so neither
/// hides that the other is stuck, and `/livez` reads both. It stops with the
/// driver, and a panic in it stops the driver.
// Wiring seam: all inputs are distinct composition-root dependencies, so bundling
// them into a config struct would only add indirection.
#[allow(clippy::too_many_arguments)]
pub fn spawn_driver(
    db: Arc<dyn Db>,
    clock: Arc<dyn Clock>,
    executor: Arc<dyn Executor>,
    snapshots: Option<Arc<dyn WorkspaceSnapshots>>,
    forge: Option<Arc<dyn ForgePort>>,
    identities: Arc<dyn IdentityStore>,
    logs: Option<Arc<LogService>>,
    owner: String,
    interval: Duration,
    visibility_ms: i64,
    step_timeout_ms: i64,
    project_run_cap: Option<u32>,
    depot_outage_wait_ms: i64,
    public_url: String,
    collects_results: bool,
    driver: Arc<DriverHealth>,
    wakes: AttemptWakes,
) -> tokio::task::JoinHandle<()> {
    // Claim-to-tail lease (ADR-0051): with 2+ replicas, only the fence's
    // lease holder tails a step — deduping ingestion and spreading log I/O.
    // Revoking and purging value ledgers is not part of the cycle: it makes
    // forge calls, and runs as a task of its own (`spawn_ledger_sweeper`).
    let tailer = logs
        .map(|logs| LogTailer::new(executor.clone(), logs, db.clone()).with_owner(owner.clone()));
    // Infra observation (ADR-0068) is unconditional: unlike the log tail it needs
    // no object store, and the failures it exists to explain are exactly the ones
    // that produce no logs to store.
    let observer = InfraObserver::new(executor.clone(), db.clone(), clock.clone());
    let parts = Arc::new(SchedulerParts {
        db,
        clock,
        executor,
        snapshots,
        owner,
        visibility_ms,
        step_timeout_ms,
        project_run_cap,
        depot_outage_wait_ms,
        collects_results,
        supervision: Supervision::new(),
        health: TickHealth::new(),
        wakes,
    });
    let stall_cutoff = driver.stall_cutoff();
    let posts = forge.map(|forge| StatusPosts {
        forge,
        identities,
        db: parts.db.clone(),
        owner: parts.owner.clone(),
        public_url,
    });
    let ctx = Arc::new(CycleInputs {
        driver: driver.clone(),
        // A launch gets as long as a cycle may go without progress: it was
        // part of one before it had a task of its own.
        launches: LaunchTasks::new(parts.clone(), stall_cutoff),
        parts,
        tailer,
        observer,
    });
    let looping = tokio::spawn(async move {
        // Both stop when this task does: dropping the set aborts them.
        let mut loops = tokio::task::JoinSet::new();
        // Keeps one permit, so a cycle that ends during a pass is not missed.
        let cycle_ended = Arc::new(tokio::sync::Notify::new());
        if let Some(posts) = posts {
            let (driver, cycle_ended) = (driver.clone(), cycle_ended.clone());
            loops.spawn(async move {
                let health = &driver.status_posts;
                let pause = || async {
                    let ended = cycle_ended.notified();
                    let _ = tokio::time::timeout(LONGEST_STATUS_PAUSE, ended).await;
                };
                drive(health, pause, stall_cutoff, || {
                    let posts = &posts;
                    async move {
                        posts.pass(health).await;
                        Ok(())
                    }
                })
                .await
            });
        }
        loops.spawn(async move {
            let pause = || tokio::time::sleep(interval);
            drive(&driver.cycle, pause, stall_cutoff, || {
                let (ctx, cycle_ended) = (ctx.clone(), cycle_ended.clone());
                async move {
                    let ticked = ctx.run().await;
                    // Also after a cycle that failed: the statuses do not
                    // depend on it.
                    cycle_ended.notify_one();
                    ticked
                }
            })
            .await
        });
        // Neither loop returns, so this is a panic: pass it on.
        if let Some(Err(e)) = loops.join_next().await {
            if e.is_panic() {
                std::panic::resume_unwind(e.into_panic());
            }
        }
    });
    // A driver that stops (a panic, or the loop returning) leaves runs
    // pending with nothing logged (git-bug afa9f07): shut the process down
    // through its graceful path, which then exits non-zero, so Kubernetes
    // starts a new one. Aborting the returned handle at shutdown aborts the
    // loop with it and signals nothing.
    tokio::spawn(supervise(looping, |why| {
        tracing::error!(
            why = %why,
            "the converged scheduler driver stopped; shutting down so the process restarts"
        );
        signal_driver_stopped();
    }))
}

/// Everything one driver cycle reads, shared by every cycle.
struct CycleInputs {
    driver: Arc<DriverHealth>,
    parts: Arc<SchedulerParts>,
    launches: LaunchTasks,
    tailer: Option<LogTailer>,
    observer: InfraObserver,
}

impl CycleInputs {
    async fn run(&self) -> Result<(), SchedulerError> {
        tick_cycle(
            &self.driver.cycle,
            &self.parts,
            Some(&self.launches),
            self.tailer.as_ref(),
            Some(&self.observer),
        )
        .await
    }
}

/// How often the driver checks a running cycle for progress.
const PROGRESS_CHECK: Duration = Duration::from_secs(1);

/// Run `cycle`, wait for `pause`, repeat (git-bug afa9f07). A cycle that
/// makes no progress for `stall_cutoff` is cut off with a WARN naming the part
/// it was in, and the next cycle starts after the pause; a cycle that keeps
/// making progress runs as long as it takes. A pause has no limit. Never
/// returns.
async fn drive<F, P>(
    health: &LoopHealth,
    mut pause: impl FnMut() -> P,
    stall_cutoff: Duration,
    mut cycle: impl FnMut() -> F,
) where
    F: std::future::Future<Output = Result<(), SchedulerError>>,
    P: std::future::Future<Output = ()>,
{
    loop {
        health.enter("start");
        let run = cycle();
        tokio::pin!(run);
        let mut check = tokio::time::interval(PROGRESS_CHECK);
        loop {
            tokio::select! {
                result = &mut run => {
                    if let Err(e) = result {
                        tracing::warn!(error = %e, "converged driver tick failed");
                    }
                    break;
                }
                _ = check.tick() => {
                    if health.observe() > stall_cutoff {
                        health.count_cut_off();
                        tracing::warn!(
                            part = health.leg(),
                            stalled_secs = stall_cutoff.as_secs(),
                            "a converged driver cycle made no progress within its limit; it was \
                             cut off and the next cycle starts"
                        );
                        break;
                    }
                }
            }
        }
        pause().await;
    }
}

static DRIVER_STOPPED: AtomicBool = AtomicBool::new(false);
static DRIVER_STOPPED_NOTIFY: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Mark the driver stopped and wake every [`driver_stopped`] waiter.
fn signal_driver_stopped() {
    DRIVER_STOPPED.store(true, Ordering::SeqCst);
    DRIVER_STOPPED_NOTIFY.notify_waiters();
}

/// Resolves once the converged driver has stopped (git-bug afa9f07); never
/// in a process whose driver keeps running. `main` treats it as a shutdown
/// signal.
pub async fn driver_stopped() {
    loop {
        let notified = DRIVER_STOPPED_NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if DRIVER_STOPPED.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// Whether the converged driver stopped: `main` exits non-zero after its
/// graceful shutdown when it did.
pub fn driver_has_stopped() -> bool {
    DRIVER_STOPPED.load(Ordering::SeqCst)
}

/// Wait for `task` to end, then call `on_end` with how it ended. Dropping
/// the returned future (an abort at shutdown) aborts `task` too.
pub async fn supervise(task: tokio::task::JoinHandle<()>, on_end: impl FnOnce(String)) {
    struct AbortOnDrop(tokio::task::JoinHandle<()>);
    impl Drop for AbortOnDrop {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut task = AbortOnDrop(task);
    let why = match (&mut task.0).await {
        Ok(()) => "the loop returned".to_string(),
        Err(e) if e.is_panic() => {
            let payload = e.into_panic();
            let text = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "no message".to_string());
            format!("it panicked: {text}")
        }
        Err(e) => format!("it was cancelled: {e}"),
    };
    on_end(why);
}

#[cfg(test)]
mod driver_tests {
    use super::*;
    use crate::base::config::STALL_CUTOFF;
    use std::sync::atomic::AtomicUsize;

    /// git-bug afa9f07: a cycle that makes no progress is cut off after
    /// the stall cutoff and the next cycle runs; a cycle that keeps making
    /// progress is never cut, however long it takes.
    #[tokio::test(start_paused = true)]
    async fn a_stuck_cycle_is_cut_off_and_a_slow_one_is_not() {
        let driver = LoopHealth::new();
        let runs = AtomicUsize::new(0);
        let finished = AtomicUsize::new(0);
        let pause = || tokio::time::sleep(Duration::from_millis(500));
        let looping = drive(&driver, pause, STALL_CUTOFF, || {
            let n = runs.fetch_add(1, Ordering::SeqCst);
            let (driver, finished) = (&driver, &finished);
            async move {
                match n {
                    // Stuck: never returns, makes no progress.
                    0 => {
                        driver.enter("log tails");
                        std::future::pending::<()>().await;
                    }
                    // Slow but working: 5 minutes, asking for the lease
                    // every 10 seconds as a leader leg does.
                    1 => {
                        for _ in 0..30 {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                            driver.pulse().record(true);
                        }
                    }
                    _ => return Ok(()),
                }
                // Reached only by the slow cycle: the stuck one never returns.
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        });
        tokio::select! {
            () = looping => unreachable!("drive never returns"),
            () = async {
                while runs.load(Ordering::SeqCst) < 3 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            } => {}
        }
        assert_eq!(
            finished.load(Ordering::SeqCst),
            1,
            "the slow cycle finished: it was not cut"
        );
        assert_eq!(driver.cut_off(), 1);
    }

    /// A driver task that panics or returns is reported; aborting the
    /// supervisor aborts the task and reports nothing.
    #[tokio::test]
    async fn a_driver_that_stops_is_reported_and_an_abort_is_not() {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx2 = tx.clone();
        supervise(tokio::spawn(async { panic!("boom") }), move |why| {
            tx.send(why).unwrap()
        })
        .await;
        assert!(rx.recv().unwrap().contains("panicked: boom"));
        supervise(tokio::spawn(async {}), move |why| tx2.send(why).unwrap()).await;
        assert!(rx.recv().unwrap().contains("returned"));

        let (started_tx, started) = tokio::sync::oneshot::channel::<()>();
        let inner = tokio::spawn(async move {
            let _keep = started_tx;
            std::future::pending::<()>().await;
        });
        let watcher = tokio::spawn(supervise(inner, |_| panic!("an abort must not report")));
        tokio::task::yield_now().await;
        watcher.abort();
        assert!(watcher.await.unwrap_err().is_cancelled());
        // The inner task was aborted with it: its sender is dropped.
        assert!(started.await.is_err());
    }

    /// The stop signal wakes a waiter that started before it and resolves
    /// at once for one that starts after.
    #[tokio::test]
    async fn driver_stopped_wakes_early_and_late_waiters() {
        let early = tokio::spawn(driver_stopped());
        tokio::task::yield_now().await;
        assert!(!driver_has_stopped());
        signal_driver_stopped();
        tokio::time::timeout(Duration::from_secs(1), early)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), driver_stopped())
            .await
            .unwrap();
        assert!(driver_has_stopped());
    }
}
