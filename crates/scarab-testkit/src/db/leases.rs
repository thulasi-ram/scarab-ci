//! `impl LeaseStore for InMemoryDb`: time-bounded leases on named resources and
//! their terms.

use async_trait::async_trait;
use scarab_engine::lease::Lease;
use scarab_engine::stores::LeaseStore;
use scarab_engine::{DbError, Timestamp};

use super::InMemoryDb;

#[async_trait]
impl LeaseStore for InMemoryDb {
    async fn release_lease(&self, resource: &str, owner: &str) -> Result<(), DbError> {
        let mut st = self.state.lock().unwrap();
        if let Some((holder, expires, _)) = st.leases.get_mut(resource) {
            if holder == owner {
                *expires = std::time::Instant::now();
            }
        }
        Ok(())
    }

    async fn live_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError> {
        let st = self.state.lock().unwrap();
        let now = std::time::Instant::now();
        Ok(resources
            .iter()
            .filter(|r| {
                st.leases
                    .get(*r)
                    .is_some_and(|(_, expires, _)| now < *expires)
            })
            .cloned()
            .collect())
    }

    async fn lease(&self, resource: &str, owner: &str, ttl_ms: i64) -> Result<Lease, DbError> {
        // Real lease semantics (the PG adapter's contract): the holder renews
        // and keeps its term; a peer only takes over an EXPIRED lease, and the
        // takeover starts the next term (git-bug aaf4e3e). Wall-clock via
        // Instant — a process-local fake needs no injected clock for expiry.
        // Under the state lock, so a takeover is ordered before or after any
        // fenced write, never inside one.
        let mut st = self.state.lock().unwrap();
        let now = std::time::Instant::now();
        let ttl = std::time::Duration::from_millis(ttl_ms.max(0) as u64);
        let current = st.leases.get(resource).cloned();
        let (holder, term) = match current {
            None => (owner.to_string(), 1),
            Some((holder, _, term)) if holder == owner => (holder, term),
            Some((holder, expires, term)) if now < expires => {
                return Ok(Lease {
                    owner: holder,
                    expires_at: Timestamp(ttl_ms),
                    term,
                })
            }
            Some((_, _, term)) => (owner.to_string(), term + 1),
        };
        st.leases
            .insert(resource.to_string(), (holder.clone(), now + ttl, term));
        Ok(Lease {
            owner: holder,
            expires_at: Timestamp(ttl_ms),
            term,
        })
    }
}
