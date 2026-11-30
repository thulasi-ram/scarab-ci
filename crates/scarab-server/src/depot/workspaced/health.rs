//! Health and metrics: `/healthz`, `/readyz` and `/metrics`.

use std::sync::atomic::Ordering;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use scarab_storage::{ObjectStore, StorageError};

use crate::depot::workspaced::{
    WorkspaceState, PACK_RECLAIM_ORPHAN_BYTES, PACK_RECLAIM_ORPHAN_OBJECTS, PACK_RECLAIM_PACKS,
    PACK_RECLAIM_PASS_SKIPPED, PACK_RECLAIM_ROWS, WARM_BUDGET_BYTES, WARM_EVICTED_BYTES_CACHE,
    WARM_EVICTED_BYTES_DURABLE, WARM_EVICTED_OBJECTS_CACHE, WARM_EVICTED_OBJECTS_DURABLE,
    WARM_EVICT_PASS_SKIPPED, WARM_READ_FAILED,
};

// ---------------------------------------------------------------------------
// Health / metrics
// ---------------------------------------------------------------------------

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
pub(super) async fn readyz(State(state): State<WorkspaceState>) -> Response {
    if let Err(e) = state.warm.put("readyz/probe", b"ready".to_vec()).await {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("warm tier not writable: {e}"),
        )
            .into_response();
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
/// `scarab_workspace_warm_budget_bytes` is the pressure signal: the sweep
/// (git-bug cba7165) holds used under budget by evicting to the low-water
/// mark, and the evicted counters say what the bound is costing —
/// `class="durable"` evictions are free (re-fetchable from packs),
/// `class="cache_only"` evictions are real cache misses to come.
pub(super) async fn metrics(State(state): State<WorkspaceState>) -> Response {
    use scarab_storage::tiered;
    let (would_deny_log, would_deny_enforce, blob_walks) = state.blob_allow.counters();
    let body = format!(
        "# HELP scarab_workspace_warm_used_bytes Bytes held by the warm content-addressed tier.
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
# HELP scarab_workspace_warm_budget_bytes The warm space bound in force (SCARAB_WORKSPACE_WARM_BUDGET_BYTES, or 90% of the volume's statvfs capacity).
# TYPE scarab_workspace_warm_budget_bytes gauge
scarab_workspace_warm_budget_bytes {}
# HELP scarab_workspace_warm_evicted_bytes_total Bytes the warm LRU sweep evicted (git-bug cba7165).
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
# HELP scarab_depot_blob_authz_would_deny_total Blob reads outside the presenting token's roots closure (ticket 52ef3aa): refused under enforce, observed under log. Flip log->enforce after this stays zero over a representative window.
# TYPE scarab_depot_blob_authz_would_deny_total counter
scarab_depot_blob_authz_would_deny_total{{mode=\"log\"}} {}
scarab_depot_blob_authz_would_deny_total{{mode=\"enforce\"}} {}
# HELP scarab_depot_blob_authz_walks_total Fallback closure walks run for blob authorization (allowlist misses; the /flat piggyback makes these rare).
# TYPE scarab_depot_blob_authz_walks_total counter
scarab_depot_blob_authz_walks_total {}
",
        state.warm_used_bytes.load(Ordering::Relaxed),
        tiered::cold_fallback_total(),
        tiered::warm_write_failed_total(),
        tiered::warm_full_total(),
        tiered::warm_backfill_failed_total(),
        WARM_READ_FAILED.load(Ordering::Relaxed),
        PACK_RECLAIM_ROWS.load(Ordering::Relaxed),
        PACK_RECLAIM_PACKS.load(Ordering::Relaxed),
        PACK_RECLAIM_ORPHAN_OBJECTS.load(Ordering::Relaxed),
        PACK_RECLAIM_ORPHAN_BYTES.load(Ordering::Relaxed),
        PACK_RECLAIM_PASS_SKIPPED.load(Ordering::Relaxed),
        WARM_BUDGET_BYTES.load(Ordering::Relaxed),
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

/// Total bytes under `dir`, following no symlinks. Blocking; called from
/// `spawn_blocking`.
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
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}
