//! The blob routes: reads from the warm tier, a pack or the cold store,
//! ranged reads, and writes to the warm tier.

use crate::depot::workspaced::touch_warm_read;
use crate::depot::workspaced::warm_blob_path;
use crate::depot::workspaced::warm_volume_error;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::auth::{fence_claim, valid_address, Authenticated};
use crate::depot::workspaced::blob_authz::authorize_blob;
use crate::depot::workspaced::blob_body::read_blob_body;
use crate::depot::workspaced::hash_hex;
use crate::depot::workspaced::marks::seed_warm;
use crate::depot::workspaced::pack::{
    blob_size_via_pack_then_loose, blob_via_pack_then_loose, durability_of, pack_append, Durability,
};
use crate::depot::workspaced::{WorkspaceState, WsError};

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
/// `{hash}` or its length · `408` the body stalled · `411` no length · `413` over
/// `MAX_BLOB_BYTES` · `503` the PUT budget stayed full (see
/// [`read_blob_body`]).
///
/// The token is checked by the `Authenticated` extractor before the handler
/// runs; the body is read only by [`read_blob_body`], after its length is
/// known and its share of the budget is held.
pub(super) async fn put_blob(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    headers: HeaderMap,
    Path(hash): Path<String>,
    body: Body,
) -> Result<Response, WsError> {
    let hash = valid_address(&hash)?;
    let durability = durability_of(&headers, fence_claim(&claims))?;

    // One owned buffer for the whole handler; the warm write consumes it
    // last, below. It used to get its own `to_vec()` copy, so a 2 GiB PUT
    // held 4 GiB. `_share` lives to the end of the handler, as the body does.
    let (body, _share) = read_blob_body(&state, &headers, body).await?;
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
    // that is the only cheap existence question available (see `have`), and a
    // fence is told so for its own Org's content only. The warm write is
    // skipped only for the caller's own content of the right length, where
    // the mtime call checks that the file is still there; anything else is
    // overwritten ([`seed_warm`]).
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
    //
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
    let already = seed_warm(
        &state,
        PackMemberKind::Blob,
        &hash,
        body,
        fence_claim(&claims),
    )
    .await?;

    Ok(if already {
        StatusCode::OK.into_response()
    } else {
        StatusCode::CREATED.into_response()
    })
}
