//! The warm space bound (git-bug cba7165): the LRU sweep that keeps the warm
//! tier under its budget, and the farm residue reaped at boot.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};

use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::have::{durable_present_of, DurableFor};
use crate::depot::workspaced::health::{dir_size, on_disk_bytes};
use crate::depot::workspaced::{
    rate_limited, WsError, HAVE_MAX_HASHES, WARM_EVICTED_BYTES_CACHE, WARM_EVICTED_BYTES_DURABLE,
    WARM_EVICTED_OBJECTS_CACHE, WARM_EVICTED_OBJECTS_DURABLE, WARM_EVICT_PASS_SKIPPED,
    WARM_INODES_FLOOR, WARM_INODES_FREE, WARM_INODES_TOTAL, WARM_PUT_FULL,
};

// ---------------------------------------------------------------------------
// The warm space bound (git-bug cba7165; ADR-0066 §4 in its post-0067 form)
// ---------------------------------------------------------------------------

/// One evictable warm object, as the sweep's walk saw it. No heap fields:
/// a pass over a volume of 1.3M objects holds one of these per object, and
/// the path is rebuilt from the kind and the hex at unlink time.
struct WarmObject {
    kind: PackMemberKind,
    /// The filename: 64 lowercase hex ([`is_warm_object_name`]).
    hex: [u8; 64],
    mtime: std::time::SystemTime,
}

impl WarmObject {
    fn hex(&self) -> &str {
        // Checked at construction: only ASCII hex reaches here.
        std::str::from_utf8(&self.hex).unwrap_or_default()
    }

    fn path(&self, warm_dir: &std::path::Path) -> std::path::PathBuf {
        let prefix = match self.kind {
            PackMemberKind::Blob => "blobs",
            PackMemberKind::Tree => "trees",
        };
        warm_dir.join(prefix).join(self.hex())
    }
}

/// Which warm objects the committed pack index backs: the sweep's class
/// question, one chunk at a time. Production asks Postgres
/// ([`durable_present_of`] for [`DurableFor::Anyone`]); tests count the questions.
pub(super) trait DurableIndex {
    async fn durable_of(
        &self,
        kind: PackMemberKind,
        hexes: &[&str],
    ) -> Result<HashSet<String>, WsError>;
}

impl DurableIndex for sqlx::PgPool {
    async fn durable_of(
        &self,
        kind: PackMemberKind,
        hexes: &[&str],
    ) -> Result<HashSet<String>, WsError> {
        durable_present_of(self, kind, hexes.iter().copied(), DurableFor::Anyone).await
    }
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
/// bytes on disk under the warm root — the gauge, same semantics as
/// [`dir_size`], symlink note included — and every eviction candidate: 64-hex
/// regular files **directly** under `blobs/` and `trees/`, with the mtime the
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
                total = total.saturating_add(on_disk_bytes(&meta));
                if let (Some(kind), Some(name)) = (kind, item.file_name().to_str()) {
                    if is_warm_object_name(name) {
                        if let (Ok(mtime), Ok(hex)) =
                            (meta.modified(), <[u8; 64]>::try_from(name.as_bytes()))
                        {
                            objects.push(WarmObject {
                                kind,
                                hex,
                                // size deliberately NOT carried: the
                                // unlink phase re-lstats (A2) and subtracts
                                // the fresh answer.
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

/// What `statvfs` says about the filesystem under the warm root: its
/// capacity in bytes and its inode counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WarmFs {
    capacity_bytes: u64,
    inodes: WarmInodes,
}

/// The warm filesystem's inodes, as `statvfs` reports them (`f_ffree`,
/// `f_files`). `total == 0` is a filesystem with no fixed inode table (some
/// FUSE mounts, btrfs): it has no inode limit to keep, see
/// [`inode_eviction_need`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WarmInodes {
    pub(super) free: u64,
    pub(super) total: u64,
}

/// `statvfs` on the warm root. The capacity is the source of the budget's
/// 90% default: on the chart's dedicated PVC it is the operator's
/// `persistence.size`, with no Helm quantity math to get wrong.
#[cfg(unix)]
fn warm_statvfs(path: &std::path::Path) -> Option<WarmFs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut vfs) } != 0 {
        return None;
    }
    // `as u64`: the libc field types differ per platform (c_ulong on Linux,
    // c_uint blocks on darwin) and every one of them widens losslessly.
    #[allow(clippy::unnecessary_cast)]
    Some(WarmFs {
        capacity_bytes: (vfs.f_frsize as u64).saturating_mul(vfs.f_blocks as u64),
        inodes: WarmInodes {
            free: vfs.f_ffree as u64,
            total: vfs.f_files as u64,
        },
    })
}

#[cfg(not(unix))]
fn warm_statvfs(_path: &std::path::Path) -> Option<WarmFs> {
    None
}

/// How many warm objects the sweep must unlink for the inode floor — 0 when
/// free inodes are at or above `min_free_percent` of the total.
///
/// Once under the floor it asks for more than the floor, with the byte
/// budget's evict-ahead rule: the bound is "used inodes at most
/// `total - floor`", and a pass over it evicts to 80% of that bound. With the
/// 10% default that is 28% free after the pass, so the write path does not
/// meet the floor again a minute later.
///
/// Each unlinked object frees one inode (warm objects have one link each:
/// PUTs are stage-then-rename). A filesystem that reports `total == 0` has no
/// inode limit, and `min_free_percent == 0` turns the floor off: both answer
/// 0, never "evict everything".
pub(super) fn inode_eviction_need(inodes: WarmInodes, min_free_percent: u8) -> u64 {
    let floor = inode_floor(inodes, min_free_percent);
    if floor == 0 || inodes.free >= floor {
        return 0;
    }
    let bound = inodes.total - floor;
    let low_water_used = bound - bound / 5;
    let target_free = inodes.total - low_water_used;
    target_free.saturating_sub(inodes.free)
}

/// The floor as an inode count: `min_free_percent` of `total` (0 when either
/// is 0). Also the `scarab_workspace_warm_inodes_floor` gauge.
fn inode_floor(inodes: WarmInodes, min_free_percent: u8) -> u64 {
    (u128::from(inodes.total) * u128::from(min_free_percent.min(100)) / 100) as u64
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
    match warm_statvfs(warm_dir).map(|fs| fs.capacity_bytes) {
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

/// The warm tier's two bounds as the operator set them: the byte budget
/// (`None` = 90% of the volume, [`resolve_warm_budget`]) and the share of
/// inodes the sweep keeps free (0 = no inode floor).
#[derive(Debug, Clone, Copy)]
pub(super) struct WarmLimits {
    pub(super) budget_bytes: Option<u64>,
    pub(super) min_free_inodes_percent: u8,
}

/// The unlink-time re-check (cba7165 A2): re-`lstat` the PATH immediately
/// before its unlink and answer the victim's bytes on disk
/// ([`on_disk_bytes`]) — or `None` to spare it. Spared: vanished since the scan (another unlink, or the file was never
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
        Ok(age) if age >= min_age => Some(on_disk_bytes(&meta)),
        _ => None,
    }
}

/// One pass of the warm sweep: gauge the volume and, over either bound, evict
/// down to its low-water mark — evict-ahead, so the write hot path never pays
/// for space. Two bounds, each with its own trigger:
///
/// - **bytes on disk** over `budget_bytes`: evict to 80% of the budget;
/// - **free inodes** under `min_free_inodes_percent` of the filesystem's
///   inodes: evict the object count [`inode_eviction_need`] asks for. A
///   volume of small tree objects runs out of inodes long before bytes
///   (git-bug 6daae1d: every inode used at 12 GB of an 18 GB budget).
///
/// The pass stops once both are met. Returns the used-bytes answer for the
/// gauge; `None` only when the pass could not even measure. Also refreshes
/// the inode gauges.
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
    min_free_inodes_percent: u8,
    min_age: std::time::Duration,
    in_flight: impl std::future::Future<Output = HashSet<String>>,
) -> Option<u64> {
    let inodes = warm_statvfs(warm_dir).map(|fs| fs.inodes);
    let inode_need = inodes
        .map(|i| inode_eviction_need(i, min_free_inodes_percent))
        .unwrap_or(0);
    // A warm write refused for space since the last pass (a PUT's 507 or a
    // `/readyz` probe) is pressure too, whatever the floor says.
    let refused = WARM_PUT_FULL.load(Ordering::Relaxed);
    let refused_since = WARM_PUT_FULL_SEEN.swap(refused, Ordering::Relaxed) != refused;
    let goal = EvictGoal {
        budget_bytes,
        inode_need,
        refused: refused_since,
    };
    let used = evict_pass(warm_dir, db, goal, min_age, HAVE_MAX_HASHES, in_flight).await;
    // Re-read after the pass so the gauges show what the eviction freed.
    let inodes = warm_statvfs(warm_dir).map(|fs| fs.inodes).or(inodes);
    let inodes = inodes.unwrap_or(WarmInodes { free: 0, total: 0 });
    WARM_INODES_FREE.store(inodes.free, Ordering::Relaxed);
    WARM_INODES_TOTAL.store(inodes.total, Ordering::Relaxed);
    WARM_INODES_FLOOR.store(
        inode_floor(inodes, min_free_inodes_percent),
        Ordering::Relaxed,
    );
    used
}

/// [`WARM_PUT_FULL`] as the last pass read it.
static WARM_PUT_FULL_SEEN: AtomicU64 = AtomicU64::new(0);

/// What one pass must reach: bytes on disk at most `budget_bytes` (over it,
/// the pass goes on to 80% of it), and `inode_need` objects unlinked for the
/// inode floor ([`inode_eviction_need`]; 0 = no inode pressure).
///
/// `refused`: a warm write was refused for space since the last pass. With
/// a positive inode need, that puts the pass **under pressure**:
/// committed-durable objects may then go regardless of the age floor. With
/// no bound asking for anything, it makes the pass evict a share of the warm
/// tier on its own (see [`evict_pass`]).
#[derive(Debug, Clone, Copy)]
pub(super) struct EvictGoal {
    pub(super) budget_bytes: u64,
    pub(super) inode_need: u64,
    pub(super) refused: bool,
}

/// Where an unlink phase stands against its goal: bytes still used, objects
/// unlinked so far, and the targets.
#[derive(Debug, Clone, Copy)]
struct Progress {
    used: u64,
    unlinked: u64,
    byte_goal: u64,
    inode_need: u64,
}

impl Progress {
    fn met(&self) -> bool {
        self.used <= self.byte_goal && self.unlinked >= self.inode_need
    }
}

/// How long one chunk's class question may take before the pass stops
/// asking and evicts oldest first, as on a classification error. A hung
/// query must not hold a full volume full.
const CLASSIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// When the inode need was last reported as more than the warm tier holds
/// (unix seconds), for a once-an-hour warning.
static INODE_SHORTFALL_WARNED: AtomicU64 = AtomicU64::new(0);

/// [`warm_evict_once`] with the inode answer already turned into a count,
/// the class question behind a trait and its chunk size a parameter, so a
/// test can put a pass under inode pressure without filling a filesystem's
/// inode table, and count the class questions a pass asks. `in_flight`
/// answers the bare hex of every object a recently active pack session
/// holds: a drain still in progress needs those, so no pass unlinks them.
/// It is awaited only when the pass goes over a bound.
///
/// **Streaming** (git-bug 6daae1d): candidates are classified in chunks of
/// `chunk`, oldest first, and each chunk's class A objects are unlinked as
/// soon as its answer returns. The pass stops when the goal is met, so a
/// volume under pressure starts freeing space after one query, not after a
/// query per 10,000 candidates (the reported volume: 132 queries, 30-40
/// minutes at 100% inodes before the first unlink). The order is the one a
/// classify-everything pass would use: every chunk is younger than the one
/// before it, so class A still goes oldest first, and class B (held back
/// until every chunk is classified) still goes only when class A could not
/// meet the goal. A chunk whose question fails or takes longer than
/// [`CLASSIFY_TIMEOUT`] ends classification: the rest goes oldest first.
///
/// **Under pressure** (a positive inode need, or [`EvictGoal::refused`])
/// class A ignores the age floor. Class A is what the pack index holds in a COMMITTED pack: the
/// drain record's transaction marks a pack committed only after its
/// multipart upload completed and its commit pack landed (bytes before
/// pointers, ADR-0067 part 10), and every content route falls through a warm
/// miss to a ranged read of that pack. For class A the floor protects only
/// warmth. A burst of more than a volume's inodes of objects within the hour
/// would otherwise leave nothing evictable and every write refused. Class B
/// (cache-only, and staged but not committed) keeps the floor, so a burst of
/// never-committed objects can still fill a volume that is too small.
///
/// **An inode need the warm tier cannot repay** (more than the objects it
/// holds) means something else on the filesystem uses the inodes: a shared
/// disk. Evicting the whole cache every pass would not meet the floor, so
/// the inode bound is dropped for the pass and a warning names the cause.
///
/// **A refused write with no bound asking** (a shared disk whose bound was
/// dropped, `f_files == 0`, a quota smaller than the volume, a budget above
/// the real capacity): the pass evicts a fifth of the objects the warm tier
/// holds, the same share the byte bound's evict-ahead frees. Each pass that
/// follows a new refusal frees another fifth, so the Depot keeps making room
/// while writes fail and stops once they succeed.
pub(super) async fn evict_pass(
    warm_dir: &std::path::Path,
    index: &impl DurableIndex,
    goal: EvictGoal,
    min_age: std::time::Duration,
    chunk: usize,
    in_flight: impl std::future::Future<Output = HashSet<String>>,
) -> Option<u64> {
    let EvictGoal {
        budget_bytes,
        mut inode_need,
        refused,
    } = goal;
    // Under-bound fast path: the gauge needs only bytes, so the common pass
    // is the cheap count-and-sum walk ([`dir_size`]) — no per-file
    // allocation. At millions of warm objects, collecting a candidate struct
    // per file per minute would be RSS churn spent proving there is nothing
    // to do.
    let dir = warm_dir.to_path_buf();
    let Ok(total) = tokio::task::spawn_blocking(move || dir_size(&dir)).await else {
        WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    if total <= budget_bytes && inode_need == 0 && !refused {
        return Some(total);
    }

    // Over a bound — the rare case: pay a second walk that also collects the
    // candidates. Its total supersedes the first (more current).
    let dir = warm_dir.to_path_buf();
    let Ok((total, objects)) = tokio::task::spawn_blocking(move || warm_scan(&dir)).await else {
        WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    };
    let held = objects.len() as u64;
    if inode_need > held {
        if rate_limited(&INODE_SHORTFALL_WARNED, 3600) {
            tracing::warn!(
                warm_dir = %warm_dir.display(),
                inode_need,
                warm_objects = held,
                "warm evict: the warm tier's filesystem is short of inodes that the warm \
                 tier does not hold; the inode floor needs a dedicated volume. Ignoring \
                 the floor (set workspace.warmMinFreeInodesPercent to 0 on a shared disk)"
            );
        }
        inode_need = 0;
    }
    let mut progress = Progress {
        used: total,
        unlinked: 0,
        // Under the byte budget, bytes ask for nothing: the goal is met.
        byte_goal: if total > budget_bytes {
            budget_bytes - budget_bytes / 5
        } else {
            total
        },
        inode_need,
    };
    let under_pressure = inode_need > 0 || refused;
    if progress.met() && refused {
        // Writes are refused and no bound asks for anything: free a fifth.
        progress.inode_need = (held / 5).max(1);
    }
    if progress.met() {
        return Some(total);
    }
    let in_flight = in_flight.await;

    // The min-age floor: everything younger is invisible to this pass,
    // except class A under pressure. Objects of a drain still in progress
    // are never candidates. Oldest first, the order every phase unlinks in.
    let now = std::time::SystemTime::now();
    let old_enough = |o: &WarmObject| {
        now.duration_since(o.mtime)
            .map(|age| age >= min_age)
            .unwrap_or(false)
    };
    let mut candidates: Vec<WarmObject> = objects
        .into_iter()
        .filter(|o| (under_pressure || old_enough(o)) && !in_flight.contains(o.hex()))
        .collect();
    candidates.sort_by_key(|o| o.mtime);
    // The re-check at unlink time spares a re-warmed object only where the
    // floor applies.
    let class_a_floor = if under_pressure {
        std::time::Duration::ZERO
    } else {
        min_age
    };

    // Class A — committed-durable-backed — chunk by chunk. The class query
    // is the reusable `/have` shape ([`durable_present_of`]) with no caller
    // fence, so staged-but-uncommitted rows do NOT count (their fence may
    // still need the warm copy for its retry window; they age into class A
    // when the record commits). Class B — everything else — is held back,
    // and only past the floor.
    let mut held_back: Vec<WarmObject> = Vec::new();
    let mut degraded = false;
    let mut queries = 0u64;
    let mut rest = candidates.into_iter();
    while !progress.met() {
        let batch: Vec<WarmObject> = rest.by_ref().take(chunk.max(1)).collect();
        if batch.is_empty() {
            break;
        }
        let answer = tokio::time::timeout(CLASSIFY_TIMEOUT, classify(index, &batch, &mut queries))
            .await
            .unwrap_or_else(|_| {
                Err(WsError::Backend(format!(
                    "no answer within {}s",
                    CLASSIFY_TIMEOUT.as_secs()
                )))
            });
        let durable = match answer {
            Ok(durable) => durable,
            Err(e) => {
                // Degrade to pure LRU over the floored set — never to skip.
                // Classification only ORDERS (A before B); safety is the
                // floor + the fall-through reads + the keystone above, so a
                // wrong class costs a cache miss or a 422 re-upload, never
                // durable loss. Degrading to skip would be strictly worse:
                // the volume fills and every PUT ENOSPCs. Without a class
                // the floor applies to everything. The held-back list stays
                // oldest first: every held-back object is older than this
                // batch.
                tracing::warn!(
                    error = ?e,
                    "warm evict: pack-index classification failed — degrading the rest \
                     of this pass to pure LRU (oldest first, floor still enforced)"
                );
                WARM_EVICT_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                degraded = true;
                held_back.extend(batch.into_iter().filter(|o| old_enough(o)));
                held_back.extend(rest.by_ref().filter(|o| old_enough(o)));
                break;
            }
        };
        let (class_a, class_b): (Vec<WarmObject>, Vec<WarmObject>) = batch
            .into_iter()
            .partition(|o| durable.contains(&(o.kind.as_str(), o.hex().to_string())));
        held_back.extend(class_b.into_iter().filter(|o| old_enough(o)));
        progress = unlink_oldest_first(warm_dir, class_a, true, progress, class_a_floor).await?;
    }
    // Class B, oldest first — only for what class A could not cover.
    if !progress.met() {
        progress = unlink_oldest_first(warm_dir, held_back, false, progress, min_age).await?;
    }

    tracing::info!(
        over_budget_bytes = total.saturating_sub(budget_bytes),
        freed_bytes = total.saturating_sub(progress.used),
        used_bytes = progress.used,
        budget_bytes,
        inode_need,
        under_pressure,
        unlinked_objects = progress.unlinked,
        class_queries = queries,
        degraded,
        "warm evict: pass complete"
    );
    Some(progress.used)
}

/// The class question for one chunk: which of `batch` the committed pack
/// index backs, as `(kind, hex)`. One query per kind present in the chunk.
async fn classify(
    index: &impl DurableIndex,
    batch: &[WarmObject],
    queries: &mut u64,
) -> Result<HashSet<(&'static str, String)>, WsError> {
    let mut durable = HashSet::new();
    for kind in [PackMemberKind::Blob, PackMemberKind::Tree] {
        let hexes: Vec<&str> = batch
            .iter()
            .filter(|o| o.kind == kind)
            .map(WarmObject::hex)
            .collect();
        if hexes.is_empty() {
            continue;
        }
        *queries += 1;
        let set = index.durable_of(kind, &hexes).await?;
        durable.extend(set.into_iter().map(|hex| (kind.as_str(), hex)));
    }
    Ok(durable)
}

/// Unlink `victims` in order until `progress` meets its goal (blocking work,
/// run on `spawn_blocking`). `None` only when the blocking task itself died.
async fn unlink_oldest_first(
    warm_dir: &std::path::Path,
    victims: Vec<WarmObject>,
    is_durable: bool,
    mut progress: Progress,
    min_age: std::time::Duration,
) -> Option<Progress> {
    let dir = warm_dir.to_path_buf();
    let unlink = tokio::task::spawn_blocking(move || {
        for o in victims {
            if progress.met() {
                break;
            }
            let path = o.path(&dir);
            // A2: re-lstat the PATH immediately before the unlink — skip
            // whatever vanished, changed shape, or was re-warmed since the
            // scan ([`relstat_victim`]).
            let Some(size) = relstat_victim(&path, min_age) else {
                continue;
            };
            if std::fs::remove_file(&path).is_ok() {
                progress.used = progress.used.saturating_sub(size);
                progress.unlinked += 1;
                let (bytes, count) = if is_durable {
                    (&WARM_EVICTED_BYTES_DURABLE, &WARM_EVICTED_OBJECTS_DURABLE)
                } else {
                    (&WARM_EVICTED_BYTES_CACHE, &WARM_EVICTED_OBJECTS_CACHE)
                };
                bytes.fetch_add(size, Ordering::Relaxed);
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
        progress
    });
    match unlink.await {
        Ok(progress) => Some(progress),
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
