//! What a blob PUT must pass before the Depot holds its body: a declared
//! length, a share of the replica's PUT budget, and a read that keeps moving.
//!
//! The handler takes the raw [`Body`] and hands it here, so nothing reads it
//! before these checks. The route's body limit is enforced here too: axum's
//! `DefaultBodyLimit` applies to the `Bytes` and `Json` extractors, not to a
//! raw `Body`.

use std::sync::atomic::AtomicU64;

use axum::body::{Body, HttpBody};
use axum::http::HeaderMap;
use futures::StreamExt;

use crate::depot::workspaced::{rate_limited, WorkspaceState, WsError};
use crate::depot::workspaced::{
    BLOB_BODY_IDLE, BLOB_PUT_BUDGET_BYTES, BLOB_PUT_BUDGET_WAIT, MAX_BLOB_BYTES,
};

/// A blob PUT's share of the replica's PUT budget
/// (`WorkspaceState::blob_put_budget`). The handler keeps it until it
/// returns, because the body it pays for lives that long.
pub(super) struct BlobPutShare {
    _held: tokio::sync::OwnedSemaphorePermit,
}

/// Read a blob PUT's body, in this order:
///
/// 1. **The length.** The body's exact size (hyper reports the
///    `Content-Length` it frames the body by), else the `Content-Length`
///    header. None is 411; over `MAX_BLOB_BYTES` is 413. Both before a byte
///    is read. A body of unknown length could only be paid for with the whole
///    budget. `scarab-wsfetch` sends the length on every blob PUT from 0.25.0
///    (4c06a321b set it on `make_durable`'s streamed PUT, the last one without
///    it), and this refusal shipped in the release after that.
/// 2. **A share of the budget**: the length, capped at the whole budget, so
///    a blob larger than the budget runs alone. A request waits up to
///    [`BLOB_PUT_BUDGET_WAIT`], then 503 with `Retry-After`. The wait holds a
///    connection and no body bytes, and only a caller with a valid token
///    reaches it: the handler's `Authenticated` extractor runs first. After
///    a 503 the body is read and thrown away ([`discard_body`]), so the
///    client reads the answer instead of a reset connection. After a 411 only
///    its first MiB is, and the answer closes the connection.
/// 3. **A read that keeps moving**: 408 when no bytes arrive for
///    [`BLOB_BODY_IDLE`], or when the whole body takes longer than the
///    client's own bound for it (`put_timeout` of its length: at least 60 s,
///    and at least 1 s per MiB). More bytes than the length is 400. Dropping
///    the request releases the share, so a caller that stops sending cannot
///    hold the budget past these bounds.
pub(super) async fn read_blob_body(
    state: &WorkspaceState,
    headers: &HeaderMap,
    body: Body,
) -> Result<(Vec<u8>, BlobPutShare), WsError> {
    let len = match declared_len(headers, &body) {
        Ok(len) => len,
        Err(e @ WsError::LengthRequired) => {
            // Read a little, so a small body's client reads the 411; the
            // answer closes the connection, so a large body is cut, not read.
            // A length-less PUT takes no share, so its discard is bounded
            // here instead of by its length.
            discard_body(body, LENGTHLESS_DISCARD_BYTES, LENGTHLESS_DISCARD_TIME);
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    let share = match take_share(state, len).await {
        Ok(share) => share,
        Err(e) => {
            discard_body(body, len, scarab_workspace_client::put_timeout(len));
            return Err(e);
        }
    };
    let bytes = read_within_deadlines(body, len).await?;
    Ok((bytes, share))
}

fn declared_len(headers: &HeaderMap, body: &Body) -> Result<u64, WsError> {
    let header = || {
        headers
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
    };
    let len = body
        .size_hint()
        .exact()
        .or_else(header)
        .ok_or(WsError::LengthRequired)?;
    if len > MAX_BLOB_BYTES as u64 {
        return Err(WsError::PayloadTooLarge);
    }
    Ok(len)
}

async fn take_share(state: &WorkspaceState, len: u64) -> Result<BlobPutShare, WsError> {
    // Fits a u32: capped at the budget, which is a u32.
    let share = len.min(u64::from(BLOB_PUT_BUDGET_BYTES)) as u32;
    let acquire = state.blob_put_budget.clone().acquire_many_owned(share);
    match tokio::time::timeout(BLOB_PUT_BUDGET_WAIT, acquire).await {
        Ok(Ok(held)) => Ok(BlobPutShare { _held: held }),
        // The semaphore is never closed; refuse rather than run unbounded.
        Ok(Err(_closed)) => Err(WsError::Backend("the blob PUT budget is closed".into())),
        Err(_elapsed) => {
            if rate_limited(&BLOB_PUT_BUSY_LOGGED, 10) {
                tracing::warn!(
                    share,
                    budget = BLOB_PUT_BUDGET_BYTES,
                    wait_secs = BLOB_PUT_BUDGET_WAIT.as_secs(),
                    "workspace service: 503 — the blob PUT budget stayed full; the \
                     client retries. Many large uploads at once (logged at most every 10 s)"
                );
            }
            Err(WsError::Busy)
        }
    }
}

/// Read a refused PUT's body and throw it away, in a task of its own: at most
/// `limit` bytes, for at most `total`, and no longer than [`BLOB_BODY_IDLE`]
/// between chunks. A 503 passes its length and the client's own bound for
/// it, as for a body that is kept; a 411 passes
/// [`LENGTHLESS_DISCARD_BYTES`] and [`LENGTHLESS_DISCARD_TIME`]. Nothing is
/// held: each chunk is dropped as it comes.
///
/// A client sends its body while the PUT waits for a share. A server that
/// answers and closes with those bytes unread makes the kernel reset the
/// connection, and the reset can discard the 503 before the client reads
/// it: the client then sees a transport error, and the drain restarts its
/// whole leg instead of waiting out the 503 on that PUT (flow audit 0.25.0
/// M2). Reading the body to its end lets the connection close cleanly or be
/// used again.
fn discard_body(body: Body, limit: u64, total: std::time::Duration) {
    tokio::spawn(async move {
        let started = tokio::time::Instant::now();
        let mut chunks = body.into_data_stream();
        let mut read = 0u64;
        loop {
            let deadline = (tokio::time::Instant::now() + BLOB_BODY_IDLE).min(started + total);
            match tokio::time::timeout_at(deadline, chunks.next()).await {
                Ok(Some(Ok(chunk))) => {
                    read += chunk.len() as u64;
                    if read > limit {
                        return;
                    }
                }
                Ok(None) | Ok(Some(Err(_))) | Err(_) => return,
            }
        }
    });
}

async fn read_within_deadlines(body: Body, len: u64) -> Result<Vec<u8>, WsError> {
    let started = tokio::time::Instant::now();
    let total = scarab_workspace_client::put_timeout(len);
    let mut chunks = body.into_data_stream();
    // The share already pays for the length, and the pages of an untouched
    // capacity are not resident until written.
    let mut bytes = Vec::with_capacity(len as usize);
    loop {
        let idle_end = tokio::time::Instant::now() + BLOB_BODY_IDLE;
        let deadline = idle_end.min(started + total);
        let chunk = match tokio::time::timeout_at(deadline, chunks.next()).await {
            Ok(None) => break,
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(e))) => {
                return Err(WsError::BadRequest(format!("reading the blob body: {e}")))
            }
            Err(_elapsed) => {
                let idle = deadline == idle_end;
                tracing::warn!(
                    received = bytes.len(),
                    len,
                    idle,
                    "workspace service: 408 — a blob PUT body stopped arriving (no bytes \
                     for {} s) or took longer than {} s; the request is dropped",
                    BLOB_BODY_IDLE.as_secs(),
                    total.as_secs()
                );
                return Err(WsError::BodyTimeout);
            }
        };
        if bytes.len() as u64 + chunk.len() as u64 > len {
            return Err(WsError::BadRequest(format!(
                "the body is longer than its {len}-byte Content-Length"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() as u64 != len {
        return Err(WsError::BadRequest(format!(
            "the body ended at {} of its {len} bytes",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// How much of a length-less PUT's body is read and dropped before its 411
/// closes the connection, and for how long at most. A length-less PUT takes no
/// share of the budget, so this, not its length, bounds what each one costs.
const LENGTHLESS_DISCARD_BYTES: u64 = 1024 * 1024;
const LENGTHLESS_DISCARD_TIME: std::time::Duration = std::time::Duration::from_secs(5);

/// When the last "blob PUT budget full" warning was logged (unix seconds),
/// for [`rate_limited`].
static BLOB_PUT_BUSY_LOGGED: AtomicU64 = AtomicU64::new(0);
