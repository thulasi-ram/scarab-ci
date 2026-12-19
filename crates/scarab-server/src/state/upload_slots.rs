//! How many Uploads one replica reads at once, and how big each may be.
//!
//! The upload endpoint holds a whole file in memory before it stores it in
//! one put (the object store has no streaming put), so the memory it uses
//! is bounded by the number of bodies it reads at once times the cap. The
//! chart's server limit is 512Mi; [`UploadLimits::DEFAULT_REPLICA`] bodies
//! of 10 MiB, each copied once into the store's request, stay well under it.
//!
//! Both counts are per replica: a person reaches [`UploadLimits::per_person`]
//! on each replica the load balancer sends them to. A request over either
//! count is answered at once (429 for the person, 503 for the replica); none
//! waits in a queue. A slot is released when its [`UploadSlot`] drops, so a
//! client that goes away, a body that times out or a handler that returns
//! early frees it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The upload endpoint's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadLimits {
    /// The most bytes one Upload may hold (`SCARAB_FILE_PARAM_MAX_BYTES`).
    pub max_bytes: u64,
    /// Uploads one person may send to this replica at once.
    pub per_person: usize,
    /// Uploads this replica reads at once, everyone's together.
    pub replica: usize,
    /// Unclaimed, unexpired Uploads one person may hold, on every replica
    /// together (counted in the database).
    pub unclaimed_count: u64,
    /// Their bytes together.
    pub unclaimed_bytes: u64,
    /// How long reading one body may take.
    pub body_timeout: Duration,
    /// How long the body may go without a byte arriving.
    pub idle_timeout: Duration,
}

impl UploadLimits {
    pub const DEFAULT_PER_PERSON: usize = 1;
    pub const DEFAULT_REPLICA: usize = 4;
    pub const DEFAULT_UNCLAIMED_COUNT: u64 = 16;
    pub const DEFAULT_UNCLAIMED_BYTES: u64 = 64 * 1024 * 1024;
    pub const DEFAULT_BODY_TIMEOUT: Duration = Duration::from_secs(2 * 60);
    pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

    /// The defaults, with `max_bytes` as the cap.
    pub fn with_max_bytes(max_bytes: u64) -> Self {
        Self {
            max_bytes,
            ..Self::default()
        }
    }
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            max_bytes: scarab_pipeline::FILE_PARAM_MAX_BYTES,
            per_person: Self::DEFAULT_PER_PERSON,
            replica: Self::DEFAULT_REPLICA,
            unclaimed_count: Self::DEFAULT_UNCLAIMED_COUNT,
            unclaimed_bytes: Self::DEFAULT_UNCLAIMED_BYTES,
            body_timeout: Self::DEFAULT_BODY_TIMEOUT,
            idle_timeout: Self::DEFAULT_IDLE_TIMEOUT,
        }
    }
}

/// The limits and the slots in use on this replica.
pub(crate) struct UploadSlots {
    pub(crate) limits: UploadLimits,
    replica: Arc<Semaphore>,
    people: Arc<Mutex<HashMap<String, usize>>>,
}

/// Why no slot was given.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoSlot {
    /// The person has [`UploadLimits::per_person`] uploads in progress here.
    Person(usize),
    /// The replica reads [`UploadLimits::replica`] bodies already.
    Replica,
}

impl UploadSlots {
    pub(crate) fn new(limits: UploadLimits) -> Self {
        Self {
            limits,
            replica: Arc::new(Semaphore::new(limits.replica)),
            people: Arc::default(),
        }
    }

    /// A slot for `person`, or why there is none. Never waits.
    pub(crate) fn try_take(&self, person: &str) -> Result<UploadSlot, NoSlot> {
        let mut people = self.people.lock().unwrap_or_else(|e| e.into_inner());
        let held = people.get(person).copied().unwrap_or(0);
        if held >= self.limits.per_person {
            return Err(NoSlot::Person(self.limits.per_person));
        }
        let permit = Arc::clone(&self.replica)
            .try_acquire_owned()
            .map_err(|_| NoSlot::Replica)?;
        people.insert(person.to_string(), held + 1);
        Ok(UploadSlot {
            people: Arc::clone(&self.people),
            person: person.to_string(),
            _permit: permit,
        })
    }
}

impl Default for UploadSlots {
    fn default() -> Self {
        Self::new(UploadLimits::default())
    }
}

/// One upload in progress: its person's count and a replica permit, both
/// given back on drop.
pub(crate) struct UploadSlot {
    people: Arc<Mutex<HashMap<String, usize>>>,
    person: String,
    _permit: OwnedSemaphorePermit,
}

impl Drop for UploadSlot {
    fn drop(&mut self) {
        let mut people = self.people.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = people.get_mut(&self.person) {
            *n -= 1;
            if *n == 0 {
                people.remove(&self.person);
            }
        }
    }
}
