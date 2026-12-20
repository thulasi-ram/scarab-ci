//! A download's response body: a [`ChunkedRead`] from the store sent chunk
//! by chunk, with a deadline that lets go of the read (and of the download's
//! slot, when it has one) when the client stops reading.
//!
//! The body knows nothing of slots: a caller that holds one (a file
//! input's download slot) passes it as the `guard`, which the body drops
//! with the read.
//!
//! Two kinds of deadline:
//!
//! - [`Deadline::Total`]: the whole body must be read by then. A file
//!   input's download ([`DownloadSlot::into_body`](super::DownloadSlot::into_body)),
//!   which is at most the upload cap and holds a slot.
//! - [`Deadline::Idle`]: each chunk must be taken within that long of the
//!   last one. An artifact or a workspace file
//!   ([`DownloadSlots::try_take_browse`](super::DownloadSlots::try_take_browse)),
//!   which has no size cap, so a total deadline would cut a large file on a
//!   slow link.
//!
//! Either way the deadline is kept beside the read, and a timer task drops
//! both when it passes, so a body the connection never polls again (a
//! client that stopped reading) still lets go of its store read. A read
//! error ends the body with an error: the connection is cut and the client
//! sees a short body, never one that looks complete.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use scarab_storage::ChunkedRead;
use tokio::time::Instant;

/// How long an artifact or workspace file download may wait for the client
/// to take its next chunk (git-bug b2ce2d6). Five minutes, so a paused
/// browser download or a slow proxy can pick up again: these downloads have
/// no `Range` support, so a cut body means starting over. A `Range` read
/// would not be cheap on every store: a blob read is checked against its
/// SHA-256, which takes every byte from the start, and the Data Depot slices
/// a range out of a whole-blob read when the blob is not on its warm volume.
///
/// What the window still bounds: a stalled body holds one store read (an
/// S3 connection or a Depot response) and one of its person's and its
/// replica's download slots. A client that takes one chunk per window is
/// ended by the minimum rate ([`MIN_RATE_BYTES`]), and the slots cap how
/// many it holds meanwhile
/// ([`DownloadLimits::browse_per_person`](super::DownloadLimits::browse_per_person)). A file input's download keeps its shorter total
/// deadline, because it holds a download slot that other readers wait for
/// ([`DownloadSlot::into_body`](super::DownloadSlot::into_body)).
///
/// The store reads themselves time out only while a read is waiting for
/// bytes (reqwest's read timeout, as locked), so a client's pause does not
/// end them.
pub(crate) const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The least an idle-limited download must send in each stretch of
/// [`MIN_RATE_WINDOW`] (git-bug b2ce2d6, security recheck R1): 64 KiB.
/// Without it, a reader that takes one chunk every few minutes keeps its
/// slot and store read for as long as it likes. A paused download keeps
/// the bytes it took before the pause in its stretch, so a pause shorter
/// than the idle window survives; a trickle does not.
///
/// The stretch is the idle window, not a shorter one: measured over wall
/// time, a 60 s stretch ends every pause longer than 60 s, which is what
/// the 5-minute window is for. Measured only while the body is polled, it
/// would time the store, not the client: the body is polled when the
/// client's socket takes bytes.
const MIN_RATE_BYTES: u64 = 64 * 1024;

/// See [`MIN_RATE_BYTES`].
const MIN_RATE_WINDOW: Duration = DOWNLOAD_IDLE_TIMEOUT;

/// When a download body lets go of its read.
#[derive(Debug, Clone, Copy)]
pub(super) enum Deadline {
    /// The whole body by then.
    Total(Duration),
    /// Each chunk within that long of the last one.
    Idle(Duration),
}

/// `read` as a stream of body chunks that holds `guard` and the read until the read ends (its last chunk is taken, or as many bytes as
/// its size are sent), the client goes away (the stream is dropped), or the
/// deadline passes: then both are dropped, and the stream ends with an
/// error. The first deadline is fixed here, when the response is built, not
/// when the timer task or the body is first polled.
pub(super) fn send<G: Send + 'static>(
    read: ChunkedRead,
    deadline: Deadline,
    guard: G,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let (first, idle) = match deadline {
        Deadline::Total(d) => (d, None),
        Deadline::Idle(d) => (d, Some(d)),
    };
    let len = read.size();
    let held = Arc::new(Mutex::new(Some(Held {
        read: Some(read),
        deadline: Instant::now() + first,
        _guard: guard,
    })));
    let timer = Arc::downgrade(&held);
    tokio::spawn(async move {
        loop {
            let Some(held) = timer.upgrade() else {
                return;
            };
            let Some(deadline) = lock(&held).as_ref().map(|h| h.deadline) else {
                return;
            };
            drop(held);
            tokio::time::sleep_until(deadline).await;
            let Some(held) = timer.upgrade() else {
                return;
            };
            let mut guard = lock(&held);
            if guard.as_ref().is_some_and(|h| Instant::now() >= h.deadline) {
                guard.take();
                return;
            }
        }
    });
    let sending = Sending {
        held,
        sent: 0,
        len,
        idle,
        stretch: (Instant::now(), 0),
    };
    futures::stream::unfold(Some(sending), |state| async move {
        let mut sending = state?;
        match sending.next().await {
            Ok(Some(chunk)) if sending.len == Some(sending.sent) => {
                sending.release();
                Some((Ok(chunk), None))
            }
            Ok(Some(chunk)) => Some((Ok(chunk), Some(sending))),
            Ok(None) => {
                sending.release();
                None
            }
            Err(e) => {
                sending.release();
                Some((Err(e), None))
            }
        }
    })
}

/// What a download body holds until it is sent: the read, when the body
/// lets go of it, and the caller's guard. The read is out of it while a
/// chunk is being read.
struct Held<G> {
    read: Option<ChunkedRead>,
    deadline: Instant,
    _guard: G,
}

fn lock<G>(held: &Mutex<Option<Held<G>>>) -> std::sync::MutexGuard<'_, Option<Held<G>>> {
    held.lock().unwrap_or_else(|e| e.into_inner())
}

/// A download body being sent.
struct Sending<G> {
    held: Arc<Mutex<Option<Held<G>>>>,
    sent: u64,
    len: Option<u64>,
    /// `Some` for [`Deadline::Idle`]: each chunk sent moves the deadline.
    idle: Option<Duration>,
    /// For an idle-limited body: when the current stretch of
    /// [`MIN_RATE_WINDOW`] began, and the bytes sent in it.
    stretch: (Instant, u64),
}

impl<G> Sending<G> {
    /// Drop the read and the guard.
    fn release(&self) {
        lock(&self.held).take();
    }

    /// The next chunk, `None` at the end, or why the body ends here.
    async fn next(&mut self) -> Result<Option<Bytes>, std::io::Error> {
        let timed_out = || {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the download was not read in time",
            )
        };
        let taken = lock(&self.held)
            .as_mut()
            .filter(|h| Instant::now() < h.deadline)
            .and_then(|h| Some((h.read.take()?, h.deadline)));
        let Some((mut read, deadline)) = taken else {
            return Err(timed_out());
        };
        let chunk = match tokio::time::timeout_at(deadline, read.next_chunk()).await {
            Err(_) => return Err(timed_out()),
            Ok(Err(e)) => {
                // The text may name the Data Depot's address: logged, and
                // the body ends with a fixed one.
                tracing::warn!(error = %e, "download: the read failed after the first byte");
                return Err(std::io::Error::other("the file could not be read"));
            }
            Ok(Ok(None)) => return Ok(None),
            Ok(Ok(Some(chunk))) => chunk,
        };
        let mut held = lock(&self.held);
        let Some(h) = held.as_mut() else {
            // The timer let go while the chunk was being read.
            return Err(timed_out());
        };
        h.read = Some(read);
        if let Some(idle) = self.idle {
            h.deadline = Instant::now() + idle;
            // The minimum rate, checked as each stretch ends.
            let (began, bytes) = &mut self.stretch;
            *bytes += chunk.len() as u64;
            if Instant::now() >= *began + MIN_RATE_WINDOW {
                if *bytes < MIN_RATE_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "the download was read too slowly",
                    ));
                }
                *began = Instant::now();
                *bytes = 0;
            }
        }
        self.sent += chunk.len() as u64;
        Ok(Some(Bytes::from(chunk)))
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt as _;
    use scarab_storage::{ChunkSource, StorageError};

    use super::*;

    const IDLE: Duration = Duration::from_secs(60);

    /// A read of `n` chunks of 1 KiB, size unknown.
    fn chunks(n: usize) -> ChunkedRead {
        struct Chunks(usize);
        #[async_trait::async_trait]
        impl ChunkSource for Chunks {
            async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StorageError> {
                if self.0 == 0 {
                    return Ok(None);
                }
                self.0 -= 1;
                Ok(Some(vec![7; 1024]))
            }
        }
        ChunkedRead::new(None, Box::new(Chunks(n)))
    }

    /// An idle deadline moves with each chunk: a body read a chunk every
    /// 40 s (under the 60 s idle limit) runs past 60 s in all and ends
    /// cleanly; one left unread for longer than the limit ends with an
    /// error.
    /// Kills: an idle deadline that does not move (a total one in
    /// disguise); an idle body that never times out.
    #[tokio::test(start_paused = true)]
    async fn an_idle_deadline_moves_with_each_chunk() {
        let body = send(chunks(3), Deadline::Idle(IDLE), ());
        let mut body = std::pin::pin!(body);
        for _ in 0..3 {
            assert!(body.next().await.unwrap().is_ok());
            tokio::time::advance(Duration::from_secs(40)).await;
        }
        assert!(body.next().await.is_none());

        let body = send(chunks(3), Deadline::Idle(IDLE), ());
        let mut body = std::pin::pin!(body);
        assert!(body.next().await.unwrap().is_ok());
        tokio::time::advance(IDLE).await;
        let err = body.next().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(body.next().await.is_none());
    }

    /// An artifact or workspace file download survives a client pause of 4
    /// minutes (a paused browser download), which the 60 s window cut
    /// (git-bug b2ce2d6), and still ends once the client takes nothing for
    /// [`DOWNLOAD_IDLE_TIMEOUT`].
    /// Kills: the window put back to 60 s; an idle body that never ends.
    #[tokio::test(start_paused = true)]
    async fn a_download_survives_a_four_minute_pause() {
        let idle = Deadline::Idle(DOWNLOAD_IDLE_TIMEOUT);
        let body = send(chunks(2), idle, ());
        let mut body = std::pin::pin!(body);
        assert!(body.next().await.unwrap().is_ok());
        tokio::time::advance(Duration::from_secs(4 * 60)).await;
        assert!(body.next().await.unwrap().is_ok());
        assert!(body.next().await.is_none());

        let body = send(chunks(2), idle, ());
        let mut body = std::pin::pin!(body);
        assert!(body.next().await.unwrap().is_ok());
        tokio::time::advance(DOWNLOAD_IDLE_TIMEOUT).await;
        assert!(body.next().await.unwrap().is_err());
    }

    /// A reader that takes a 1 KiB chunk every 4 minutes stays inside the
    /// idle window, and is ended once a stretch of [`MIN_RATE_WINDOW`] has
    /// sent under [`MIN_RATE_BYTES`] (security recheck R1 of b2ce2d6).
    /// Kills: an idle-limited body a trickle keeps open for ever, holding
    /// its slot and store read.
    #[tokio::test(start_paused = true)]
    async fn a_trickle_reader_is_ended_by_the_minimum_rate() {
        let body = send(chunks(100), Deadline::Idle(DOWNLOAD_IDLE_TIMEOUT), ());
        let mut body = std::pin::pin!(body);
        assert!(body.next().await.unwrap().is_ok());
        tokio::time::advance(Duration::from_secs(4 * 60)).await;
        assert!(
            body.next().await.unwrap().is_ok(),
            "4 min in: within the stretch"
        );
        tokio::time::advance(Duration::from_secs(4 * 60)).await;
        let err = body.next().await.unwrap().unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(body.next().await.is_none());
    }
}
