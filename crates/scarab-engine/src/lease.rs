//! Leases and the leadership term a lease holder's writes are fenced on
//! (git-bug aaf4e3e): what the store ports take, and what a log stream's
//! tail lease is built from.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{DbError, Timestamp};

/// A time-bounded lease over a work item, used to guarantee single-owner
/// processing across replicas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub owner: String,
    pub expires_at: Timestamp,
    /// The lease's **term** (git-bug aaf4e3e): incremented each time a
    /// different owner takes the lease over, never on a renewal. A holder's
    /// writes are fenced on `(owner, term)`, so a holder that was paused past
    /// its TTL, lost the lease and got it back still cannot write under the
    /// term it held before.
    pub term: i64,
}

impl Lease {
    /// The fencing token for `owner`'s writes, when `owner` holds this lease.
    pub fn held_by(&self, resource: &str, owner: &str) -> Option<LeaderTerm> {
        (self.owner == owner).then(|| LeaderTerm {
            resource: resource.to_string(),
            owner: owner.to_string(),
            term: self.term,
        })
    }
}

/// Proof, for one leader leg, that the caller held a leadership lease at a
/// term (git-bug aaf4e3e). Obtained from [`Lease::held_by`]; the store
/// re-checks it, so a value built by hand gains nothing.
///
/// The guarantee, and no more: a [`Db`](crate::Db) write that takes a `LeaderTerm`
/// checks, **inside its own transaction**, that `(owner, term)` still holds
/// the lease, and holds the lease row shared until that transaction ends. A
/// takeover must update the row, so it waits for the transaction. The write
/// is therefore either refused with [`DbError::NotLeader`] (nothing written)
/// or committed before the takeover — never committed after a peer's term
/// began. No clock is assumed for that ordering.
///
/// Each such transaction is bounded (Postgres: lock, statement and
/// idle-in-transaction timeouts of [`LEADER_TX_BOUND_MS`]). A holder stopped
/// mid-transaction (SIGSTOP, a GC pause, a VM suspend) has it rolled back by
/// the store and loses the lease after its TTL like a holder stopped
/// anywhere else; a live holder whose transaction hits the bound gets
/// [`DbError::FenceTimeout`], with nothing written.
///
/// Writes a leader leg makes WITHOUT a term are not fenced; the scheduler
/// makes only writes whose own compare-and-set makes a late commit by a
/// deposed leader harmless that way (see `Scheduler::as_leader`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaderTerm {
    resource: String,
    owner: String,
    term: i64,
}

impl LeaderTerm {
    /// For a store adapter that must rebuild one, and for tests.
    pub fn new(resource: impl Into<String>, owner: impl Into<String>, term: i64) -> Self {
        Self {
            resource: resource.into(),
            owner: owner.into(),
            term,
        }
    }
    pub fn resource(&self) -> &str {
        &self.resource
    }
    pub fn owner(&self) -> &str {
        &self.owner
    }
    pub fn term(&self) -> i64 {
        self.term
    }
}

/// The bound on every leader-fenced transaction (git-bug aaf4e3e), in ms:
/// its lock waits, each statement, and any idle time inside it. Well under
/// the scheduler's 30 s lease TTL, so a leader stopped inside one loses the
/// lease within TTL + this bound.
pub const LEADER_TX_BOUND_MS: u64 = 5_000;

/// Leases: a time-bounded claim by one owner on a named resource, such as
/// the scheduler's leadership or a log stream's tail. Each takeover starts a
/// new term, and a holder's writes are fenced on it (see [`LeaderTerm`]).
#[async_trait]
pub trait LeaseStore: Send + Sync {
    /// Acquire (or renew) a time-bounded lease over a named `resource` (a step
    /// id, `"scheduler"` leadership, …) for `owner`. Only an expired lease is
    /// taken over; the returned [`Lease`] names the current holder and its
    /// term. A takeover increments the term; a renewal keeps it.
    ///
    /// A caller that does not hold the lease and finds it live takes no lock
    /// and never waits: a follower's tick is not slowed by the holder's
    /// fenced transactions. Only a takeover of an expired lease waits for the
    /// holder's in-flight fenced transaction (see [`LeaderTerm`]), and only
    /// briefly: past a short bound it reports the holder unchanged and the
    /// caller tries again next tick.
    async fn lease(&self, resource: &str, owner: &str, ttl_ms: i64) -> Result<Lease, DbError>;

    /// Give up `owner`'s lease over `resource` at once, so a peer takes it
    /// over on its next request instead of after the TTL; its takeover
    /// starts the next term, as any takeover does. A lease `owner` does not
    /// hold is left alone. For a holder shutting down cleanly.
    async fn release_lease(&self, resource: &str, owner: &str) -> Result<(), DbError>;

    /// Which of `resources` have a lease that has not expired, by any owner.
    /// Read only: it takes no lease and waits for no holder. A reader of a
    /// log asks it for the tail leases of the streams it follows, to tell a
    /// log still being stored from a whole one.
    async fn live_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError>;

    /// Which of `resources` were ever leased, live or expired: a lease row
    /// is never deleted. Read only, like [`live_leases`](Self::live_leases).
    /// A reader of a log asks it for the tail leases of streams that are
    /// not finished: claimed and not finished means a tail is reading it,
    /// or stopped and another will read it.
    async fn claimed_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError>;

    /// Claim the periodic work `name` (an hourly pass, a throttled read of
    /// one repository) when it was last claimed at least `every_ms` before
    /// `at`, or never: `true` for exactly one caller across every replica,
    /// which then does the work. Unlike [`lease`](Self::lease) nothing is
    /// held: the claim is the time it was made, and a crash after it skips
    /// that turn. Names are unbounded only by the callers' keys.
    async fn claim_periodic(&self, name: &str, every_ms: i64, at: i64) -> Result<bool, DbError>;
}
