//! The blob routes: reads from the warm tier, a pack or the cold store,
//! ranged reads, and writes to the warm tier.

use crate::depot::workspaced::touch_warm_read;
use crate::depot::workspaced::warm_blob_path;
use crate::depot::workspaced::warm_has;
use crate::depot::workspaced::warm_volume_error;
use std::sync::atomic::AtomicU64;

use axum::body::Body;
use axum::extract::{FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::auth::{fence_claim, valid_address, Authenticated};
use crate::depot::workspaced::blob_authz::authorize_blob;
use crate::depot::workspaced::hash_hex;
use crate::depot::workspaced::pack::{
    blob_size_via_pack_then_loose, blob_via_pack_then_loose, durability_of, pack_append, Durability,
};
use crate::depot::workspaced::{rate_limited, warm_put, WorkspaceState, WsError};
use crate::depot::workspaced::{BLOB_PUT_BUDGET_BYTES, BLOB_PUT_BUDGET_WAIT};

// ---------------------------------------------------------------------------
// Blobs
// ---------------------------------------------------------------------------

/// A `Range: bytes=<first>-<last>` header, if present and well-formed.
///
/// Only the single-range `bytes=first-last` and `bytes=first-` forms are
/// supported; a suffix range (`bytes=-N`) or a multi-range request is treated as
/// no range at all and the whole blob is returned, which is a legal (if
/// unhelpful) answer under RFC 9110 §14.2.
fn parse_range(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let raw = headers.get(axum::http::header::RANGE)?.to_str().ok()?;
    let spec = raw.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (first, last) = spec.split_once('-')?;
    let first = first.trim().parse::<u64>().ok()?;
    let last = match last.trim() {
        "" => None,
        s => Some(s.parse::<u64>().ok()?),
    };
    if matches!(last, Some(l) if l < first) {
        return None;
    }
    Some((first, last))
}

/// `GET /v1/cas/blobs/{hash}` — the blob's bytes, **streamed**, with `Range`.
///
/// Streamed off the warm volume rather than returned through
/// [`Cas::get_blob`], which is `-> Vec<u8>` and would buffer the whole blob in
/// the service before the first byte reached the client. On a warm miss the
/// tiered read pulls it through from cold (which does backfill warm), and that
/// one is buffered — the cold port has no range read either. That asymmetry is
/// the reason [`scarab_storage::content::ContentSource`] exists.
///
/// **`Range` is an addition to the protocol as originally tabled**, and a
/// deliberate one: `ContentSource::read_range` is the whole reason that port
/// exists (a FUSE `read` of one page must not transfer a 2 GB blob), and without
/// server-side ranges the client's implementation of it would have to download
/// the blob and slice — a facade with the right signature and none of the
/// property. A ranged request answers `206` with `content-range`.
pub(super) async fn get_blob(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    headers: HeaderMap,
    Path(hash): Path<String>,
) -> Result<Response, WsError> {
    let hash = valid_address(&hash)?;
    // Authorized, not just authenticated (ticket 52ef3aa) — and ONE gate for
    // the plain and the ranged read alike (amendment F7): the range branch
    // below is the same bytes through a window.
    authorize_blob(&state, &headers, &claims, &hash).await?;

    if let Some((first, last)) = parse_range(&headers) {
        // No fenced production caller ranges today (lazy delivery cancelled,
        // ADR-0066) — the in-file tests are this gate's only coverage (F7).
        return ranged_blob(&state, &hash, first, last).await;
    }

    let path = warm_blob_path(&state, &hash);
    match tokio::fs::File::open(&path).await {
        Ok(file) => {
            // NOT `unwrap_or(0)`. A `stat` failure on an already-open handle is a
            // broken volume, and answering `content-length: 0` while then
            // streaming real bytes is a lie the client cannot detect — reqwest
            // would report a body length that disagrees with the body.
            let meta = file
                .metadata()
                .await
                .map_err(|e| warm_volume_error("get_blob metadata", &path, e))?;
            let len = meta.len();
            touch_warm_read(path.clone(), meta.modified().ok());
            let mut resp = Body::from_stream(file_chunks(file)).into_response();
            let h = resp.headers_mut();
            h.insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/octet-stream"),
            );
            if let Ok(v) = axum::http::HeaderValue::from_str(&len.to_string()) {
                h.insert(axum::http::header::CONTENT_LENGTH, v);
            }
            return Ok(resp);
        }
        // A genuine miss: fall through to cold below.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(warm_volume_error("get_blob open", &path, e)),
    }

    // Warm miss: the pack index first (ranged read, backfills warm), then the
    // loose cold object (dual-read migration, ADR-0067).
    let data = blob_via_pack_then_loose(&state, &hash).await?;
    let mut resp = data.into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/octet-stream"),
    );
    Ok(resp)
}

/// Serve one byte range. Seeks the warm file so a one-page read costs one page;
/// falls back to a whole cold read plus a slice when warm does not have it
/// (slow, never wrong, and it backfills warm so the next range is cheap).
async fn ranged_blob(
    state: &WorkspaceState,
    hash: &str,
    first: u64,
    last: Option<u64>,
) -> Result<Response, WsError> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let warm = warm_blob_path(state, hash);
    let opened = match tokio::fs::File::open(&warm).await {
        Ok(file) => Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(warm_volume_error("ranged_blob open", &warm, e)),
    };
    let (data, total) = match opened {
        Some(mut file) => {
            // NOT `unwrap_or(0)`. With `total = 0` every range is unsatisfiable,
            // so this handler would answer `416 content-range: bytes */0` — an
            // authoritative, terminal "this object is empty" — for a blob that is
            // not empty. A `500` gets retried; a `416` never does, and the caller
            // (a lazy mount's `read`) would treat it as end-of-file and silently
            // serve a truncated workspace.
            let meta = file
                .metadata()
                .await
                .map_err(|e| warm_volume_error("ranged_blob metadata", &warm, e))?;
            let total = meta.len();
            touch_warm_read(warm.clone(), meta.modified().ok());
            if first >= total {
                // RFC 9110 §15.5.17: an unsatisfiable range.
                let mut resp = Response::new(Body::empty());
                *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                if let Ok(v) = axum::http::HeaderValue::from_str(&format!("bytes */{total}")) {
                    resp.headers_mut()
                        .insert(axum::http::header::CONTENT_RANGE, v);
                }
                return Ok(resp);
            }
            let end = last.map(|l| l.min(total - 1)).unwrap_or(total - 1);
            let want = (end - first + 1) as usize;
            file.seek(std::io::SeekFrom::Start(first))
                .await
                .map_err(|e| WsError::Backend(e.to_string()))?;
            let mut buf = vec![0u8; want];
            file.read_exact(&mut buf)
                .await
                .map_err(|e| WsError::Backend(e.to_string()))?;
            (buf, total)
        }
        // Warm miss: whole member via the pack index (which backfills warm), or
        // the whole loose blob through cold (ditto) — then slice. The pack read
        // fetches the member entire rather than ranging at `offset + first`,
        // because a partial read cannot be verified against its address; the
        // backfill makes the next range a warm seek anyway.
        None => {
            let whole = blob_via_pack_then_loose(state, hash).await?;
            let total = whole.len() as u64;
            if first >= total {
                let mut resp = Response::new(Body::empty());
                *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
                return Ok(resp);
            }
            let end = last.map(|l| l.min(total - 1)).unwrap_or(total - 1);
            (whole[first as usize..=end as usize].to_vec(), total)
        }
    };

    let end = first + data.len() as u64 - 1;
    let mut resp = data.into_response();
    *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
    let h = resp.headers_mut();
    h.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!("bytes {first}-{end}/{total}")) {
        h.insert(axum::http::header::CONTENT_RANGE, v);
    }
    Ok(resp)
}

/// Read a file as a stream of 64 KiB chunks.
///
/// Hand-rolled with `futures::stream::unfold` rather than `tokio_util`'s
/// `ReaderStream`, because `tokio-util` is not a dependency of this workspace
/// and one `unfold` is cheaper than a new dependency.
fn file_chunks(
    file: tokio::fs::File,
) -> impl futures::Stream<Item = Result<Vec<u8>, std::io::Error>> + Send {
    use tokio::io::AsyncReadExt;
    futures::stream::unfold(Some(file), |state| async move {
        let mut file = state?;
        let mut buf = vec![0u8; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok(buf), Some(file)))
            }
            Err(e) => Some((Err(e), None)),
        }
    })
}

/// `HEAD /v1/cas/blobs/{hash}` — `content-length` only. The point is to answer
/// `getattr` without transferring content.
pub(super) async fn head_blob(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    headers: HeaderMap,
    Path(hash): Path<String>,
) -> Result<Response, WsError> {
    let hash = valid_address(&hash)?;
    // Same gate as the GETs (ticket 52ef3aa amendment F7): a HEAD answers
    // the blob's SIZE, which is disclosure enough to authorize. No fenced
    // production caller HEADs today (lazy delivery cancelled) — the in-file
    // tests are this gate's only coverage.
    authorize_blob(&state, &headers, &claims, &hash).await?;

    let path = warm_blob_path(&state, &hash);
    let len = match tokio::fs::metadata(&path).await {
        Ok(meta) => {
            // A `getattr` is a use: a lazily-mounted workspace that only ever
            // HEADs a file must not look eviction-cold.
            touch_warm_read(path.clone(), meta.modified().ok());
            meta.len()
        }
        // Not warm: the pack index answers the size with NO read at all
        // (ADR-0067 part 9); only a loose-only legacy blob still pays the
        // full cold read (which backfills warm, so the second HEAD is cheap).
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            blob_size_via_pack_then_loose(&state, &hash).await?
        }
        // A broken volume must not answer as a miss: `blob_size` is what a lazy
        // mount's `getattr` calls, and a wrong size there is a wrong file.
        Err(e) => return Err(warm_volume_error("head_blob", &path, e)),
    };
    let mut resp = Response::new(Body::empty());
    if let Ok(v) = axum::http::HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut()
            .insert(axum::http::header::CONTENT_LENGTH, v);
    }
    Ok(resp)
}

/// `PUT /v1/cas/blobs/{hash}` — store bytes under a hash the client already
/// knows.
///
/// PUT-by-known-hash rather than POST-and-return-hash: it is idempotent, it is
/// cacheable, and it lets the service **reject corruption at the door**. The
/// client always knows the hash anyway — it hashed the file to decide whether to
/// upload at all.
///
/// `201` stored · `200` already had it · `400` the body does not hash to
/// `{hash}` · `503` the [`BlobPutPermit`] budget stayed full.
///
/// The extractor order is the memory bound: the token is checked, then the
/// body's share of the PUT budget is taken, and only then is the body read.
pub(super) async fn put_blob(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    headers: HeaderMap,
    Path(hash): Path<String>,
    _permit: BlobPutPermit,
    body: axum::body::Bytes,
) -> Result<Response, WsError> {
    let hash = valid_address(&hash)?;
    let durability = durability_of(&headers, fence_claim(&claims))?;

    // One owned buffer for the whole handler. `Vec::from(Bytes)` takes over
    // the allocation without a copy when the `Bytes` is its only owner, which
    // is the case for a body axum collected from several chunks (every large
    // one). The warm write consumes it last, below; it used to get its own
    // `to_vec()` copy, so a 2 GiB PUT held 4 GiB.
    let body: Vec<u8> = Vec::from(body);
    // Hashing 2 GiB takes seconds of CPU: off the async workers.
    let (body, actual) = tokio::task::spawn_blocking(move || {
        let actual = hash_hex(&body);
        (body, actual)
    })
    .await
    .map_err(|e| WsError::Backend(format!("hashing a blob body: {e}")))?;
    if actual != hash {
        tracing::warn!(
            claimed = %hash,
            actual = %actual,
            "workspace service: 400 — blob body does not hash to its address"
        );
        return Err(WsError::BadRequest(format!(
            "body hashes to {actual}, not {hash}"
        )));
    }

    // `200 already had it` vs `201 stored` is decided by whether WARM has it —
    // that is the only cheap existence question available (see `have`) — and the
    // write happens either way: an idempotent overwrite of identical bytes is
    // cheaper than a shortcut whose premise can go stale.
    //
    // **Warm, plus the fence's pack.** This handler used to write through
    // `TieredObjectStore::put` — cold first, a round trip per object, the cost
    // ADR-0061 measured at 81–88% of a Step boundary. ADR-0064 moved durability
    // to a deferred flush; ADR-0067 part 4 retired the second pass entirely:
    // a FENCED durable PUT streams into its fence's pack below — one multipart
    // upload per drain, not a cold round trip per object — and the drain
    // record's transaction is what publishes it. Re-adding a per-PUT cold
    // write here would restore the old cost silently, because nothing would
    // fail.
    let already = warm_has(&warm_blob_path(&state, &hash)).await?;

    // ADR-0067 parts 4–6: a fence's DURABLE bytes stream into its pack as
    // they arrive — durable-at-the-drain, no second pass. Cache-only is only
    // the warm seed below, unpromised. `durability_of` already guarantees
    // Durable implies a fence (a fenceless durable label is a 400 at the
    // door): there is no fenceless durable arm here, because without a pack
    // nothing could keep the promise — the fenceless warm seed is a cache
    // entry, full stop.
    //
    // Before the warm write, so the warm write can take the buffer without a
    // copy. Either failure fails the PUT, and the client's re-PUT is
    // idempotent on both sides: the session skips a member it already packed,
    // and the warm write overwrites identical bytes.
    if durability == Durability::Durable {
        if let Some(fence) = fence_claim(&claims) {
            pack_append(&state, fence, PackMemberKind::Blob, &hash, &body).await?;
        }
    }

    // A warm ENOSPC here fails the PUT loudly — durable label or not — even
    // though the LRU sweep (git-bug cba7165) now bounds the volume: the sweep
    // evicts ahead on its own cadence, and a fill rate that outruns it keeps
    // the contract it always had (`warm_full_total` counts it, the client
    // retries). Letting a DURABLE put skip the warm seed and survive on its
    // pack alone would be honest post-ADR-0067, but it is a contract change —
    // a separate ticket (cba7165 OQ2), not a side effect of eviction.
    warm_put(&state, &format!("blobs/{hash}"), body).await?;

    Ok(if already {
        StatusCode::OK.into_response()
    } else {
        StatusCode::CREATED.into_response()
    })
}

/// A blob PUT's share of the replica's PUT budget
/// (`WorkspaceState::blob_put_budget`), taken from its `Content-Length`
/// before the body is read and held until the handler returns.
///
/// The share is the declared length, capped at the whole budget. A body with
/// no `Content-Length` (a chunked upload: the client's file-input graft
/// streams a GET into a PUT) takes the whole budget, because the body limit
/// lets it grow to `MAX_BLOB_BYTES` and nothing smaller would be a bound.
/// So a body larger than the budget, or of unknown length, runs alone, and
/// the bodies a replica holds at once never pass the larger of the budget
/// and one maximum-size blob.
///
/// A request waits up to [`BLOB_PUT_BUDGET_WAIT`] for its share, then gets
/// 503 with `Retry-After`. `scarab-wsfetch` retries a 5xx inside its retry
/// window (and so would a 429; 503 is the status for "this server is
/// loaded", which is the case here). The wait holds a connection and no
/// body bytes, and only a caller with a valid token reaches it: the
/// [`Authenticated`] extractor runs first.
///
/// A `Content-Length` larger than `MAX_BLOB_BYTES` takes the whole budget
/// and is then refused by the body extractor (413) without reading the body.
pub(super) struct BlobPutPermit {
    _held: tokio::sync::OwnedSemaphorePermit,
}

impl FromRequestParts<WorkspaceState> for BlobPutPermit {
    type Rejection = WsError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &WorkspaceState,
    ) -> Result<Self, Self::Rejection> {
        let declared = parts
            .headers
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let share = declared
            .unwrap_or(u64::MAX)
            .min(u64::from(BLOB_PUT_BUDGET_BYTES)) as u32;
        let acquire = state.blob_put_budget.clone().acquire_many_owned(share);
        match tokio::time::timeout(BLOB_PUT_BUDGET_WAIT, acquire).await {
            Ok(Ok(permit)) => Ok(BlobPutPermit { _held: permit }),
            // The semaphore is never closed; refuse rather than run unbounded.
            Ok(Err(_closed)) => Err(WsError::Backend("the blob PUT budget is closed".into())),
            Err(_elapsed) => {
                if rate_limited(&BLOB_PUT_BUSY_LOGGED, 10) {
                    tracing::warn!(
                        share,
                        budget = BLOB_PUT_BUDGET_BYTES,
                        wait_secs = BLOB_PUT_BUDGET_WAIT.as_secs(),
                        "workspace service: 503 — the blob PUT budget stayed full; the \
                         client retries. Many large uploads at once, or a slow client \
                         holding its share (logged at most every 10 s)"
                    );
                }
                Err(WsError::Busy)
            }
        }
    }
}

/// When the last "blob PUT budget full" warning was logged (unix seconds),
/// for [`rate_limited`].
static BLOB_PUT_BUSY_LOGGED: AtomicU64 = AtomicU64::new(0);
