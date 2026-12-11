//! `impl LeaseStore for InMemoryDb`: time-bounded leases on named resources and
//! their terms.

use async_trait::async_trait;
use scarab_engine::lease::Lease;
use scarab_engine::stores::LeaseStore;
use scarab_engine::{DbError, Timestamp};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn claim_periodic(&mut self, name: &str, every_ms: i64, at: i64) -> bool {
        match self.periodic_claims.get(name) {
            Some(last) if *last > at - every_ms => false,
            _ => {
                self.periodic_claims.insert(name.to_string(), at);
                true
            }
        }
    }

    fn release_lease(&mut self, resource: &str, owner: &str) {
        if let Some((holder, expires, _)) = self.leases.get_mut(resource) {
            if holder == owner {
                *expires = std::time::Instant::now();
            }
        }
    }

    /// Which of `resources` were ever leased: an entry is never removed.
    fn claimed_leases(&self, resources: &[String]) -> Vec<String> {
        resources
            .iter()
            .filter(|r| self.leases.contains_key(*r))
            .cloned()
            .collect()
    }

    fn live_leases(&self, resources: &[String]) -> Vec<String> {
        let now = std::time::Instant::now();
        resources
            .iter()
            .filter(|r| {
                self.leases
                    .get(*r)
                    .is_some_and(|(_, expires, _)| now < *expires)
            })
            .cloned()
            .collect()
    }

    fn lease(&mut self, resource: &str, owner: &str, ttl_ms: i64) -> Lease {
        // Real lease semantics (the PG adapter's contract): the holder renews
        // and keeps its term; a peer only takes over an EXPIRED lease, and the
        // takeover starts the next term (git-bug aaf4e3e). Wall-clock via
        // Instant — a process-local fake needs no injected clock for expiry.
        // Under the state lock, so a takeover is ordered before or after any
        // fenced write, never inside one.
        let now = std::time::Instant::now();
        let ttl = std::time::Duration::from_millis(ttl_ms.max(0) as u64);
        let current = self.leases.get(resource).cloned();
        let (holder, term) = match current {
            None => (owner.to_string(), 1),
            Some((holder, _, term)) if holder == owner => (holder, term),
            Some((holder, expires, term)) if now < expires => {
                return Lease {
                    owner: holder,
                    expires_at: Timestamp(ttl_ms),
                    term,
                }
            }
            Some((_, _, term)) => (owner.to_string(), term + 1),
        };
        self.leases
            .insert(resource.to_string(), (holder.clone(), now + ttl, term));
        Lease {
            owner: holder,
            expires_at: Timestamp(ttl_ms),
            term,
        }
    }
}

#[async_trait]
impl LeaseStore for InMemoryDb {
    async fn release_lease(&self, resource: &str, owner: &str) -> Result<(), DbError> {
        self.state().release_lease(resource, owner);
        Ok(())
    }

    async fn live_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError> {
        Ok(self.state().live_leases(resources))
    }

    async fn claimed_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError> {
        Ok(self.state().claimed_leases(resources))
    }

    async fn lease(&self, resource: &str, owner: &str, ttl_ms: i64) -> Result<Lease, DbError> {
        Ok(self.state().lease(resource, owner, ttl_ms))
    }

    async fn claim_periodic(&self, name: &str, every_ms: i64, at: i64) -> Result<bool, DbError> {
        Ok(self.state().claim_periodic(name, every_ms, at))
    }
}
