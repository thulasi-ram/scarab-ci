//! The proxy's admission limits: each installation's in-flight permits and
//! per-minute budget, and the idle caches of upstream clients and bound
//! credentials.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
// Tokio's clock, so a test can pause and advance it past a cache's limits.
use tokio::time::Instant;

use crate::plugin::broker_proxy::{
    PROXY_CONCURRENCY_PER_INSTALLATION, PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION,
};

/// Why a request was refused before anything else ran.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Limit {
    /// The installation's in-flight limit.
    Concurrency,
    /// The installation's per-minute limit.
    Rate,
    /// The broker-wide in-flight limit.
    Total,
}

/// Each installation's in-flight permits and request budget. An
/// installation with nothing in flight and a full budget is dropped from
/// the map whenever another takes a permit, so an uninstalled or idle
/// installation costs nothing.
#[derive(Default)]
pub(super) struct InstallationPermits {
    by_installation: HashMap<String, InstallationGate>,
}

struct InstallationGate {
    in_flight: Arc<Semaphore>,
    budget: RequestBudget,
}

/// A token bucket: [`PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION`] requests,
/// refilled evenly over a minute.
struct RequestBudget {
    tokens: f64,
    at: Instant,
}

impl RequestBudget {
    const SIZE: f64 = PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as f64;

    fn full(now: Instant) -> Self {
        Self {
            tokens: Self::SIZE,
            at: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * Self::SIZE / 60.0).min(Self::SIZE);
        self.at = now;
    }

    /// Whether, refilled to `now`, the budget holds a request.
    fn has_one(&mut self, now: Instant) -> bool {
        self.refill(now);
        self.tokens >= 1.0
    }

    /// Spend one request.
    fn spend_one(&mut self) {
        self.tokens -= 1.0;
    }
}

impl InstallationPermits {
    /// One of `installation_id`'s permits, taken from its budget. The
    /// permit is taken while the map is held, so no permit is ever taken
    /// from a semaphore the map has just dropped (which would let a second
    /// semaphore hand out a second set of permits). A request refused for
    /// concurrency spends no budget.
    pub(super) fn try_take(
        &mut self,
        installation_id: &str,
        now: Instant,
    ) -> Result<OwnedSemaphorePermit, Limit> {
        let gate = self.gate(installation_id, now);
        if !gate.budget.has_one(now) {
            return Err(Limit::Rate);
        }
        let permit = gate
            .in_flight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Limit::Concurrency)?;
        gate.budget.spend_one();
        Ok(permit)
    }

    /// Spend one request of `installation_id`'s per-minute budget without
    /// an in-flight permit: for a short read that holds nothing open (the
    /// broker's `whoami`), which must answer while the installation's
    /// streams hold every permit — a plugin's start check, say, while its
    /// last replica's streams are still being torn down.
    pub(super) fn try_spend(&mut self, installation_id: &str, now: Instant) -> Result<(), Limit> {
        let gate = self.gate(installation_id, now);
        if !gate.budget.has_one(now) {
            return Err(Limit::Rate);
        }
        gate.budget.spend_one();
        Ok(())
    }

    /// `installation_id`'s gate, made when it has none; every other
    /// installation with nothing in flight and a full budget is dropped.
    fn gate(&mut self, installation_id: &str, now: Instant) -> &mut InstallationGate {
        self.by_installation.retain(|id, gate| {
            gate.budget.refill(now);
            id == installation_id
                || gate.in_flight.available_permits() < PROXY_CONCURRENCY_PER_INSTALLATION
                || gate.budget.tokens < RequestBudget::SIZE
        });
        self.by_installation
            .entry(installation_id.to_string())
            .or_insert_with(|| InstallationGate {
                in_flight: Arc::new(Semaphore::new(PROXY_CONCURRENCY_PER_INSTALLATION)),
                budget: RequestBudget::full(now),
            })
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.by_installation.len()
    }
}

/// Values by key, each dropped once it has gone unused for `idle` or is
/// `max_age` old, whichever comes first. Stale entries go whenever a value
/// is inserted.
pub(super) struct IdleCache<V> {
    idle: Duration,
    max_age: Duration,
    entries: HashMap<String, CacheEntry<V>>,
}

struct CacheEntry<V> {
    value: V,
    inserted: Instant,
    used: Instant,
}

impl<V> CacheEntry<V> {
    fn fresh(&self, now: Instant, idle: Duration, max_age: Duration) -> bool {
        now.saturating_duration_since(self.used) < idle
            && now.saturating_duration_since(self.inserted) < max_age
    }
}

impl<V: Clone> IdleCache<V> {
    /// Entries go once unused for `idle`, however old.
    pub(super) fn new(idle: Duration) -> Self {
        Self {
            idle,
            max_age: Duration::MAX,
            entries: HashMap::new(),
        }
    }

    /// Entries go once `max_age` old, however often used.
    pub(super) fn aged(max_age: Duration) -> Self {
        Self {
            idle: max_age,
            max_age,
            entries: HashMap::new(),
        }
    }

    pub(super) fn get(&mut self, key: &str, now: Instant) -> Option<V> {
        let (idle, max_age) = (self.idle, self.max_age);
        match self.entries.get_mut(key) {
            Some(entry) if entry.fresh(now, idle, max_age) => {
                entry.used = now;
                Some(entry.value.clone())
            }
            _ => None,
        }
    }

    pub(super) fn insert(&mut self, key: String, value: V, now: Instant) {
        let (idle, max_age) = (self.idle, self.max_age);
        self.entries
            .retain(|_, entry| entry.fresh(now, idle, max_age));
        self.entries.insert(
            key,
            CacheEntry {
                value,
                inserted: now,
                used: now,
            },
        );
    }

    pub(super) fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    // Tokio's clock, so a test can pause and advance it past a cache's limits.
    use tokio::time::Instant;

    use super::*;

    use crate::plugin::broker_proxy::{
        PROXY_CONCURRENCY_PER_INSTALLATION, PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION,
    };

    /// git-bug 4711823 (6): an installation with nothing in flight leaves
    /// the permit map when another takes a permit; one with a permit out
    /// stays, and its limit holds.
    #[test]
    fn idle_installations_leave_the_permit_map() {
        // A minute apart, so each installation's budget is full again.
        let t0 = Instant::now();
        let t = |minutes: u64| t0 + Duration::from_secs(60 * minutes);
        let mut permits = InstallationPermits::default();
        let a = permits.try_take("a", t(0)).expect("a's first permit");
        drop(permits.try_take("b", t(1)).expect("b's first permit"));
        assert_eq!(permits.tracked(), 2, "a holds a permit, b was just used");

        drop(permits.try_take("c", t(2)).expect("c's first permit"));
        assert_eq!(permits.tracked(), 2, "b had nothing in flight: dropped");

        drop(a);
        drop(permits.try_take("d", t(3)).expect("d's first permit"));
        assert_eq!(permits.tracked(), 1, "only d, just used, is left");

        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_INSTALLATION)
            .map(|_| permits.try_take("e", t(4)).expect("within e's limit"))
            .collect();
        drop(permits.try_take("f", t(4)));
        assert_eq!(
            permits.try_take("e", t(4)).err(),
            Some(Limit::Concurrency),
            "e's limit survives pruning"
        );
        drop(held);
    }

    /// git-bug 4711823 (2): an installation may start
    /// PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION requests in a burst, then
    /// one more each tenth of a second; another installation's budget is
    /// its own; a request refused for concurrency spends nothing.
    #[test]
    fn an_installation_starts_at_most_its_requests_per_minute() {
        let t0 = Instant::now();
        let mut permits = InstallationPermits::default();
        for n in 0..PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION {
            drop(
                permits
                    .try_take("a", t0)
                    .unwrap_or_else(|l| panic!("request {n}: {l:?}")),
            );
        }
        assert_eq!(permits.try_take("a", t0).err(), Some(Limit::Rate));
        assert!(permits.try_take("b", t0).is_ok(), "b's budget is its own");

        let tick =
            Duration::from_millis(60_000 / PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as u64);
        drop(permits.try_take("a", t0 + tick).expect("refilled by one"));
        assert_eq!(permits.try_take("a", t0 + tick).err(), Some(Limit::Rate));

        // At the in-flight limit, refusals spend no budget: c is left one
        // request once it holds every permit, and still has it after.
        let t1 = t0 + Duration::from_secs(120);
        let spare = PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as usize
            - PROXY_CONCURRENCY_PER_INSTALLATION
            - 1;
        for _ in 0..spare {
            drop(permits.try_take("c", t1).expect("within c's budget"));
        }
        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_INSTALLATION)
            .map(|_| permits.try_take("c", t1).expect("within c's limit"))
            .collect();
        for _ in 0..1000 {
            assert_eq!(permits.try_take("c", t1).err(), Some(Limit::Concurrency));
        }
        drop(held);
        assert!(
            permits.try_take("c", t1).is_ok(),
            "c's last request was not spent"
        );
        assert_eq!(permits.try_take("c", t1).err(), Some(Limit::Rate));
    }

    /// A rate-only spend (`whoami`) needs no in-flight permit, so it is
    /// answered while streams hold every one; it does spend the per-minute
    /// budget, and is refused once that is spent.
    #[test]
    fn a_rate_only_spend_needs_no_in_flight_permit_but_spends_the_budget() {
        let t0 = Instant::now();
        let mut permits = InstallationPermits::default();
        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_INSTALLATION)
            .map(|_| permits.try_take("a", t0).expect("within a's limit"))
            .collect();
        assert_eq!(permits.try_take("a", t0).err(), Some(Limit::Concurrency));
        let left = PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as usize
            - PROXY_CONCURRENCY_PER_INSTALLATION;
        for n in 0..left {
            permits
                .try_spend("a", t0)
                .unwrap_or_else(|l| panic!("spend {n}: {l:?}"));
        }
        assert_eq!(permits.try_spend("a", t0).err(), Some(Limit::Rate));
        drop(held);
        assert_eq!(permits.try_take("a", t0).err(), Some(Limit::Rate));
    }

    /// git-bug 4711823 (6): a cached value unused for its idle time goes
    /// when the next value is inserted, and a used one stays.
    #[test]
    fn an_idle_cache_drops_what_went_unused() {
        let start = Instant::now();
        let mut cache = IdleCache::new(Duration::from_secs(60));
        cache.insert("old".into(), 1, start);
        cache.insert("used".into(), 2, start);
        assert_eq!(cache.get("used", start + Duration::from_secs(50)), Some(2));

        cache.insert("new".into(), 3, start + Duration::from_secs(70));
        assert_eq!(cache.len(), 2, "`old` went unused for 70s: dropped");
        assert_eq!(cache.get("old", start + Duration::from_secs(70)), None);
        assert_eq!(cache.get("used", start + Duration::from_secs(70)), Some(2));
        assert_eq!(
            cache.get("new", start + Duration::from_secs(200)),
            None,
            "an entry past its idle time is not served even before it is dropped"
        );
    }

    /// An aged cache serves a value until it is `max_age` old, however
    /// often it was used, and then not at all.
    #[test]
    fn an_aged_cache_drops_a_value_at_its_age_even_while_used() {
        let start = Instant::now();
        let mut cache = IdleCache::aged(Duration::from_secs(60));
        cache.insert("cred".into(), 1, start);
        for secs in [10, 20, 30, 40, 50, 59] {
            assert_eq!(
                cache.get("cred", start + Duration::from_secs(secs)),
                Some(1)
            );
        }
        assert_eq!(cache.get("cred", start + Duration::from_secs(60)), None);
        cache.insert("other".into(), 2, start + Duration::from_secs(60));
        assert_eq!(cache.len(), 1, "the aged value is dropped on insert");
    }
}
