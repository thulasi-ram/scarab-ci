//! The converged driver's health (git-bug afa9f07), which `/livez` reads.
//! The driver loop that feeds it is `serve::converged`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scarab_engine::LeaderPulse;

use crate::base::config::{STALLED_AFTER, STALL_CUTOFF};

/// What the converged driver is doing (git-bug afa9f07): its two loops and
/// the two limits they are held to. `/livez` reads it.
#[derive(Debug)]
pub struct DriverHealth {
    /// The scheduler's cycle.
    pub(crate) cycle: LoopHealth,
    /// The task that posts commit statuses. It never pauses for as long as a
    /// limit, so a pause does not look like a stall, and a forge that does not
    /// answer is progress once for each post.
    pub(crate) status_posts: LoopHealth,
    stall_cutoff: Duration,
    stalled_after: Duration,
}

/// One loop of the driver: when it last made progress, which part runs now,
/// how often it was cut off, and whether this replica held the scheduler lease
/// when the loop last asked for it.
/// Times are monotonic, so a wall-clock step neither hides a stall nor
/// fakes one.
#[derive(Debug)]
pub(crate) struct LoopHealth {
    pulse: Arc<LeaderPulse>,
    leg: Mutex<&'static str>,
    legs_entered: AtomicU64,
    progress: Mutex<Progress>,
    cut_off: AtomicU64,
}

#[derive(Debug)]
struct Progress {
    /// Lease asks plus parts entered, when progress was last seen.
    mark: u64,
    at: tokio::time::Instant,
}

impl DriverHealth {
    /// A driver that has not run yet counts as having made progress now,
    /// so a process that just started is live.
    pub fn new() -> Self {
        Self::with_limits(STALL_CUTOFF, STALLED_AFTER)
    }

    /// [`new`](Self::new) with the limits the operator set: a cycle with
    /// no progress for `stall_cutoff` is cut off, and `/livez` fails after
    /// `stalled_after` without progress.
    pub fn with_limits(stall_cutoff: Duration, stalled_after: Duration) -> Self {
        DriverHealth {
            cycle: LoopHealth::new(),
            status_posts: LoopHealth::new(),
            stall_cutoff,
            stalled_after,
        }
    }

    /// How long a cycle may go without progress before it is cut off.
    pub fn stall_cutoff(&self) -> Duration {
        self.stall_cutoff
    }

    /// How long the driver may go without progress before `/livez` fails.
    pub fn stalled_after(&self) -> Duration {
        self.stalled_after
    }

    /// What the scheduler records each time it asks for its lease.
    pub fn pulse(&self) -> Arc<LeaderPulse> {
        self.cycle.pulse()
    }

    /// How long ago the cycle last made progress, while this replica holds
    /// the scheduler lease; `None` while another one does, or none.
    pub(crate) fn leader_idle(&self) -> Option<Duration> {
        self.cycle.holds_lease().then(|| self.cycle.observe())
    }

    /// Why the driver counts as stalled, or `None`: one of its loops has made
    /// no progress for more than `stalled_after`. Every replica's driver runs
    /// a cycle each interval, leader or not, so this holds for a replica
    /// waiting to take the lease over too: a stuck one could not take over.
    pub fn stalled(&self, stalled_after: Duration) -> Option<String> {
        let idle = self.cycle.observe();
        if idle > stalled_after {
            let role = if self.cycle.holds_lease() {
                "holds the scheduler lease"
            } else {
                "does not hold the scheduler lease"
            };
            return Some(format!(
                "the scheduler driver {role} and has made no progress for {}s (last in: {})",
                idle.as_secs(),
                self.cycle.leg()
            ));
        }
        // A driver with no forge never starts this one.
        let posts = &self.status_posts;
        let idle = posts.started().then(|| posts.observe())?;
        (idle > stalled_after).then(|| {
            format!(
                "the task that posts commit statuses has made no progress for {}s (last in: {})",
                idle.as_secs(),
                posts.leg()
            )
        })
    }
}

impl LoopHealth {
    pub(crate) fn new() -> Self {
        LoopHealth {
            pulse: Arc::new(LeaderPulse::default()),
            leg: Mutex::new("start"),
            legs_entered: AtomicU64::new(0),
            progress: Mutex::new(Progress {
                mark: 0,
                at: tokio::time::Instant::now(),
            }),
            cut_off: AtomicU64::new(0),
        }
    }

    pub(crate) fn enter(&self, leg: &'static str) {
        *self.leg.lock().unwrap_or_else(|p| p.into_inner()) = leg;
        self.legs_entered.fetch_add(1, Ordering::Relaxed);
    }

    fn started(&self) -> bool {
        self.legs_entered.load(Ordering::Relaxed) > 0
    }

    /// What the scheduler of this loop records each ask for the lease in.
    pub(crate) fn pulse(&self) -> Arc<LeaderPulse> {
        self.pulse.clone()
    }

    /// Whether this replica held the scheduler lease when the loop last asked.
    fn holds_lease(&self) -> bool {
        self.pulse.held()
    }

    /// Count a pass that was cut off.
    pub(crate) fn count_cut_off(&self) {
        self.cut_off.fetch_add(1, Ordering::Relaxed);
    }

    /// How many passes were cut off since the process started.
    pub(crate) fn cut_off(&self) -> u64 {
        self.cut_off.load(Ordering::Relaxed)
    }

    pub(crate) fn leg(&self) -> &'static str {
        *self.leg.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Notes any progress since the last look, and returns how long ago
    /// progress was last seen.
    pub(crate) fn observe(&self) -> Duration {
        let mark = self.pulse.asks() + self.legs_entered.load(Ordering::Relaxed);
        let now = tokio::time::Instant::now();
        let mut p = self.progress.lock().unwrap_or_else(|p| p.into_inner());
        if mark != p.mark {
            p.mark = mark;
            p.at = now;
        }
        now.saturating_duration_since(p.at)
    }
}

impl Default for DriverHealth {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/livez` fails for any replica whose driver stopped making progress,
    /// leader or not.
    #[tokio::test(start_paused = true)]
    async fn stalled_for_any_replica_without_progress() {
        let driver = DriverHealth::new();
        tokio::time::advance(Duration::from_secs(300)).await;
        let why = driver
            .stalled(STALLED_AFTER)
            .expect("a stuck non-leader is stalled");
        assert!(why.contains("does not hold the scheduler lease"), "{why}");

        driver.pulse().record(true);
        assert_eq!(
            driver.stalled(STALLED_AFTER),
            None,
            "it just asked for the lease"
        );
        driver.cycle.enter("scheduler tick");
        assert_eq!(driver.stalled(STALLED_AFTER), None, "it entered a part");
        tokio::time::advance(STALLED_AFTER).await;
        assert_eq!(driver.stalled(STALLED_AFTER), None, "at the bound");
        tokio::time::advance(Duration::from_secs(1)).await;
        let why = driver.stalled(STALLED_AFTER).expect("stalled");
        assert!(
            why.contains("91s") && why.contains("scheduler tick"),
            "{why}"
        );

        driver.pulse().record(true);
        assert_eq!(driver.stalled(STALLED_AFTER), None, "progress again");
        tokio::time::advance(Duration::from_secs(120)).await;
        // Asking for the lease and not getting it is progress too.
        driver.pulse().record(false);
        assert_eq!(driver.stalled(STALLED_AFTER), None, "asked, not granted");
    }

    /// A blocked task that posts commit statuses fails `/livez` while the
    /// cycle goes on. A driver that never started one is not stalled by it.
    #[tokio::test(start_paused = true)]
    async fn stalled_when_only_the_status_posts_are_stuck() {
        let driver = DriverHealth::new();
        let wait = async || {
            tokio::time::advance(STALLED_AFTER + Duration::from_secs(1)).await;
            driver.cycle.enter("scheduler tick");
        };
        wait().await;
        assert_eq!(driver.stalled(STALLED_AFTER), None, "it has no such task");

        driver.status_posts.enter("forge status drain");
        assert_eq!(driver.stalled(STALLED_AFTER), None, "a post is progress");
        wait().await;
        let why = driver.stalled(STALLED_AFTER).expect("stalled");
        assert!(why.contains("posts commit statuses"), "{why}");
    }
}
