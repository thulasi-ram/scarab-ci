//! The warm space bound (git-bug cba7165): the LRU sweep that keeps the warm
//! tier under its budget, and the farm residue reaped at boot.

use std::collections::HashSet;
use std::sync::atomic::Ordering;

use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::have::durable_present_of;
use crate::depot::workspaced::health::dir_size;
use crate::depot::workspaced::{
    HAVE_MAX_HASHES, WARM_EVICTED_BYTES_CACHE, WARM_EVICTED_BYTES_DURABLE,
    WARM_EVICTED_OBJECTS_CACHE, WARM_EVICTED_OBJECTS_DURABLE, WARM_EVICT_PASS_SKIPPED,
};

// ---------------------------------------------------------------------------
// The warm space bound (git-bug cba7165; ADR-0066 §4 in its post-0067 form)
// ---------------------------------------------------------------------------

/// One evictable warm object, as the sweep's walk saw it.
struct WarmObject {
    kind: PackMemberKind,
    hex: String,
    path: std::path::PathBuf,
    mtime: std::time::SystemTime,
}

/// Is `name` a warm CAS object's filename — 64 lowercase hex, exactly?
///
/// The sweep unlinks NOTHING else (cba7165 A3): the local backend's staging
/// temp names are `<dest>#<n>` (excluded by charset and length), the `readyz/`
/// probe lives outside `blobs/`/`trees/` entirely, and any stray garbage is
/// left for an operator rather than guessed at.
fn is_warm_object_name(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// One walk, two answers (blocking; called from `spawn_blocking`): the total
/// bytes under the warm root — the gauge, same semantics as [`dir_size`],
/// symlink note included — and every eviction candidate: 64-hex regular files
/// **directly** under `blobs/` and `trees/`, with the `(len, mtime)` the
/// eviction ordering needs.
fn warm_scan(dir: &std::path::Path) -> (u64, Vec<WarmObject>) {
    let blobs = dir.join("blobs");
    let trees = dir.join("trees");
    let mut total = 0u64;
    let mut objects = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        // Only DIRECT children of the two content dirs are candidates; a
        // subdirectory planted inside them is walked for the gauge and never
        // eligible.
        let kind = if next == blobs {
            Some(PackMemberKind::Blob)
        } else if next == trees {
            Some(PackMemberKind::Tree)
        } else {
            None
        };
        let Ok(read) = std::fs::read_dir(&next) else {
            continue;
        };
        for item in read.flatten() {
            // `lstat`, exactly as in `dir_size` — never traverse a link.
            let Ok(meta) = item.metadata() else { continue };
            if meta.is_dir() {
                stack.push(item.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
                if let (Some(kind), Some(name)) = (kind, item.file_name().to_str()) {
                    if is_warm_object_name(name) {
                        if let Ok(mtime) = meta.modified() {
                            objects.push(WarmObject {
                                kind,
                                hex: name.to_string(),
                                path: item.path(),
                                // len deliberately NOT carried: the unlink
                                // phase re-lstats (A2) and subtracts the
                                // fresh answer.
                                mtime,
                            });
                        }
                    }
                }
            }
        }
    }
    (total, objects)
}

/// The filesystem capacity under `path`, via `statvfs` — the source of the
/// budget's 90% default. On the chart's dedicated PVC this IS the operator's
/// `persistence.size`, with no Helm quantity math to get wrong.
#[cfg(unix)]
fn fs_capacity_bytes(path: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut vfs) } != 0 {
        return None;
    }
    // `as u64`: the libc field types differ per platform (c_ulong on Linux,
    // c_uint blocks on darwin) and every one of them widens losslessly.
    #[allow(clippy::unnecessary_cast)]
    Some((vfs.f_frsize as u64).saturating_mul(vfs.f_blocks as u64))
}

#[cfg(not(unix))]
fn fs_capacity_bytes(_path: &std::path::Path) -> Option<u64> {
    None
}

/// The warm budget in force: the explicit override, or 90% of the warm
/// mount's capacity (cba7165 OQ1 — an implicit bound protects availability
/// out of the box; refusing to boot would break every existing deploy on
/// upgrade, and the only implicit "loss" is cache warmth, which
/// miss-never-wrong licenses).
///
/// The default is only meaningful on a volume DEDICATED to the warm tier: 90%
/// of a shared dev disk bounds nothing anyone meant, which is why
/// `deploy/kind/values.yaml` sets an explicit `workspace.warmBudgetBytes`.
pub(super) fn resolve_warm_budget(warm_dir: &std::path::Path, explicit: Option<u64>) -> u64 {
    if let Some(bytes) = explicit {
        return bytes;
    }
    match fs_capacity_bytes(warm_dir) {
        Some(capacity) => capacity / 10 * 9,
        None => {
            tracing::warn!(
                warm_dir = %warm_dir.display(),
                "warm budget: statvfs failed and SCARAB_WORKSPACE_WARM_BUDGET_BYTES is unset — \
                 the warm tier runs UNBOUNDED (gauge-only, the pre-cba7165 behaviour)"
            );
            u64::MAX
        }
    }
}

/// The unlink-time re-check (cba7165 A2): re-`lstat` the PATH immediately
/// before its unlink and answer the victim's byte length — or `None` to spare
/// it. Spared: vanished since the scan (another unlink, or the file was never
/// there), no longer a regular file, or **re-warmed** — a touch-on-read or a
/// backfill moved the mtime back inside `min_age`, which means someone is
/// using the bytes the scan thought were cold. Warm PUTs are
/// stage-then-rename, so the path re-check is airtight; the residual
/// microsecond window can only lose a recoverable warm copy.
///
/// A named fn so the LOGIC is unit-pinned even though the walk→unlink
/// interleaving itself is not constructed in tests.
pub(super) fn relstat_victim(path: &std::path::Path, min_age: std::time::Duration) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta.modified().ok()?;
    match std::time::SystemTime::now().duration_since(mtime) {
        Ok(age) if age >= min_age => Some(meta.len()),
        _ => None,
    }
}

/// One pass of the warm sweep: gauge the volume and, over the budget, evict
/// down to the low-water mark (80% of budget — evict-ahead, so the write hot
/// path never pays for space). Returns the used-bytes answer for the gauge;
/// `None` only when the pass could not even measure.
///
/// **Why evicting is safe (the keystone):** durable bytes are recoverable
/// from the moment their drain COMMITS — the writer-buffer window before the
/// commit is backstopped by the record gate's 422 — and staged-sealed packs
/// serve reads even uncommitted; every content route falls through a warm
/// miss to a ranged pack read (which re-backfills warm) and then to the loose
/// cold object. A warm evict can therefore never lose the only copy of
/// durable content. Cache-only content IS lost — by contract: it deduplicates
/// on `missing_warm` precisely so an evicted copy becomes an honest miss.
///
/// Within candidates the order is class A — committed-durable-backed — oldest
/// first (free to evict, re-fetchable), then class B — everything else,
/// cache-only and not-yet-committed alike — oldest first (the Cache's tenancy
/// is protected by ordering, not exemption). Nothing younger than `min_age`
/// ([`WARM_EVICT_MIN_AGE_SECS`] in production) is ever touched, and each
/// victim is re-`lstat`ed immediately before its unlink (cba7165 A2: warm
/// PUTs are stage-then-rename, so the path re-check is airtight; the residual
/// microsecond window can only lose a recoverable warm copy).
///
/// Public for the acceptance tests (`crates/scarab-workspace-client/tests/`),
/// which construct evict-vs-read races by running exactly the pass the sweep
/// loop runs — same discipline as [`router`] itself.
pub async fn warm_evict_once(
    warm_dir: &std::path::Path,
    db: &sqlx::PgPool,
    budget_bytes: u64,
    min_age: std::time::Duration,
) -> Option<u64> {
    // Under-budget fast path: the gauge needs only bytes, so the common pass
    // is the cheap count-and-sum walk ([`dir_size`]) — no per-file
    // allocation. At millions of warm objects, collecting a candidate struct
    // (PathBuf + hex + mtime) per file per minute would be hundreds of MB of
    // RSS churn spent proving there is nothing to do.
    let dir = warm_dir.to_path_buf();
    let Ok(total) = tokio::task::spawn_blocking(move || dir_size(&dir)).await else {
        WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    if total <= budget_bytes {
        return Some(total);
    }

    // Over the high-water mark — the rare case: pay a second walk that also
    // collects the candidates. Its total supersedes the first (more current).
    let dir = warm_dir.to_path_buf();
    let Ok((total, objects)) = tokio::task::spawn_blocking(move || warm_scan(&dir)).await else {
        WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    if total <= budget_bytes {
        return Some(total);
    }
    let low_water = budget_bytes - budget_bytes / 5;

    // The min-age floor: everything younger is invisible to this pass.
    let now = std::time::SystemTime::now();
    let candidates: Vec<WarmObject> = objects
        .into_iter()
        .filter(|o| {
            now.duration_since(o.mtime)
                .map(|age| age >= min_age)
                .unwrap_or(false)
        })
        .collect();

    // Class query: which candidates the committed pack index backs — the
    // reusable `/have` shape ([`durable_present_of`]) with no caller fence,
    // so staged-but-uncommitted rows do NOT count (their fence may still
    // need the warm copy for its retry window; they age into class A when
    // the record commits).
    let mut durable: HashSet<(&'static str, String)> = HashSet::new();
    let mut degraded = false;
    'classify: for kind in [PackMemberKind::Blob, PackMemberKind::Tree] {
        let hexes: Vec<&str> = candidates
            .iter()
            .filter(|o| o.kind == kind)
            .map(|o| o.hex.as_str())
            .collect();
        for chunk in hexes.chunks(HAVE_MAX_HASHES) {
            match durable_present_of(db, kind, chunk.iter().copied(), None).await {
                Ok(set) => durable.extend(set.into_iter().map(|hex| (kind.as_str(), hex))),
                Err(e) => {
                    // Degrade to pure LRU over the floored set — never to
                    // skip. Classification only ORDERS (A before B); safety
                    // is the floor + the fall-through reads + the keystone
                    // above, so a wrong class costs a cache miss or a 422
                    // re-upload, never durable loss. Degrading to skip would
                    // be strictly worse: the volume fills and every PUT
                    // ENOSPCs.
                    tracing::warn!(
                        error = ?e,
                        "warm evict: pack-index classification failed — degrading this pass \
                         to pure LRU (oldest first, floor still enforced)"
                    );
                    WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                    degraded = true;
                    break 'classify;
                }
            }
        }
    }

    let mut victims: Vec<(bool, WarmObject)> = candidates
        .into_iter()
        .map(|o| {
            let is_durable = !degraded && durable.contains(&(o.kind.as_str(), o.hex.clone()));
            (is_durable, o)
        })
        .collect();
    // Class A first, oldest first within a class. Degraded: every candidate
    // classed `false`, so this IS the pure-LRU order.
    victims.sort_by_key(|(is_durable, o)| (!*is_durable, o.mtime));

    let unlink = tokio::task::spawn_blocking(move || {
        let mut used = total;
        for (is_durable, o) in victims {
            if used <= low_water {
                break;
            }
            // A2: re-lstat the PATH immediately before the unlink — skip
            // whatever vanished, changed shape, or was re-warmed since the
            // scan ([`relstat_victim`]).
            let Some(len) = relstat_victim(&o.path, min_age) else {
                continue;
            };
            if std::fs::remove_file(&o.path).is_ok() {
                used = used.saturating_sub(len);
                let (bytes, count) = if is_durable {
                    (&WARM_EVICTED_BYTES_DURABLE, &WARM_EVICTED_OBJECTS_DURABLE)
                } else {
                    (&WARM_EVICTED_BYTES_CACHE, &WARM_EVICTED_OBJECTS_CACHE)
                };
                bytes.fetch_add(len, Ordering::Relaxed);
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        used
    });
    match unlink.await {
        Ok(used) => {
            tracing::info!(
                over_budget_bytes = total.saturating_sub(budget_bytes),
                freed_bytes = total.saturating_sub(used),
                used_bytes = used,
                budget_bytes,
                degraded,
                "warm evict: pass complete"
            );
            Some(used)
        }
        Err(_) => {
            WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

/// One-shot boot reap of `<warm_dir>/farms` (cba7165 A4): the Snapshot Farm
/// root of the deleted ADR-0062 machinery (git-bug 0ec3b39). Nothing writes
/// it any more, so on an upgraded volume it is pure dead weight the sweep
/// must not have to walk around forever. `lstat` first — a missing entry is
/// silence, a symlink is warn-and-skip (never traversed, never followed).
pub(super) fn reap_farm_residue(warm_dir: &std::path::Path) {
    let farms = warm_dir.join("farms");
    let meta = match std::fs::symlink_metadata(&farms) {
        Ok(meta) => meta,
        Err(_) => return,
    };
    if meta.file_type().is_symlink() {
        tracing::warn!(
            path = %farms.display(),
            "warm boot reap: `farms` is a SYMLINK — refusing to traverse or remove it"
        );
        return;
    }
    let reclaimed = if meta.is_dir() {
        dir_size(&farms)
    } else {
        meta.len()
    };
    let removed = if meta.is_dir() {
        std::fs::remove_dir_all(&farms)
    } else {
        std::fs::remove_file(&farms)
    };
    match removed {
        Ok(()) => tracing::info!(
            reclaimed_bytes = reclaimed,
            "warm boot reap: removed the dead Snapshot Farm root (git-bug 0ec3b39)"
        ),
        Err(e) => tracing::warn!(
            error = %e,
            "warm boot reap: could not remove <warm_dir>/farms — left in place \
             (it still counts toward the size gauge)"
        ),
    }
}
