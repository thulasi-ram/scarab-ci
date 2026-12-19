//! The proxy's admission limits: each connection's and each installation's
//! in-flight permits and per-minute budget, and the idle caches of
//! upstream clients and bound credentials.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
// Tokio's clock, so a test can pause and advance it past a cache's limits.
use tokio::time::Instant;

use crate::plugin::broker_proxy::{
    PROXY_CONCURRENCY_PER_CONNECTION, PROXY_CONCURRENCY_PER_INSTALLATION,
    PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION, PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION,
};

/// How long a connection's gate outlives its last use with nothing in
/// flight and a full budget: so the next request to a connection in steady
/// use finds its own gate, and pays from its own budget, not from the
/// installation's.
const CONNECTION_GATE_IDLE: Duration = Duration::from_secs(60);

/// Why a request was refused before anything else ran.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Limit {
    /// The connection's in-flight limit.
    Concurrency,
    /// The connection's per-minute limit.
    Rate,
    /// The installation's in-flight limit: PluginApi, and a request whose
    /// connection has no gate here yet.
    InstallationConcurrency,
    /// The installation's per-minute limit: whoami, PluginApi, and a
    /// request to a connection with no gate in this process yet.
    InstallationRate,
    /// The broker-wide in-flight limit.
    Total,
}

/// A connection's key in the permits: made only for a binding the store
/// returned (ADR 0097 §7).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ConnectionKey {
    installation_id: String,
    slot: String,
    connection: String,
}

impl ConnectionKey {
    /// The names compared as sent: raw path segments, never decoded.
    pub(super) fn new(installation_id: &str, slot: &str, connection: &str) -> Self {
        Self {
            installation_id: installation_id.to_string(),
            slot: slot.to_string(),
            connection: connection.to_string(),
        }
    }
}

/// What the door took for a proxied or exchange request.
pub(super) enum Door {
    /// The connection has a gate: one of its permits, from its own budget.
    Connection(OwnedSemaphorePermit),
    /// No gate yet: one request of the installation's budget is spent and
    /// one of its in-flight permits is held, so one installation's
    /// unconfirmed requests hold at most
    /// [`PROXY_CONCURRENCY_PER_INSTALLATION`] of the broker's permits.
    /// [`BrokerPermits::admit`] takes the connection's once the store has
    /// returned its row, and the caller then lets this one go.
    Unconfirmed(OwnedSemaphorePermit),
}

/// The broker's admission limits (ADR 0097 §7). Each bound connection has
/// its own gate, [`PROXY_CONCURRENCY_PER_CONNECTION`] in flight and
/// [`PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION`] a minute, made when the
/// store first returns its row. Each installation has one too: what
/// whoami and PluginApi spend, and what pays at the door for a request
/// whose connection has no gate here yet. A name nobody bound never gets a
/// gate, so made-up names share the installation's budget and cannot
/// multiply it.
///
/// A gate with nothing in flight and a full budget is dropped whenever
/// another is taken: an installation's at once, a connection's once it has
/// gone unused for [`CONNECTION_GATE_IDLE`]. So an idle or uninstalled one
/// costs nothing.
#[derive(Default)]
pub(super) struct BrokerPermits {
    installations: Gates<String>,
    connections: Gates<ConnectionKey>,
}

struct Gates<K> {
    by_key: HashMap<K, Gate>,
}

impl<K> Default for Gates<K> {
    fn default() -> Self {
        Self {
            by_key: HashMap::new(),
        }
    }
}

struct Gate {
    in_flight: Arc<Semaphore>,
    budget: RequestBudget,
    last_used: Instant,
}

/// A gate's limits: in flight, and requests per minute.
#[derive(Clone, Copy)]
struct Size {
    in_flight: usize,
    per_minute: u32,
}

const CONNECTION: Size = Size {
    in_flight: PROXY_CONCURRENCY_PER_CONNECTION,
    per_minute: PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION,
};

const INSTALLATION: Size = Size {
    in_flight: PROXY_CONCURRENCY_PER_INSTALLATION,
    per_minute: PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION,
};

/// A token bucket: `size` requests, refilled evenly over a minute.
struct RequestBudget {
    tokens: f64,
    size: f64,
    at: Instant,
}

impl RequestBudget {
    fn full(per_minute: u32, now: Instant) -> Self {
        Self {
            tokens: f64::from(per_minute),
            size: f64::from(per_minute),
            at: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.size / 60.0).min(self.size);
        self.at = now;
    }

    fn is_full(&self) -> bool {
        self.tokens >= self.size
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

impl<K: Clone + Eq + Hash> Gates<K> {
    /// Drop every gate but `keep`'s with nothing in flight, a full budget
    /// and no use for `idle`. Called while the map is held, before a permit
    /// is taken, so no permit is ever taken from a semaphore the map has
    /// just dropped (which would let a second semaphore hand out a second
    /// set of permits).
    fn prune(&mut self, keep: &K, size: Size, idle: Duration, now: Instant) {
        self.by_key.retain(|k, gate| {
            gate.budget.refill(now);
            k == keep
                || gate.in_flight.available_permits() < size.in_flight
                || !gate.budget.is_full()
                || now.saturating_duration_since(gate.last_used) < idle
        });
    }

    /// `key`'s gate, if it has one, marked used.
    fn get(&mut self, key: &K, size: Size, idle: Duration, now: Instant) -> Option<&mut Gate> {
        self.prune(key, size, idle, now);
        let gate = self.by_key.get_mut(key)?;
        gate.last_used = now;
        Some(gate)
    }

    /// `key`'s gate, made full when it has none, marked used.
    fn get_or_make(&mut self, key: &K, size: Size, idle: Duration, now: Instant) -> &mut Gate {
        self.prune(key, size, idle, now);
        let gate = self.by_key.entry(key.clone()).or_insert_with(|| Gate {
            in_flight: Arc::new(Semaphore::new(size.in_flight)),
            budget: RequestBudget::full(size.per_minute, now),
            last_used: now,
        });
        gate.last_used = now;
        gate
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.by_key.len()
    }
}

/// One request of `gate`'s budget and one of its in-flight permits, or
/// which of its limits refused it. A request refused for concurrency
/// spends no budget.
fn take(
    gate: &mut Gate,
    now: Instant,
    (rate, concurrency): (Limit, Limit),
) -> Result<OwnedSemaphorePermit, Limit> {
    if !gate.budget.has_one(now) {
        return Err(rate);
    }
    let permit = gate
        .in_flight
        .clone()
        .try_acquire_owned()
        .map_err(|_| concurrency)?;
    gate.budget.spend_one();
    Ok(permit)
}

impl BrokerPermits {
    /// The door of a proxied or exchange request, before any store read:
    /// one of the connection's permits from its own budget when it has a
    /// gate; otherwise one of the installation's, from its budget, and the
    /// connection's permit is taken by [`Self::admit`] once the store has
    /// returned its row.
    pub(super) fn at_the_door(&mut self, key: &ConnectionKey, now: Instant) -> Result<Door, Limit> {
        if let Some(gate) = self
            .connections
            .get(key, CONNECTION, CONNECTION_GATE_IDLE, now)
        {
            return take(gate, now, (Limit::Rate, Limit::Concurrency)).map(Door::Connection);
        }
        self.try_take_installation(&key.installation_id, now)
            .map(Door::Unconfirmed)
    }

    /// One of the connection's in-flight permits, its gate made if it has
    /// none: for a request that passed the door [`Door::Unconfirmed`], once
    /// the store has returned the connection's row. Spends no budget: the
    /// installation's paid for this request.
    pub(super) fn admit(
        &mut self,
        key: &ConnectionKey,
        now: Instant,
    ) -> Result<OwnedSemaphorePermit, Limit> {
        self.connections
            .get_or_make(key, CONNECTION, CONNECTION_GATE_IDLE, now)
            .in_flight
            .clone()
            .try_acquire_owned()
            .map_err(|_| Limit::Concurrency)
    }

    /// One of `installation_id`'s permits, from its budget: a PluginApi
    /// call, or the door of a request whose connection has no gate yet.
    pub(super) fn try_take_installation(
        &mut self,
        installation_id: &str,
        now: Instant,
    ) -> Result<OwnedSemaphorePermit, Limit> {
        let gate = self.installations.get_or_make(
            &installation_id.to_string(),
            INSTALLATION,
            Duration::ZERO,
            now,
        );
        take(
            gate,
            now,
            (Limit::InstallationRate, Limit::InstallationConcurrency),
        )
    }

    /// Spend one request of `installation_id`'s per-minute budget without
    /// an in-flight permit: for a short read that holds nothing open (the
    /// broker's `whoami`), which must answer while the installation's
    /// streams hold every permit — a plugin's start check, say, while its
    /// last replica's streams are still being torn down — and for the door
    /// of a request to a connection with no gate yet.
    pub(super) fn try_spend_installation(
        &mut self,
        installation_id: &str,
        now: Instant,
    ) -> Result<(), Limit> {
        let gate = self.installations.get_or_make(
            &installation_id.to_string(),
            INSTALLATION,
            Duration::ZERO,
            now,
        );
        if !gate.budget.has_one(now) {
            return Err(Limit::InstallationRate);
        }
        gate.budget.spend_one();
        Ok(())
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
        PROXY_CONCURRENCY_PER_CONNECTION, PROXY_CONCURRENCY_PER_INSTALLATION,
        PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION, PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION,
    };

    fn key(connection: &str) -> ConnectionKey {
        ConnectionKey::new("a", "argocd", connection)
    }

    /// git-bug 4711823 (6): an installation with nothing in flight leaves
    /// the permit map when another takes a permit; one with a permit out
    /// stays, and its limit holds.
    #[test]
    fn idle_installations_leave_the_permit_map() {
        // A minute apart, so each installation's budget is full again.
        let t0 = Instant::now();
        let t = |minutes: u64| t0 + Duration::from_secs(60 * minutes);
        let mut permits = BrokerPermits::default();
        let a = permits
            .try_take_installation("a", t(0))
            .expect("a's first permit");
        drop(
            permits
                .try_take_installation("b", t(1))
                .expect("b's first permit"),
        );
        assert_eq!(
            permits.installations.tracked(),
            2,
            "a holds a permit, b was just used"
        );

        drop(
            permits
                .try_take_installation("c", t(2))
                .expect("c's first permit"),
        );
        assert_eq!(
            permits.installations.tracked(),
            2,
            "b had nothing in flight: dropped"
        );

        drop(a);
        drop(
            permits
                .try_take_installation("d", t(3))
                .expect("d's first permit"),
        );
        assert_eq!(
            permits.installations.tracked(),
            1,
            "only d, just used, is left"
        );

        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_INSTALLATION)
            .map(|_| {
                permits
                    .try_take_installation("e", t(4))
                    .expect("within e's limit")
            })
            .collect();
        drop(permits.try_take_installation("f", t(4)));
        assert_eq!(
            permits.try_take_installation("e", t(4)).err(),
            Some(Limit::InstallationConcurrency),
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
        let mut permits = BrokerPermits::default();
        for n in 0..PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION {
            drop(
                permits
                    .try_take_installation("a", t0)
                    .unwrap_or_else(|l| panic!("request {n}: {l:?}")),
            );
        }
        assert_eq!(
            permits.try_take_installation("a", t0).err(),
            Some(Limit::InstallationRate)
        );
        assert!(
            permits.try_take_installation("b", t0).is_ok(),
            "b's budget is its own"
        );

        let tick =
            Duration::from_millis(60_000 / PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as u64);
        drop(
            permits
                .try_take_installation("a", t0 + tick)
                .expect("refilled by one"),
        );
        assert_eq!(
            permits.try_take_installation("a", t0 + tick).err(),
            Some(Limit::InstallationRate)
        );

        // At the in-flight limit, refusals spend no budget: c is left one
        // request once it holds every permit, and still has it after.
        let t1 = t0 + Duration::from_secs(120);
        let spare = PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as usize
            - PROXY_CONCURRENCY_PER_INSTALLATION
            - 1;
        for _ in 0..spare {
            drop(
                permits
                    .try_take_installation("c", t1)
                    .expect("within c's budget"),
            );
        }
        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_INSTALLATION)
            .map(|_| {
                permits
                    .try_take_installation("c", t1)
                    .expect("within c's limit")
            })
            .collect();
        for _ in 0..1000 {
            assert_eq!(
                permits.try_take_installation("c", t1).err(),
                Some(Limit::InstallationConcurrency)
            );
        }
        drop(held);
        assert!(
            permits.try_take_installation("c", t1).is_ok(),
            "c's last request was not spent"
        );
        assert_eq!(
            permits.try_take_installation("c", t1).err(),
            Some(Limit::InstallationRate)
        );
    }

    /// A rate-only spend (`whoami`) needs no in-flight permit, so it is
    /// answered while PluginApi calls hold every one; it does spend the
    /// per-minute budget, and is refused once that is spent.
    #[test]
    fn a_rate_only_spend_needs_no_in_flight_permit_but_spends_the_budget() {
        let t0 = Instant::now();
        let mut permits = BrokerPermits::default();
        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_INSTALLATION)
            .map(|_| {
                permits
                    .try_take_installation("a", t0)
                    .expect("within a's limit")
            })
            .collect();
        assert_eq!(
            permits.try_take_installation("a", t0).err(),
            Some(Limit::InstallationConcurrency)
        );
        let left = PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION as usize
            - PROXY_CONCURRENCY_PER_INSTALLATION;
        for n in 0..left {
            permits
                .try_spend_installation("a", t0)
                .unwrap_or_else(|l| panic!("spend {n}: {l:?}"));
        }
        assert_eq!(
            permits.try_spend_installation("a", t0).err(),
            Some(Limit::InstallationRate)
        );
        drop(held);
        assert_eq!(
            permits.try_take_installation("a", t0).err(),
            Some(Limit::InstallationRate)
        );
    }

    /// ADR 0097 §7: a connection's 16 in flight and 600 a minute are its
    /// own. Once admitted, `qa` is held at its door with the installation's
    /// budget unspent; spending `qa`'s minute leaves `default` admitted.
    /// Kills: one gate per installation or per slot; a door that stops
    /// checking a connection's own gate.
    #[test]
    fn each_connection_starts_at_most_its_requests_per_minute() {
        let t0 = Instant::now();
        let mut permits = BrokerPermits::default();
        let held: Vec<_> = (0..PROXY_CONCURRENCY_PER_CONNECTION)
            .map(|_| permits.admit(&key("qa"), t0).expect("within qa's limit"))
            .collect();
        assert!(matches!(
            permits.at_the_door(&key("qa"), t0),
            Err(Limit::Concurrency)
        ));
        assert_eq!(
            permits.admit(&key("qa"), t0).err(),
            Some(Limit::Concurrency)
        );
        // Admitting spent nothing of the installation's minute: it still
        // holds all of it.
        for n in 0..PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION {
            permits
                .try_spend_installation("a", t0)
                .unwrap_or_else(|l| panic!("spend {n}: {l:?}"));
        }
        drop(held);

        let t1 = t0 + Duration::from_secs(1);
        for n in 0..PROXY_REQUESTS_PER_MINUTE_PER_CONNECTION {
            match permits.at_the_door(&key("qa"), t1) {
                Ok(Door::Connection(p)) => drop(p),
                Ok(Door::Unconfirmed(_)) => panic!("request {n}: qa has its gate"),
                Err(l) => panic!("request {n}: {l:?}"),
            }
        }
        assert!(matches!(
            permits.at_the_door(&key("qa"), t1),
            Err(Limit::Rate)
        ));
        assert!(
            permits.admit(&key("default"), t1).is_ok(),
            "default's limits are its own"
        );
        assert!(matches!(
            permits.at_the_door(&key("default"), t1),
            Ok(Door::Connection(_))
        ));
    }

    /// A name nobody bound never gets a gate: each door on it spends the
    /// installation's minute, so made-up names share one budget instead of
    /// getting 600 each, and whoami is refused with them. A connection
    /// admitted earlier still passes on its own budget. Kills: a door that
    /// makes a gate from the request alone.
    #[test]
    fn unbound_names_share_the_installation_budget() {
        let t0 = Instant::now();
        let mut permits = BrokerPermits::default();
        drop(permits.admit(&key("qa"), t0).expect("qa admitted"));
        for n in 0..PROXY_REQUESTS_PER_MINUTE_PER_INSTALLATION {
            assert!(
                matches!(
                    permits.at_the_door(&key(&format!("zz{n}")), t0),
                    Ok(Door::Unconfirmed(_))
                ),
                "door {n}"
            );
        }
        assert!(matches!(
            permits.at_the_door(&key("zz-last"), t0),
            Err(Limit::InstallationRate)
        ));
        assert_eq!(
            permits.try_spend_installation("a", t0).err(),
            Some(Limit::InstallationRate)
        );
        assert!(matches!(
            permits.at_the_door(&key("qa"), t0),
            Ok(Door::Connection(_))
        ));
        assert_eq!(
            permits.connections.tracked(),
            1,
            "no gate for a made-up name"
        );
    }

    /// Audit 1: a connection's gate outlives the request that made it, so
    /// the next request to that connection pays from its own budget even
    /// after other connections took permits; 61 s unused, it goes. Kills:
    /// connection gates pruned as soon as they are idle (every request
    /// would then pay from the installation's minute).
    #[test]
    fn a_confirmed_connection_keeps_its_gate_between_requests() {
        let t0 = Instant::now();
        let mut permits = BrokerPermits::default();
        drop(permits.admit(&key("qa"), t0).expect("qa admitted"));
        assert!(matches!(
            permits.at_the_door(&key("staging"), t0),
            Ok(Door::Unconfirmed(_))
        ));
        let spent_before = permits.installations.by_key["a"].budget.tokens;
        match permits.at_the_door(&key("qa"), t0) {
            Ok(Door::Connection(p)) => drop(p),
            _ => panic!("qa kept its gate"),
        }
        assert_eq!(
            permits.installations.by_key["a"].budget.tokens, spent_before,
            "qa's request spent nothing of the installation's minute"
        );

        let later = t0 + Duration::from_secs(61);
        drop(
            permits
                .admit(&key("staging"), later)
                .expect("staging admitted"),
        );
        assert!(
            !permits.connections.by_key.contains_key(&key("qa")),
            "qa unused for 61 s: its gate is gone"
        );
    }

    /// Review A1: a request whose connection has no gate yet holds one of
    /// its installation's 16 in-flight permits until it is admitted, so
    /// made-up names cannot take the broker's 256; the 17th is refused,
    /// one let go lets the next through, and another installation is not
    /// held. Kills: an unconfirmed door that holds nothing.
    #[test]
    fn an_unconfirmed_door_holds_one_of_the_installation_s_permits() {
        let t0 = Instant::now();
        let mut permits = BrokerPermits::default();
        let mut held: Vec<_> = std::iter::once("qa".to_string())
            .chain((1..PROXY_CONCURRENCY_PER_INSTALLATION).map(|n| format!("x{n}")))
            .map(|name| match permits.at_the_door(&key(&name), t0) {
                Ok(Door::Unconfirmed(p)) => p,
                _ => panic!("{name}: unconfirmed"),
            })
            .collect();
        assert!(matches!(
            permits.at_the_door(&key("x16"), t0),
            Err(Limit::InstallationConcurrency)
        ));
        drop(held.pop());
        assert!(matches!(
            permits.at_the_door(&key("x16"), t0),
            Ok(Door::Unconfirmed(_))
        ));
        assert!(matches!(
            permits.at_the_door(&ConnectionKey::new("b", "argocd", "qa"), t0),
            Ok(Door::Unconfirmed(_))
        ));
        drop(held);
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
