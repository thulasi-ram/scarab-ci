//! Health and metrics: `/healthz`, `/readyz` and `/metrics`.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use scarab_storage::{ObjectStore, StorageError};

use crate::depot::workspaced::{
    rate_limited, WorkspaceState, PACK_COPY_BAD, PACK_RECLAIM_ORPHAN_BYTES,
    PACK_RECLAIM_ORPHAN_OBJECTS, PACK_RECLAIM_PACKS, PACK_RECLAIM_PASS_SKIPPED, PACK_RECLAIM_ROWS,
    WARM_BUDGET_BYTES, WARM_EVICTED_BYTES_CACHE, WARM_EVICTED_BYTES_DURABLE,
    WARM_EVICTED_OBJECTS_CACHE, WARM_EVICTED_OBJECTS_DURABLE, WARM_EVICT_PASS_SKIPPED,
    WARM_INODES_FLOOR, WARM_INODES_FREE, WARM_INODES_TOTAL, WARM_PUT_FULL, WARM_READ_FAILED,
};

// ---------------------------------------------------------------------------
// Health / metrics
// ---------------------------------------------------------------------------

/// When `/readyz` last warned about a full warm tier (unix seconds).
static READYZ_FULL_WARNED: AtomicU64 = AtomicU64::new(0);

pub(super) async fn healthz() -> &'static str {
    "ok"
}

/// `GET /readyz` — **warm writable + cold reachable**. Deliberately NOT the
/// control plane's readiness.
///
/// The control plane's `/readyz` asks the database a question. This role does
/// connect to Postgres now (ADR-0067 part 2, lazily) but deliberately keeps it
/// OUT of readiness: the content path must keep serving through a database
/// outage, so a DB check here would pull healthy replicas out of rotation for
/// exactly the routes that still work. Reusing the control plane's probe would
/// also, worse, report ready while the warm volume was read-only.
///
/// Warm is probed by **writing**, not reading: a full or read-only volume is the
/// failure this service actually has, and a read probe cannot see either. Cold
/// is probed for **reachability** only — the expensive write-probe ran once, at
/// boot (`boot_probe_cold`, ADR-0067 part 1), and a per-scrape write against a
/// real bucket would be cost without signal.
///
/// **A full warm tier stays ready** (git-bug 6daae1d). Reads still work (a
/// warm miss falls through to the packs), and an unready Depot would drop out
/// of its Service for reads too, and hold the StatefulSet's rolling update,
/// the very upgrade that could fix it. The condition is reported instead: a
/// WARN at most once a minute, and `scarab_workspace_warm_full_total`, which
/// also tells the warm sweep to evict under pressure. Any other probe error
/// (a read-only or failing volume) still fails readiness.
pub(super) async fn readyz(State(state): State<WorkspaceState>) -> Response {
    match state.warm.put("readyz/probe", b"ready".to_vec()).await {
        Ok(()) => {}
        Err(e) if scarab_storage::tiered::is_out_of_space(&e) => {
            WARM_PUT_FULL.fetch_add(1, Ordering::Relaxed);
            if rate_limited(&READYZ_FULL_WARNED, 60) {
                tracing::warn!(
                    warm_dir = %state.warm_dir.display(),
                    error = %e,
                    "readyz: the warm tier is out of space; staying ready (reads fall \
                     through to the packs) while writes are refused with 507"
                );
            }
        }
        Err(e) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("warm tier not writable: {e}"),
            )
                .into_response();
        }
    }
    // NotFound = reachable; only a backend error means unready. Same convention
    // as the control plane's object-store probe.
    if let Err(StorageError::Backend(e)) = state.cold.get("readyz/probe").await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("cold tier unreachable: {e}"),
        )
            .into_response();
    }
    "ready".into_response()
}

/// `GET /metrics` — Prometheus text exposition.
///
/// `scarab_workspace_warm_used_bytes` against
/// `scarab_workspace_warm_budget_bytes`, and
/// `scarab_workspace_warm_inodes_free` against
/// `scarab_workspace_warm_inodes_floor`, are the pressure signals: the sweep
/// (git-bug cba7165, 6daae1d) holds used under budget and free inodes over
/// the floor by evicting to the low-water mark, and the evicted counters say
/// what the bound is costing —
/// `class="durable"` evictions are free (re-fetchable from packs),
/// `class="cache_only"` evictions are real cache misses to come.
pub(super) async fn metrics(State(state): State<WorkspaceState>) -> Response {
    let tier = scarab_storage::tiered::counters();
    let (would_deny_log, would_deny_enforce, blob_walks) = state.blob_allow.counters();
    let body = format!(
        "# HELP scarab_workspace_warm_used_bytes Bytes on disk (allocated blocks) held by the warm content-addressed tier.
# TYPE scarab_workspace_warm_used_bytes gauge
scarab_workspace_warm_used_bytes {}
# HELP scarab_workspace_cold_fallback_total Reads served from cold because warm did not have them.
# TYPE scarab_workspace_cold_fallback_total counter
scarab_workspace_cold_fallback_total {}
# HELP scarab_workspace_warm_write_failed_total Writes that reached cold but not warm (durable; a cache miss to come).
# TYPE scarab_workspace_warm_write_failed_total counter
scarab_workspace_warm_write_failed_total {}
# HELP scarab_workspace_warm_full_total Warm writes that failed because the volume is out of space.
# TYPE scarab_workspace_warm_full_total counter
scarab_workspace_warm_full_total {}
# HELP scarab_workspace_warm_backfill_failed_total Cold reads that could not be re-seeded into warm.
# TYPE scarab_workspace_warm_backfill_failed_total counter
scarab_workspace_warm_backfill_failed_total {}
# HELP scarab_workspace_warm_volume_read_failed_total Warm-volume reads that failed with something other than \"not there\" — a bad PersistentVolume, not a cache miss.
# TYPE scarab_workspace_warm_volume_read_failed_total counter
scarab_workspace_warm_volume_read_failed_total {}
# HELP scarab_workspace_pack_copy_bad_total Pack copies found missing or corrupt by a read, which then tried another copy; the log names each pack once an hour.
# TYPE scarab_workspace_pack_copy_bad_total counter
scarab_workspace_pack_copy_bad_total {}
# HELP scarab_workspace_pack_reclaim_rows_total Stale staged pack-member rows deleted by the pack reclaimer (git-bug ad79c90).
# TYPE scarab_workspace_pack_reclaim_rows_total counter
scarab_workspace_pack_reclaim_rows_total {}
# HELP scarab_workspace_pack_reclaim_packs_total Stale staged pack rows deleted by the pack reclaimer.
# TYPE scarab_workspace_pack_reclaim_packs_total counter
scarab_workspace_pack_reclaim_packs_total {}
# HELP scarab_workspace_pack_reclaim_orphan_objects_total Rowless pack objects deleted from the bucket by the reclaim byte scan.
# TYPE scarab_workspace_pack_reclaim_orphan_objects_total counter
scarab_workspace_pack_reclaim_orphan_objects_total {}
# HELP scarab_workspace_pack_reclaim_orphan_bytes_total Bytes of rowless pack objects deleted from the bucket by the reclaim byte scan.
# TYPE scarab_workspace_pack_reclaim_orphan_bytes_total counter
scarab_workspace_pack_reclaim_orphan_bytes_total {}
# HELP scarab_workspace_pack_reclaim_pass_skipped_total Reclaim passes skipped or aborted on an error (fail-closed: nothing was deleted).
# TYPE scarab_workspace_pack_reclaim_pass_skipped_total counter
scarab_workspace_pack_reclaim_pass_skipped_total {}
# HELP scarab_workspace_warm_budget_bytes The warm space bound in force, compared with bytes on disk (SCARAB_WORKSPACE_WARM_BUDGET_BYTES, or 90% of the volume's statvfs capacity).
# TYPE scarab_workspace_warm_budget_bytes gauge
scarab_workspace_warm_budget_bytes {}
# HELP scarab_workspace_warm_inodes_free Free inodes on the warm filesystem (statvfs f_ffree) at the last sweep pass; 0 when statvfs failed.
# TYPE scarab_workspace_warm_inodes_free gauge
scarab_workspace_warm_inodes_free {}
# HELP scarab_workspace_warm_inodes_total Inodes on the warm filesystem (statvfs f_files) at the last sweep pass; 0 when the filesystem has no inode table, and then no inode floor applies.
# TYPE scarab_workspace_warm_inodes_total gauge
scarab_workspace_warm_inodes_total {}
# HELP scarab_workspace_warm_inodes_floor Free inodes the sweep keeps (SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT of the total); under it the sweep evicts.
# TYPE scarab_workspace_warm_inodes_floor gauge
scarab_workspace_warm_inodes_floor {}
# HELP scarab_workspace_warm_evicted_bytes_total Bytes on disk the warm LRU sweep evicted (git-bug cba7165).
# TYPE scarab_workspace_warm_evicted_bytes_total counter
scarab_workspace_warm_evicted_bytes_total{{class=\"durable\"}} {}
scarab_workspace_warm_evicted_bytes_total{{class=\"cache_only\"}} {}
# HELP scarab_workspace_warm_evicted_objects_total Objects the warm LRU sweep evicted.
# TYPE scarab_workspace_warm_evicted_objects_total counter
scarab_workspace_warm_evicted_objects_total{{class=\"durable\"}} {}
scarab_workspace_warm_evicted_objects_total{{class=\"cache_only\"}} {}
# HELP scarab_workspace_warm_evict_pass_skipped_total Sweep passes that degraded to pure LRU (classification failed) or could not run at all.
# TYPE scarab_workspace_warm_evict_pass_skipped_total counter
scarab_workspace_warm_evict_pass_skipped_total {}
# HELP scarab_depot_blob_authz_would_deny_total Blob reads outside the presenting token's roots closure (ticket 52ef3aa): refused with a 403 under enforce, the default; served under log. The Depot log names the run and the step of one read in 100, the first included.
# TYPE scarab_depot_blob_authz_would_deny_total counter
scarab_depot_blob_authz_would_deny_total{{mode=\"log\"}} {}
scarab_depot_blob_authz_would_deny_total{{mode=\"enforce\"}} {}
# HELP scarab_depot_blob_authz_walks_total Fallback closure walks run for blob authorization (allowlist misses; the /flat piggyback makes these rare).
# TYPE scarab_depot_blob_authz_walks_total counter
scarab_depot_blob_authz_walks_total {}
",
        state.warm_used_bytes.load(Ordering::Relaxed),
        tier.cold_fallback,
        tier.warm_write_failed,
        tier.warm_full + WARM_PUT_FULL.load(Ordering::Relaxed),
        tier.warm_backfill_failed,
        WARM_READ_FAILED.load(Ordering::Relaxed),
        PACK_COPY_BAD.load(Ordering::Relaxed),
        PACK_RECLAIM_ROWS.load(Ordering::Relaxed),
        PACK_RECLAIM_PACKS.load(Ordering::Relaxed),
        PACK_RECLAIM_ORPHAN_OBJECTS.load(Ordering::Relaxed),
        PACK_RECLAIM_ORPHAN_BYTES.load(Ordering::Relaxed),
        PACK_RECLAIM_PASS_SKIPPED.load(Ordering::Relaxed),
        WARM_BUDGET_BYTES.load(Ordering::Relaxed),
        WARM_INODES_FREE.load(Ordering::Relaxed),
        WARM_INODES_TOTAL.load(Ordering::Relaxed),
        WARM_INODES_FLOOR.load(Ordering::Relaxed),
        WARM_EVICTED_BYTES_DURABLE.load(Ordering::Relaxed),
        WARM_EVICTED_BYTES_CACHE.load(Ordering::Relaxed),
        WARM_EVICTED_OBJECTS_DURABLE.load(Ordering::Relaxed),
        WARM_EVICTED_OBJECTS_CACHE.load(Ordering::Relaxed),
        WARM_EVICT_PASS_SKIPPED.load(Ordering::Relaxed),
        would_deny_log,
        would_deny_enforce,
        blob_walks,
    );
    let mut resp = body.into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; version=0.0.4"),
    );
    resp
}

/// The space a file takes on disk: its allocated blocks (`st_blocks`, always
/// 512-byte units), not its length. The warm tier is mostly small tree
/// objects, and on ext4 each one takes a whole 4 KiB block whatever its
/// length: a production volume held 1.3M trees of ~670 B, 870 MB by length
/// and 5.3 GB on disk (git-bug 6daae1d). A bound summed over lengths never
/// sees that. Off unix there is no block count, and the length stands in.
pub(super) fn on_disk_bytes(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        blocks_or_len(meta.blocks(), meta.len())
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// `blocks * 512`, or the length when a non-empty file reports no blocks:
/// some FUSE and CSI filesystems never fill `st_blocks`, and ext4 reports 0
/// until delayed allocation runs. Counting those as 0 would blind the byte
/// bound.
pub(super) fn blocks_or_len(blocks: u64, len: u64) -> u64 {
    if blocks == 0 && len > 0 {
        len
    } else {
        blocks.saturating_mul(512)
    }
}

/// Total bytes on disk under `dir` ([`on_disk_bytes`] per file), following
/// no symlinks. Blocking; called from `spawn_blocking`.
///
/// **`DirEntry::metadata` is `lstat`, not `stat`** — unlike the free
/// `fs::metadata`, it does not traverse a link. The warm tier holds `blobs/`
/// and `trees/` (flat directories of regular files) plus the `readyz/` probe
/// key, so no symlink should appear here since the Snapshot Farms went
/// (git-bug 0ec3b39) — but the `lstat` stays, because the traversing call
/// would cost two ways the day a link does appear: a link to a directory
/// counts its subtree twice, and a link to `.` or to an ancestor makes this
/// loop without bound, wedging the task that owns the warm-size metric.
pub(super) fn dir_size(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&next) else {
            continue;
        };
        for item in read.flatten() {
            // `lstat`, per the note above. A symlink is then neither a dir nor a
            // file here, so it is skipped: its own bytes are the target path,
            // which the blob it was built from already accounts for.
            let Ok(meta) = item.metadata() else { continue };
            if meta.is_dir() {
                stack.push(item.path());
            } else if meta.is_file() {
                total = total.saturating_add(on_disk_bytes(&meta));
            }
        }
    }
    total
}
