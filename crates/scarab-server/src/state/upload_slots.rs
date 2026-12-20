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
//!
//! A file download streams the file from the store chunk by chunk, holding
//! one chunk at a time and a read open on the store. It takes its own slots
//! ([`DownloadLimits`]), so people who may only read cannot use up the slots
//! uploads and dispatches need. A download's slot lives in its response
//! body ([`DownloadSlot::into_body`]): it is held until the client has read
//! the last byte, goes away, or runs out of [`DownloadLimits::send_timeout`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use scarab_storage::ChunkedRead;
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
    slots: Slots,
}

/// Per-person and per-replica counts of files held in memory, given out
/// without waiting.
struct Slots {
    per_person: usize,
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
            slots: Slots::new(limits.per_person, limits.replica),
        }
    }

    /// A slot for `person`, or why there is none. Never waits.
    pub(crate) fn try_take(&self, person: &str) -> Result<UploadSlot, NoSlot> {
        self.slots.try_take(person)
    }
}

impl Slots {
    fn new(per_person: usize, replica: usize) -> Self {
        Self {
            per_person,
            replica: Arc::new(Semaphore::new(replica)),
            people: Arc::default(),
        }
    }

    fn try_take(&self, person: &str) -> Result<UploadSlot, NoSlot> {
        let mut people = self.people.lock().unwrap_or_else(|e| e.into_inner());
        let held = people.get(person).copied().unwrap_or(0);
        if held >= self.per_person {
            return Err(NoSlot::Person(self.per_person));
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

/// File downloads' limits, apart from uploads': a download holds a read
/// open on the store while the client reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadLimits {
    /// Downloads one person may have in progress on this replica.
    pub per_person: usize,
    /// Downloads this replica sends at once, everyone's together.
    pub replica: usize,
    /// How long a client has to read a downloaded file. Past it the body
    /// ends with an error, and its read and slot are released even when
    /// the client reads nothing more.
    pub send_timeout: Duration,
}

impl DownloadLimits {
    pub const DEFAULT_PER_PERSON: usize = 2;
    pub const DEFAULT_REPLICA: usize = 4;
    pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(2 * 60);
}

impl Default for DownloadLimits {
    fn default() -> Self {
        Self {
            per_person: Self::DEFAULT_PER_PERSON,
            replica: Self::DEFAULT_REPLICA,
            send_timeout: Self::DEFAULT_SEND_TIMEOUT,
        }
    }
}

/// The download slots in use on this replica.
pub(crate) struct DownloadSlots {
    send_timeout: Duration,
    slots: Slots,
}

impl DownloadSlots {
    pub(crate) fn new(limits: DownloadLimits) -> Self {
        Self {
            send_timeout: limits.send_timeout,
            slots: Slots::new(limits.per_person, limits.replica),
        }
    }

    /// A slot for `person`, or why there is none. Never waits.
    pub(crate) fn try_take(&self, person: &str) -> Result<DownloadSlot, NoSlot> {
        Ok(DownloadSlot {
            slot: self.slots.try_take(person)?,
            send_timeout: self.send_timeout,
        })
    }
}

impl Default for DownloadSlots {
    fn default() -> Self {
        Self::new(DownloadLimits::default())
    }
}

/// One download in progress. It goes into the response body
/// ([`into_body`](Self::into_body)); dropped before that, it is released.
pub(crate) struct DownloadSlot {
    slot: UploadSlot,
    send_timeout: Duration,
}

impl DownloadSlot {
    /// `read` as a response body that holds this slot until the read ends
    /// (its last chunk is taken, or as many bytes as its length are sent),
    /// the client goes away (the body is dropped), or the send timeout
    /// passes: then the read and the slot are dropped, and the body ends
    /// with an error. A read error ends the body with an error too, so the
    /// connection is cut and the client sees a short body, never one that
    /// looks complete.
    pub(crate) fn into_body(self, read: ChunkedRead) -> Body {
        Body::from_stream(self.hold(read))
    }

    /// The body as a stream. The deadline is fixed here, when the response
    /// is built, not when the timer task or the body is first polled: a
    /// timer task that starts late, or a body the connection never polls
    /// (a client that stopped reading), still lets go at the deadline. A
    /// body that is polled checks the deadline itself as well.
    fn hold(
        self,
        read: ChunkedRead,
    ) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
        let deadline = tokio::time::Instant::now() + self.send_timeout;
        let len = read.size();
        let held = Arc::new(Mutex::new(Some(Held {
            read: Some(read),
            _slot: self.slot,
        })));
        let timer = Arc::downgrade(&held);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(held) = timer.upgrade() {
                release(&held);
            }
        });
        let sending = Sending {
            held,
            sent: 0,
            len,
            deadline,
        };
        futures::stream::unfold(Some(sending), |state| async move {
            let mut sending = state?;
            match sending.next().await {
                Ok(Some(chunk)) if sending.len == Some(sending.sent) => {
                    release(&sending.held);
                    Some((Ok(chunk), None))
                }
                Ok(Some(chunk)) => Some((Ok(chunk), Some(sending))),
                Ok(None) => {
                    release(&sending.held);
                    None
                }
                Err(e) => {
                    release(&sending.held);
                    Some((Err(e), None))
                }
            }
        })
    }
}

/// What a download body holds until it is sent: the read and the slot.
/// The read is out of it while a chunk is being read.
struct Held {
    read: Option<ChunkedRead>,
    _slot: UploadSlot,
}

/// Drop the read and the slot.
fn release(held: &Mutex<Option<Held>>) {
    held.lock().unwrap_or_else(|e| e.into_inner()).take();
}

/// A download body being sent.
struct Sending {
    held: Arc<Mutex<Option<Held>>>,
    sent: u64,
    len: Option<u64>,
    deadline: tokio::time::Instant,
}

impl Sending {
    /// The next chunk, `None` at the end, or why the body ends here.
    async fn next(&mut self) -> Result<Option<Bytes>, std::io::Error> {
        let timed_out = || {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the download was not read in time",
            )
        };
        if tokio::time::Instant::now() >= self.deadline {
            return Err(timed_out());
        }
        let taken = self
            .held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|h| h.read.take());
        let Some(mut read) = taken else {
            return Err(timed_out());
        };
        let chunk = match tokio::time::timeout_at(self.deadline, read.next_chunk()).await {
            Err(_) => return Err(timed_out()),
            Ok(Err(e)) => {
                // The text may name the Data Depot's address: logged, and
                // the body ends with a fixed one.
                tracing::warn!(error = %e, "file download: the read failed after the first byte");
                return Err(std::io::Error::other("the file could not be read"));
            }
            Ok(Ok(None)) => return Ok(None),
            Ok(Ok(Some(chunk))) => chunk,
        };
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let Some(h) = held.as_mut() else {
            // The timer let go while the chunk was being read.
            return Err(timed_out());
        };
        h.read = Some(read);
        self.sent += chunk.len() as u64;
        Ok(Some(Bytes::from(chunk)))
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt as _;
    use scarab_storage::{ChunkSource, StorageError};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(60);

    /// A read that hands out `chunks` in order, with its length known.
    fn read_of(chunks: Vec<Vec<u8>>) -> ChunkedRead {
        struct Chunks(std::collections::VecDeque<Vec<u8>>);
        #[async_trait::async_trait]
        impl ChunkSource for Chunks {
            async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
                Ok(self.0.pop_front())
            }
        }
        let len = chunks.iter().map(|c| c.len() as u64).sum();
        ChunkedRead::new(Some(len), Box::new(Chunks(chunks.into())))
    }

    /// One download per person, sent within [`TIMEOUT`].
    fn one_each() -> DownloadSlots {
        DownloadSlots::new(DownloadLimits {
            per_person: 1,
            send_timeout: TIMEOUT,
            ..DownloadLimits::default()
        })
    }

    /// Whether wes may start a download now.
    fn free(slots: &DownloadSlots) -> bool {
        match slots.try_take("wes") {
            Ok(_) => true,
            Err(NoSlot::Person(1)) => false,
            Err(other) => panic!("{other:?}"),
        }
    }

    /// Two pieces: the slot stays held after the first and goes with the
    /// second, before the stream ends.
    /// Kills: a slot released when the response is built, or only when the
    /// body is dropped.
    #[tokio::test(start_paused = true)]
    async fn a_read_body_releases_its_slot_with_the_last_piece() {
        let slots = one_each();
        let body = slots
            .try_take("wes")
            .unwrap()
            .hold(read_of(vec![vec![7; 1024], vec![7]]));
        let mut body = std::pin::pin!(body);
        assert_eq!(body.next().await.unwrap().unwrap().len(), 1024);
        assert!(!free(&slots), "held while a piece is unsent");
        assert_eq!(body.next().await.unwrap().unwrap().len(), 1);
        assert!(free(&slots), "released with the last piece");
        assert!(body.next().await.is_none());
    }

    /// A read that fails after its first chunk ends the body with an error
    /// (the connection is cut, so the client sees a short body) and lets go
    /// of the slot.
    /// Kills: a body that ends cleanly on a read error, which a client takes
    /// for the whole file.
    #[tokio::test(start_paused = true)]
    async fn a_read_error_mid_body_ends_it_with_an_error() {
        struct FailsAfterOne(bool);
        #[async_trait::async_trait]
        impl ChunkSource for FailsAfterOne {
            async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
                if std::mem::replace(&mut self.0, true) {
                    return Err(StorageError::Backend("http://depot:8080 reset".into()));
                }
                Ok(Some(vec![7; 1024]))
            }
        }
        let slots = one_each();
        let body = slots
            .try_take("wes")
            .unwrap()
            .hold(ChunkedRead::new(Some(4096), Box::new(FailsAfterOne(false))));
        let mut body = std::pin::pin!(body);
        assert_eq!(body.next().await.unwrap().unwrap().len(), 1024);
        let err = body.next().await.unwrap().unwrap_err();
        assert!(!err.to_string().contains("depot"), "{err}");
        assert!(free(&slots), "released on the error");
        assert!(body.next().await.is_none());
    }

    /// A body read slower than the send timeout: polled once, then again
    /// past the deadline, it ends with an error and its slot is back, with
    /// no help from the timer task.
    /// Kills: a body that keeps sending after the deadline, or one whose
    /// slot only the timer task releases.
    #[tokio::test(start_paused = true)]
    async fn a_slow_body_ends_with_an_error_at_the_deadline() {
        let slots = one_each();
        let body = slots
            .try_take("wes")
            .unwrap()
            .hold(read_of(vec![vec![7; 1024], vec![7; 1024]]));
        let mut body = std::pin::pin!(body);
        assert!(body.next().await.unwrap().is_ok());
        assert!(!free(&slots));

        tokio::time::advance(TIMEOUT).await;
        let err = body.next().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(free(&slots), "released at the deadline");
        assert!(body.next().await.is_none());
    }

    /// A body the connection never polls (a client that stopped reading)
    /// still lets go of its slot at the deadline, even though the timer task
    /// first runs after the clock has passed it.
    /// Kills: a deadline counted from the timer task's first poll (`sleep`
    /// inside the task), which never fires here.
    #[tokio::test(start_paused = true)]
    async fn a_body_never_polled_releases_its_slot_at_the_deadline() {
        let slots = one_each();
        let body = slots
            .try_take("wes")
            .unwrap()
            .hold(ChunkedRead::whole(vec![7; 16]));
        assert!(!free(&slots));

        tokio::time::advance(TIMEOUT).await;
        // The timer task runs when this task yields; a few turns at most.
        let mut released = false;
        for _ in 0..16 {
            tokio::task::yield_now().await;
            if free(&slots) {
                released = true;
                break;
            }
        }
        assert!(released, "the slot came back without the body being polled");
        drop(body);
    }
}
