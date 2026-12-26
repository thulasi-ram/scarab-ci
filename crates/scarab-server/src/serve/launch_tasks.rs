//! The tasks the converged driver launches and follows Steps in, apart from
//! its cycle (git-bug f234f79).
//!
//! On k8s a finished Step's workspace is saved inside the poll that sees it
//! end, which can take minutes on slow storage. The cycle asks for the
//! scheduler lease and admits Steps, so it hands that work over here and
//! never waits for it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use scarab_engine::{
    AttemptWakes, ClaimedLaunch, Clock, Db, Executor, LaunchSlots, Scheduler, Supervision,
    TickHealth, WorkspaceSnapshots,
};
use tokio::task::JoinSet;

/// How many launches one replica drives at once. Each holds a Postgres
/// connection only for one statement at a time. The k8s executor saves fewer
/// ended Steps than this at once, so slow saves never take every slot.
const LAUNCH_SLOTS: usize = 16;

/// What every [`Scheduler`] of one driver process is built from: its ports,
/// its settings, and the memory that outlives a cycle.
pub(super) struct SchedulerParts {
    pub(super) db: Arc<dyn Db>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) executor: Arc<dyn Executor>,
    pub(super) snapshots: Option<Arc<dyn WorkspaceSnapshots>>,
    pub(super) owner: String,
    pub(super) visibility_ms: i64,
    pub(super) step_timeout_ms: i64,
    pub(super) project_run_cap: Option<u32>,
    pub(super) depot_outage_wait_ms: i64,
    /// False on k8s with no results egress
    /// ([`Scheduler::with_results_collected`]).
    pub(super) collects_results: bool,
    /// Per process (ADR-0056): it lets a resumed control plane recognise the
    /// attempts it did NOT launch and emit `AttemptReadopted` exactly once.
    pub(super) supervision: Supervision,
    /// Per process (ADR-0059): it dates each run's current failure streak,
    /// and a per-cycle map would never reach the dead-letter bound.
    pub(super) health: TickHealth,
    pub(super) wakes: AttemptWakes,
}

impl SchedulerParts {
    pub(super) fn scheduler(&self) -> Scheduler<'_> {
        let scheduler = Scheduler::new(&*self.db, &*self.clock, &*self.executor, &self.owner)
            .with_results_collected(self.collects_results)
            // Cache-key resolution at launch (ADR-0065 s1) rides the same
            // oracle the rerun-widening legs use; `None` = the cache is
            // silently off.
            .with_snapshots(self.snapshots.as_deref())
            .with_outbox_visibility_ms(self.visibility_ms)
            .with_default_step_timeout_ms(self.step_timeout_ms)
            .with_depot_outage_wait_ms(self.depot_outage_wait_ms)
            .with_supervision(self.supervision.clone())
            .with_tick_health(self.health.clone())
            .with_attempt_wakes(self.wakes.clone());
        match self.project_run_cap {
            Some(cap) => scheduler.with_project_run_cap(cap),
            None => scheduler,
        }
    }
}

/// The driver's [`LaunchSlots`]: a task for each launch, at most
/// [`LAUNCH_SLOTS`] at once. Dropping it aborts them, which each launch
/// tolerates like a crash at that point (ADR-0047).
pub(super) struct LaunchTasks {
    parts: Arc<SchedulerParts>,
    /// How long one launch may take before it is cut off.
    limit: Duration,
    running: Mutex<JoinSet<()>>,
}

impl LaunchTasks {
    pub(super) fn new(parts: Arc<SchedulerParts>, limit: Duration) -> Self {
        LaunchTasks {
            parts,
            limit,
            running: Mutex::new(JoinSet::new()),
        }
    }

    fn running(&self) -> std::sync::MutexGuard<'_, JoinSet<()>> {
        self.running.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl LaunchSlots for LaunchTasks {
    /// Panics when a launch did, so the driver stops and the process
    /// restarts, as for a panic in the cycle itself.
    fn free(&self) -> u32 {
        let mut running = self.running();
        while let Some(ended) = running.try_join_next() {
            if let Err(e) = ended {
                if e.is_panic() {
                    std::panic::resume_unwind(e.into_panic());
                }
            }
        }
        LAUNCH_SLOTS.saturating_sub(running.len()) as u32
    }

    fn start(&self, launch: ClaimedLaunch) {
        let parts = self.parts.clone();
        let limit_ms = self.limit.as_millis() as u64;
        self.running().spawn(async move {
            let driven = parts
                .scheduler()
                .with_launch_limit_ms(limit_ms)
                .drive_launch(launch)
                .await;
            if let Err(e) = driven {
                tracing::warn!(error = %e, "driving a launch failed; it is tried again");
            }
        });
    }
}
