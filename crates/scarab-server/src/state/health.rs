//! The converged driver's health (git-bug afa9f07), which `/livez` reads.
//! The driver loop that feeds it is `serve::converged`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use scarab_engine::LeaderPulse;

use crate::base::config::{STALLED_AFTER, STALL_CUTOFF};

/// What the converged driver is doing (git-bug afa9f07): when it last made
/// progress, which part of the cycle runs now, whether this replica held
/// the scheduler lease when it last asked for it, and the two limits it is
/// held to. `/livez` reads it.
/// Times are monotonic, so a wall-clock step neither hides a stall nor
/// fakes one.
#[derive(Debug)]
pub struct DriverHealth {
    pulse: Arc<LeaderPulse>,
    leg: Mutex<&'static str>,
    legs_entered: AtomicU64,
    progress: Mutex<Progress>,
    stall_cutoff: Duration,
    stalled_after: Duration,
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
            stall_cutoff,
            stalled_after,
            pulse: Arc::new(LeaderPulse::default()),
            leg: Mutex::new("start"),
            legs_entered: AtomicU64::new(0),
            progress: Mutex::new(Progress {
                mark: 0,
                at: tokio::time::Instant::now(),
            }),
        }
    }

    pub(crate) fn enter(&self, leg: &'static str) {
        *self.leg.lock().unwrap_or_else(|p| p.into_inner()) = leg;
        self.legs_entered.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn leg(&self) -> &'static str {
        *self.leg.lock().unwrap_or_else(|p| p.into_inner())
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
        self.pulse.clone()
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

    /// How long ago the driver last made progress, while this replica holds
    /// the scheduler lease; `None` while another one does, or none.
    pub(crate) fn leader_idle(&self) -> Option<Duration> {
        self.pulse.held().then(|| self.observe())
    }

    /// Why the driver counts as stalled, or `None`: it has made no progress
    /// for more than `stalled_after`. Every replica's driver runs a cycle
    /// each interval, leader or not, so this holds for a replica waiting to
    /// take the lease over too: a stuck one could not take over.
    pub fn stalled(&self, stalled_after: Duration) -> Option<String> {
        let idle = self.observe();
        if idle <= stalled_after {
            return None;
        }
        let role = if self.pulse.held() {
            "holds the scheduler lease"
        } else {
            "does not hold the scheduler lease"
        };
        Some(format!(
            "the scheduler driver {role} and has made no progress for {}s (last in: {})",
            idle.as_secs(),
            self.leg()
        ))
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
        driver.enter("scheduler tick");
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
}
