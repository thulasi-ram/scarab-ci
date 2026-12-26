//! FakeClock: manually advanced virtual time.

use std::sync::atomic::{AtomicI64, Ordering};

use async_trait::async_trait;
use scarab_engine::{Clock, Timestamp};

/// A clock whose "now" only moves when a test calls [`FakeClock::advance`].
pub struct FakeClock {
    millis: AtomicI64,
}

impl FakeClock {
    /// Start virtual time at `start_millis`.
    pub fn new(start_millis: i64) -> Self {
        Self {
            millis: AtomicI64::new(start_millis),
        }
    }

    /// Advance virtual time by `delta_millis`.
    pub fn advance(&self, delta_millis: i64) {
        self.millis.fetch_add(delta_millis, Ordering::SeqCst);
    }

    /// The current virtual time, unix ms, without awaiting.
    pub fn millis(&self) -> i64 {
        self.millis.load(Ordering::SeqCst)
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new(0)
    }
}

#[async_trait]
impl Clock for FakeClock {
    async fn now(&self) -> Timestamp {
        Timestamp(self.millis.load(Ordering::SeqCst))
    }

    /// Real time, not virtual: the sleepers are the scheduler's outbox claim
    /// renewal and its limit on one launch. A claim expires on the store's
    /// wall clock (both the postgres `claimed_until` and this crate's
    /// `Instant`), so advancing virtual time could never make it due.
    async fn sleep(&self, ms: u64) {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}
