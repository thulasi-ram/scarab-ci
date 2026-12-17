//! The warm tier: the recency key (git-bug cba7165), the space bound and its
//! sweep, and writes that land warm-only.

use std::os::unix::fs::MetadataExt;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::http::StatusCode;

use scarab_storage::{BlobHash, ObjectStore, StorageError, TreeEntry, TreeTarget};
use scarab_storage_s3::pack::PackMemberKind;
use scarab_storage_s3::S3Storage;

use crate::depot::workspaced::hash_hex;
use crate::depot::workspaced::health::{blocks_or_len, dir_size};
use crate::depot::workspaced::warm::{
    evict_pass, inode_eviction_need, relstat_victim, warm_evict_once, DurableIndex, EvictGoal,
    WarmInodes,
};
use crate::depot::workspaced::*;
use crate::depot::workspaced::{touch_if_stale, warm_blob_path, warm_has};

use crate::depot::workspaced::tests::drain::drain_record_body;
use crate::depot::workspaced::tests::DepotHarness;

/// The warm-size walk must not descend a symlink — nothing should plant
/// one on the warm volume any more (the Snapshot Farms that did are gone,
/// git-bug 0ec3b39), and this pins that an unexpected one stays harmless.
///
/// `alias` points at a sibling directory, so a walk that follows it counts
/// `nested/big` twice. That is the assertion, because it fails cleanly.
///
/// The **worse** case is deliberately not fixtured here: a link to `.` or to
/// an ancestor makes a following walk recurse without bound, and a test for
/// it would *hang* under the mutation it is meant to catch rather than fail.
/// The one `lstat` excludes both; only one of them can be asserted on.
/// (A mutual pair — `a -> b`, `b -> a` — is not the unbounded case: the
/// kernel answers `ELOOP` and even the following walk skips it.)
#[test]
fn the_warm_size_walk_does_not_descend_a_symlink() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("nested")).unwrap();
    std::fs::write(root.join("nested/big"), vec![b'x'; 1000]).unwrap();
    std::fs::write(root.join("small"), vec![b'y'; 24]).unwrap();
    std::os::unix::fs::symlink("nested", root.join("alias")).unwrap();

    let on_disk = |p: &str| std::fs::metadata(root.join(p)).unwrap().blocks() * 512;
    assert_eq!(
        dir_size(root),
        on_disk("nested/big") + on_disk("small"),
        "only the two real files count: a followed `alias` counts `nested/big` twice"
    );
}

/// The warm size is what the files take on disk, not their length
/// (git-bug 6daae1d): a few hundred bytes of tree object still take a whole
/// filesystem block, and a volume of 1.3M of them ran out of inodes while
/// the length-summed gauge said 12 GB of 18. Asserted against the file's own
/// `st_blocks` because block size varies by filesystem; 300 is not a
/// multiple of 512, so the length can never pass for the block count.
///
/// Mutation killed: sum `len()` again in `dir_size` or `relstat_victim`.
#[test]
fn the_warm_size_counts_allocated_blocks_not_length() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("cc".repeat(32));
    std::fs::write(&path, vec![b't'; 300]).unwrap();
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_000_000_000, 0)).unwrap();
    let blocks = std::fs::metadata(&path).unwrap().blocks() * 512;
    assert_ne!(blocks, 300, "the fixture must tell blocks from length");

    assert_eq!(dir_size(dir.path()), blocks, "the gauge counts blocks");
    assert_eq!(
        relstat_victim(&path, std::time::Duration::ZERO),
        Some(blocks),
        "and the unlink phase subtracts the same measure"
    );
}

/// The inode floor's arithmetic (git-bug 6daae1d), at the fn grain. Under
/// the floor the need is the byte budget's evict-ahead rule applied to
/// inodes; at or over it, nothing; and a filesystem with no inode table
/// (`f_files == 0`) or a floor set to 0 never asks for an eviction.
#[test]
fn the_inode_floor_asks_for_evictions_only_under_it() {
    let at = |free, total| WarmInodes { free, total };
    // 100 inodes, 10% floor: the bound is 90 used, its low water 72 used,
    // so a pass at 5 free must free 23 to reach 28 free.
    assert_eq!(inode_eviction_need(at(5, 100), 10), 23);
    assert_eq!(inode_eviction_need(at(10, 100), 10), 0, "at the floor");
    assert_eq!(inode_eviction_need(at(50, 100), 10), 0, "over the floor");
    // The reported install: every inode of a 20Gi ext4 volume used.
    assert_eq!(inode_eviction_need(at(0, 1_310_720), 10), 367_001);
    assert_eq!(
        inode_eviction_need(at(0, 0), 10),
        0,
        "no inode table means no inode limit, never evict-everything"
    );
    assert_eq!(
        inode_eviction_need(at(0, 100), 0),
        0,
        "0 turns the floor off"
    );
}

// --- the warm recency key (git-bug cba7165) -----------------------------

/// A warm hit older than the grain bumps the file's mtime to now; within
/// the grain it writes nothing; on a vanished file (evicted between the
/// read and the touch) it swallows the `ENOENT`. The blocking half is
/// tested directly because the async wrapper is fire-and-forget by design
/// — there is deliberately nothing to await.
///
/// Mutation killed: drop the age re-check in `touch_if_stale` and the
/// within-grain assertion fails (every read would pay the write the grain
/// exists to amortise away).
#[test]
fn a_warm_hit_bumps_a_stale_mtime_once_per_grain() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("aa".repeat(32));
    std::fs::write(&path, b"immutable content").unwrap();
    let grain = std::time::Duration::from_secs(WARM_TOUCH_GRAIN_SECS);

    // Older than the grain: the touch writes, and the mtime lands at now.
    filetime::set_file_mtime(
        &path,
        filetime::FileTime::from_unix_time(1_000_000_000, 0), // 2001 — ancient
    )
    .unwrap();
    assert!(
        touch_if_stale(&path, grain),
        "a hit on a stale file must refresh the LRU key"
    );
    let bumped = std::fs::metadata(&path).unwrap().modified().unwrap();
    let age = std::time::SystemTime::now()
        .duration_since(bumped)
        .unwrap_or_default();
    assert!(
        age < grain,
        "the bumped mtime must read as recent, got {age:?}"
    );

    // Within the grain: no write — the mtime must not move again.
    assert!(
        !touch_if_stale(&path, grain),
        "a second hit within the grain must not write"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        bumped,
        "the within-grain hit moved the mtime"
    );

    // Evicted underneath: swallowed, not surfaced.
    std::fs::remove_file(&path).unwrap();
    assert!(
        !touch_if_stale(&path, grain),
        "ENOENT is the sweep winning a race the read already survived"
    );
}

/// The wiring, at the route grain: a `GET /v1/cas/blobs/{hash}` warm hit
/// on a stale file refreshes its mtime. Polled, because the touch is
/// fire-and-forget off the response path on purpose.
#[tokio::test]
async fn a_blob_get_refreshes_the_warm_lru_key() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    let blob = b"recency-keyed content".to_vec();
    let hash = hash_hex(&blob);
    let (status, body) = h.put_raw(&format!("/v1/cas/blobs/{hash}"), blob).await;
    assert!(status.is_success(), "seed blob: {body}");

    let path = warm_blob_path(&h.state, &hash);
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_000_000_000, 0)).unwrap();

    let (status, _) = h.call("GET", &format!("/v1/cas/blobs/{hash}"), None).await;
    assert!(status.is_success(), "the warm hit itself");

    let grain = std::time::Duration::from_secs(WARM_TOUCH_GRAIN_SECS);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let age = std::time::SystemTime::now()
            .duration_since(mtime)
            .unwrap_or_default();
        if age < grain {
            break; // bumped
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the GET never refreshed the warm file's mtime (still {age:?} old)"
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

// --- the warm space bound (git-bug cba7165) ------------------------------

/// Rewind every file under `dir` by `secs_back` — the fixture for "this
/// content has sat unused past the floor".
fn age_warm_files(dir: &std::path::Path, secs_back: i64) {
    let then =
        filetime::FileTime::from_unix_time(filetime::FileTime::now().unix_seconds() - secs_back, 0);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&next) else {
            continue;
        };
        for item in read.flatten() {
            let Ok(meta) = item.metadata() else { continue };
            if meta.is_dir() {
                stack.push(item.path());
            } else {
                let _ = filetime::set_file_mtime(item.path(), then);
            }
        }
    }
}

/// The sweep's ordering and its stop condition: over budget, the
/// committed-durable class is evicted first — it is the free class, the
/// packs serve it straight back — and the pass stops at the low-water
/// mark, before it ever reaches the cache-only class.
///
/// Mutations killed: invert the class order (cache-only would vanish while
/// a re-fetchable megabyte sat warm) or evict to the budget instead of the
/// low-water mark (`used <= low` fails).
#[tokio::test]
async fn the_sweep_evicts_committed_durable_first_and_stops_at_low_water() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    // A committed-durable megabyte: fenced PUTs, then the drain record
    // that seals and commits the fence's pack.
    let fence = h.step_token("run-ev", "build", "a1");
    let big = vec![7u8; 1_048_576];
    let big_hash = hash_hex(&big);
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "big.bin",
        TreeTarget::Blob(BlobHash(big_hash.clone())),
    )])
    .expect("canonical tree");
    let (status, body) = h
        .put_raw_as(&fence, &format!("/v1/cas/blobs/{big_hash}"), big)
        .await;
    assert!(status.is_success(), "seed big blob: {body}");
    let (status, body) = h
        .put_raw_as(
            &fence,
            &format!("/v1/cas/trees/{}", tree_hash.0),
            tree_bytes,
        )
        .await;
    assert!(status.is_success(), "seed tree: {body}");
    let (status, body) = h
        .call_as(
            &fence,
            "POST",
            "/v1/drains",
            Some(drain_record_body(&tree_hash.0)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "commit the pack: {body}");

    // A cache-only blob (fenceless absent-header PUT): the class the
    // ordering protects.
    let scratch = b"cache-only scratch the sweep must spare".to_vec();
    let scratch_hash = hash_hex(&scratch);
    let (status, body) = h
        .put_raw(&format!("/v1/cas/blobs/{scratch_hash}"), scratch)
        .await;
    assert!(status.is_success(), "seed scratch: {body}");

    // Everything has sat unused for two hours — past the 1h floor.
    age_warm_files(&h.state.warm_dir, 7200);

    let total = dir_size(&h.state.warm_dir);
    let budget = total - 1; // over budget by one byte
    let low = budget - budget / 5;
    let used = warm_evict_once(
        &h.state.warm_dir,
        &h.state.db,
        budget,
        0,
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
        std::future::ready(Default::default()),
    )
    .await
    .expect("the pass must run");

    assert!(
        used <= low,
        "evict-ahead: the pass must reach the low-water mark ({used} > {low})"
    );
    assert!(
        !warm_blob_path(&h.state, &big_hash).exists(),
        "the committed-durable megabyte is the free eviction and must go first"
    );
    assert!(
        warm_blob_path(&h.state, &scratch_hash).exists(),
        "cache-only content must survive while durable candidates cover the pressure"
    );

    // And the keystone holds: the evicted blob is still served — from its
    // pack, which re-backfills warm on the way past.
    let (status, _) = h
        .call("GET", &format!("/v1/cas/blobs/{big_hash}"), None)
        .await;
    assert!(status.is_success(), "an evicted durable blob must re-serve");
    assert!(
        warm_blob_path(&h.state, &big_hash).exists(),
        "…and the pack read re-backfills warm"
    );
}

/// The three refusals: the min-age floor spares fresh content whatever the
/// pressure, the 64-hex filter spares everything that is not a CAS object
/// (staging temp names, stray garbage), and the `readyz/` probe key —
/// outside `blobs/`/`trees/` — is never a candidate at all.
#[tokio::test]
async fn the_floor_the_hex_filter_and_the_probe_survive_a_zero_budget() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    let scratch = b"fresh scratch under the floor".to_vec();
    let scratch_hash = hash_hex(&scratch);
    let (status, body) = h
        .put_raw(&format!("/v1/cas/blobs/{scratch_hash}"), scratch)
        .await;
    assert!(status.is_success(), "seed scratch: {body}");

    // The probe key and two pieces of non-CAS garbage, all ancient.
    h.state
        .warm
        .put("readyz/probe", b"ready".to_vec())
        .await
        .expect("probe");
    let staging = h
        .state
        .warm_dir
        .join("blobs")
        .join(format!("{}#3", "a".repeat(64)));
    let stray = h.state.warm_dir.join("trees").join("not-a-hash.tmp");
    std::fs::write(&staging, b"half-renamed staging file").unwrap();
    std::fs::write(&stray, b"operator debris").unwrap();
    let probe = h.state.warm_dir.join("readyz").join("probe");
    for path in [&staging, &stray, &probe] {
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(1_000_000_000, 0))
            .unwrap();
    }

    // Budget zero, floor in force: the fresh blob is untouchable and
    // nothing else under pressure is a legal victim.
    let floor = std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS);
    warm_evict_once(
        &h.state.warm_dir,
        &h.state.db,
        0,
        0,
        floor,
        std::future::ready(Default::default()),
    )
    .await
    .expect("pass 1");
    assert!(
        warm_blob_path(&h.state, &scratch_hash).exists(),
        "the floor must spare content younger than WARM_EVICT_MIN_AGE_SECS"
    );

    // Aged past the floor, the blob IS evicted — and the garbage and the
    // probe still are not.
    age_warm_files(&h.state.warm_dir, 7200);
    warm_evict_once(
        &h.state.warm_dir,
        &h.state.db,
        0,
        0,
        floor,
        std::future::ready(Default::default()),
    )
    .await
    .expect("pass 2");
    assert!(
        !warm_blob_path(&h.state, &scratch_hash).exists(),
        "past the floor, a cache-only blob under a zero budget is evicted"
    );
    assert!(
        staging.exists(),
        "a staging temp name fails the 64-hex filter"
    );
    assert!(stray.exists(), "stray garbage fails the 64-hex filter");
    assert!(probe.exists(), "readyz/ is outside both content prefixes");
}

/// A pack-index outage degrades classification to pure LRU — it must not
/// degrade to *skip*: the volume would fill and every PUT would ENOSPC.
/// The counter is the operator's evidence the ordering was blind.
#[tokio::test]
async fn a_classify_failure_degrades_to_pure_lru_not_to_skip() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    let scratch = b"evict me even blind".to_vec();
    let scratch_hash = hash_hex(&scratch);
    let (status, body) = h
        .put_raw(&format!("/v1/cas/blobs/{scratch_hash}"), scratch)
        .await;
    assert!(status.is_success(), "seed scratch: {body}");
    age_warm_files(&h.state.warm_dir, 7200);

    // Kill the pool the classify query runs on.
    h.state.db.close().await;

    let skipped_before = WARM_EVICT_PASS_SKIPPED.load(Ordering::Relaxed);
    warm_evict_once(
        &h.state.warm_dir,
        &h.state.db,
        0,
        0,
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
        std::future::ready(Default::default()),
    )
    .await
    .expect("a degraded pass still runs");
    assert!(
        !warm_blob_path(&h.state, &scratch_hash).exists(),
        "degrade means evict blind (oldest first), never skip"
    );
    assert!(
        WARM_EVICT_PASS_SKIPPED.load(Ordering::Relaxed) > skipped_before,
        "the degraded pass must leave evidence on the counter"
    );
}

/// A pack index that answers from a fixed verdict and counts the questions.
/// With `durable` set, only those hexes are durable; `hang` never answers.
struct CountingIndex {
    all_durable: bool,
    durable: std::collections::HashSet<String>,
    hang: bool,
    questions: std::sync::atomic::AtomicU64,
}

impl CountingIndex {
    fn new(all_durable: bool) -> Self {
        Self {
            all_durable,
            durable: Default::default(),
            hang: false,
            questions: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn questions(&self) -> u64 {
        self.questions.load(Ordering::Relaxed)
    }
}

impl DurableIndex for CountingIndex {
    async fn durable_of(
        &self,
        _kind: PackMemberKind,
        hexes: &[&str],
    ) -> Result<std::collections::HashSet<String>, WsError> {
        self.questions.fetch_add(1, Ordering::Relaxed);
        if self.hang {
            std::future::pending::<()>().await;
        }
        Ok(hexes
            .iter()
            .filter(|h| self.all_durable || self.durable.contains(**h))
            .map(|h| h.to_string())
            .collect())
    }
}

/// `n` warm blobs under `dir`, all past the age floor, oldest first.
fn seed_aged_blobs(dir: &std::path::Path, n: u8) -> Vec<std::path::PathBuf> {
    seed_blobs(dir, n, 9_000)
}

/// `n` warm blobs under `dir`, the first `secs_old` seconds old and each
/// next one a minute younger.
fn seed_blobs(dir: &std::path::Path, n: u8, secs_old: i64) -> Vec<std::path::PathBuf> {
    std::fs::create_dir_all(dir.join("blobs")).unwrap();
    (0..n)
        .map(|i| {
            let path = dir.join("blobs").join(format!("{i:02x}").repeat(32));
            std::fs::write(&path, [i; 100]).unwrap();
            let then = filetime::FileTime::from_unix_time(
                filetime::FileTime::now().unix_seconds() - secs_old + i64::from(i) * 60,
                0,
            );
            filetime::set_file_mtime(&path, then).unwrap();
            path
        })
        .collect()
}

/// Inode pressure evicts with bytes far under budget (git-bug 6daae1d):
/// the reported volume had every inode used at 12 GB of an 18 GB budget,
/// and a byte-only sweep evicted nothing. The pass takes the inode answer
/// as a count, so the test does not have to fill a filesystem's inode
/// table. It unlinks what the floor asks for, oldest first, and with no
/// inode need and bytes under budget it unlinks nothing.
#[tokio::test]
async fn inode_pressure_evicts_oldest_first_with_bytes_under_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_aged_blobs(dir.path(), 3);
    let index = CountingIndex::new(false);
    let floor = std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS);
    let goal = |inode_need| EvictGoal {
        budget_bytes: u64::MAX,
        inode_need,
        refused: false,
    };
    let none = || std::future::ready(Default::default());

    evict_pass(dir.path(), &index, goal(0), floor, 10, none())
        .await
        .expect("pass 1");
    assert!(
        paths.iter().all(|p| p.exists()),
        "under both bounds the pass must not unlink"
    );
    assert_eq!(index.questions(), 0, "nor ask the pack index anything");

    evict_pass(dir.path(), &index, goal(1), floor, 10, none())
        .await
        .expect("pass 2");
    assert!(
        !paths[0].exists(),
        "inode pressure must evict even with bytes under budget, oldest first"
    );
    assert!(
        paths[1].exists() && paths[2].exists(),
        "and stop once the inode need is met"
    );
}

/// The sweep unlinks as each class answer returns and stops at its goal,
/// instead of classifying every candidate first (git-bug 6daae1d: 1.31M
/// candidates, 132 queries and 30-40 minutes at 100% inodes before the first
/// unlink). Six durable candidates in chunks of two, two objects owed: one
/// question, the two oldest gone, the rest kept.
///
/// Mutation killed: classify all chunks before unlinking (three questions).
#[tokio::test]
async fn the_sweep_unlinks_per_chunk_and_stops_at_its_goal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_aged_blobs(dir.path(), 6);
    let index = CountingIndex::new(true);
    let goal = EvictGoal {
        budget_bytes: u64::MAX,
        inode_need: 2,
        refused: false,
    };

    evict_pass(
        dir.path(),
        &index,
        goal,
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
        2,
        std::future::ready(Default::default()),
    )
    .await
    .expect("the pass must run");

    assert_eq!(index.questions(), 1, "one chunk answered the goal");
    assert!(
        !paths[0].exists() && !paths[1].exists(),
        "the oldest chunk went"
    );
    assert!(
        paths[2..].iter().all(|p| p.exists()),
        "nothing past the goal is unlinked"
    );
}

/// The unlink-time re-check (cba7165 A2), at its own grain: a victim the
/// walk collected as cold but that was re-warmed before its unlink — a
/// touch-on-read or a backfill moved the mtime — must be SPARED, while a
/// still-cold victim answers its length and a vanished one answers
/// nothing. Kills the mutant that unlinks on the walk-time verdict alone.
#[test]
fn the_unlink_time_recheck_spares_a_rewarmed_victim() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bb".repeat(32));
    std::fs::write(&path, b"twelve bytes").unwrap();
    let floor = std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS);

    // Cold at walk time AND at unlink time: evictable, length answered.
    filetime::set_file_mtime(&path, filetime::FileTime::from_unix_time(1_000_000_000, 0)).unwrap();
    assert_eq!(
        relstat_victim(&path, floor),
        Some(std::fs::metadata(&path).unwrap().blocks() * 512),
        "a still-cold victim is confirmed with its fresh size on disk"
    );

    // Re-warmed between the walk and the unlink (the mtime is now inside
    // the floor): spared — someone is using the bytes.
    filetime::set_file_mtime(&path, filetime::FileTime::now()).unwrap();
    assert_eq!(
        relstat_victim(&path, floor),
        None,
        "a re-warmed victim must be spared at unlink time"
    );

    // Vanished since the walk: nothing to do, nothing to count.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(relstat_victim(&path, floor), None);
}

/// The boot reap (cba7165 A4): a dead `farms/` root from the deleted
/// ADR-0062 machinery is removed at boot; a symlink in its place is never
/// traversed or removed. No database needed — the reap runs in
/// `open_state`, before anything dials Postgres.
#[tokio::test]
async fn boot_reaps_a_dead_farm_root_and_refuses_a_symlinked_one() {
    let lazy_pool = || {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://scarab:scarab@127.0.0.1:1/never_dialed")
            .expect("lazy pool")
    };

    // A real farms directory: reaped.
    let dir = tempfile::tempdir().expect("tempdir");
    let warm = dir.path().join("warm");
    std::fs::create_dir_all(warm.join("farms/snap-1")).unwrap();
    std::fs::write(warm.join("farms/snap-1/file"), b"dead overlay lower").unwrap();
    let cold = Arc::new(S3Storage::local(dir.path().join("cold")).expect("cold"));
    open_state(&warm, cold.clone(), b"s".to_vec(), lazy_pool()).expect("open");
    assert!(
        !warm.join("farms").exists(),
        "the dead Snapshot Farm root must be reaped at boot"
    );

    // A symlinked farms: warn-and-skip, target untouched.
    let dir2 = tempfile::tempdir().expect("tempdir");
    let warm2 = dir2.path().join("warm");
    std::fs::create_dir_all(&warm2).unwrap();
    let target = dir2.path().join("elsewhere");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("precious"), b"not ours to delete").unwrap();
    std::os::unix::fs::symlink(&target, warm2.join("farms")).unwrap();
    let cold2 = Arc::new(S3Storage::local(dir2.path().join("cold")).expect("cold"));
    open_state(&warm2, cold2, b"s".to_vec(), lazy_pool()).expect("open");
    assert!(
        warm2.join("farms").symlink_metadata().is_ok(),
        "a symlink named farms is skipped, not removed"
    );
    assert!(
        target.join("precious").exists(),
        "and its target is never traversed"
    );
}

/// "Not there" and "the volume could not answer" must not be one answer.
///
/// Provoked with `ENOTDIR` rather than `EACCES` because it is portable and
/// does not depend on the test process's uid — a chmod-based test passes on a
/// laptop and silently stops testing anything under a root CI container.
#[tokio::test]
async fn a_broken_warm_volume_is_not_reported_as_a_miss() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("blobs").join("a".repeat(64));
    assert!(!warm_has(&missing).await.expect("a miss is not an error"));

    // `blobs` is a FILE, so stat-ing a child of it cannot succeed and cannot
    // be `NotFound` either.
    std::fs::write(dir.path().join("blobs"), b"not a directory").unwrap();
    let err = warm_has(&missing).await;
    assert!(
        matches!(err, Err(WsError::Backend(_))),
        "a volume that cannot answer must be a 500, never a miss"
    );
}

/// The *upload* path: a PUT writes **warm only** — no loose cold object,
/// ever. Durable bytes reach the bucket as the fence's PACKS (ADR-0067
/// part 4), whose completion and index transaction belong to the drain
/// record; a PUT that wrote a loose cold object would silently put the
/// per-object round trip ADR-0061 measured (81–88% of a Step boundary)
/// right back on the hot path.
///
/// Mutation killed: revert either PUT handler to the tiered (cold-first)
/// store and the "NOTHING loose in cold after the PUTs" assertions fail.
#[tokio::test]
async fn a_put_writes_warm_only_and_never_a_loose_cold_object() {
    use scarab_storage::ObjectStore;

    let Some(h) = DepotHarness::start().await else {
        return;
    };

    // A NEW blob and a NEW tree naming it, canonicalised exactly as the
    // client's linked `scarab_storage` would — PUT under a FENCED token,
    // durable by default, so the pack leg runs too.
    let blob = b"fresh content the depot has never seen".to_vec();
    let blob_hash = hash_hex(&blob);
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "fresh.txt",
        TreeTarget::Blob(BlobHash(blob_hash.clone())),
    )])
    .expect("canonical tree");

    let step = h.step_token("run-p", "put", "a1");
    let (status, body) = h
        .put_raw_as(&step, &format!("/v1/cas/blobs/{blob_hash}"), blob.clone())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = h
        .put_raw_as(
            &step,
            &format!("/v1/cas/trees/{}", tree_hash.0),
            tree_bytes.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // NOTHING landed loose in cold: the PUT is a warm seed plus a pack
    // append, and an unfinished pack is invisible until the drain record
    // seals and commits it.
    assert!(
        matches!(
            h.cold.get(&format!("blobs/{blob_hash}")).await,
            Err(StorageError::NotFound)
        ),
        "a PUT blob must not write a loose cold object (ADR-0067 part 4)"
    );
    assert!(
        matches!(
            h.cold.get(&format!("trees/{}", tree_hash.0)).await,
            Err(StorageError::NotFound)
        ),
        "a PUT tree must not write a loose cold object either"
    );
    // …and both are readable from warm, verbatim.
    assert_eq!(
        h.state
            .warm
            .get(&format!("blobs/{blob_hash}"))
            .await
            .expect("the blob is in warm"),
        blob
    );
    assert_eq!(
        h.state
            .warm
            .get(&format!("trees/{}", tree_hash.0))
            .await
            .expect("the tree is in warm"),
        tree_bytes
    );
}

/// The canonicalisation-skew tripwire at its new home, the Depot's tree PUT.
///
/// The body is valid JSON, hashes to the address it is PUT under, and parses
/// to a `Vec<TreeEntry>` — it fails only the re-serialisation comparison,
/// which is exactly the cross-binary check: a client whose linked
/// `scarab-storage` canonicalises differently produces bytes this Depot's
/// own `canonical_tree_bytes` cannot reproduce from their parse.
///
/// Mutation killed: delete the re-canonicalisation check in `put_tree` and
/// the pretty-printed PUT answers `201` — a stored tree the flush's
/// `put_tree` leg would later re-file under a different address.
#[tokio::test]
async fn a_tree_put_that_is_not_in_canonical_form_is_refused_as_skew() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let entries = vec![TreeEntry::new(
        "a.txt",
        TreeTarget::Blob(BlobHash("aa".repeat(32))),
    )];

    // The same tree, serialised NON-canonically: pretty-printed, so it
    // parses identically and byte-differs. Sanity-check both properties, or
    // this test could silently assert about a body that is canonical.
    let skewed = serde_json::to_vec_pretty(&entries).expect("pretty JSON");
    let canonical = scarab_storage::canonical_tree_bytes(entries.clone()).expect("canonical bytes");
    assert_ne!(skewed, canonical, "the fixture must not BE canonical");
    assert_eq!(
        serde_json::from_slice::<Vec<TreeEntry>>(&skewed).expect("parses"),
        entries,
        "and it must still parse to the same entries"
    );

    let hash = hash_hex(&skewed);
    let (status, body) = h.put_raw(&format!("/v1/cas/trees/{hash}"), skewed).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a well-hashed, parseable, non-canonical tree must be refused: {body}"
    );
    assert!(
        body.contains("canonicalisation skew"),
        "and refused with the DISTINCT message, so an operator can tell a version skew \
             from a corrupt upload: {body}"
    );

    // The same entries in canonical form, at their own address, are accepted
    // — without this the test would also pass against a `put_tree` that 400s
    // everything.
    let chash = hash_hex(&canonical);
    let (status, body) = h
        .put_raw(&format!("/v1/cas/trees/{chash}"), canonical)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

/// A warm write refused for lack of space answers 507 with a body that
/// names the full warm tier (git-bug 6daae1d), not the generic 500 every
/// other backend error gets: the drain helper reads 507 to exit 13, and the
/// Attempt's failure then names the full Depot. Provoking a real `ENOSPC` on
/// a test machine's filesystem is not practical; the backend's message
/// shapes are pinned in `scarab_storage::tiered`.
#[tokio::test]
async fn a_full_warm_tier_answers_507_naming_it() {
    use axum::response::IntoResponse;

    let response = WsError::WarmFull.into_response();
    assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(
        response.status().as_u16(),
        scarab_workspace_client::DEPOT_WARM_FULL_STATUS
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("warm tier is out of space"), "{body}");
}

/// A burst of young objects under inode pressure (git-bug 6daae1d red team):
/// with every object younger than the age floor, a floored sweep can free
/// nothing and every write is refused. Under pressure, committed-durable
/// objects go whatever their age (reads fall through to their packs);
/// cache-only ones keep the floor.
#[tokio::test]
async fn under_pressure_young_durable_objects_go_and_young_cache_only_stay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_blobs(dir.path(), 2, 600); // ten minutes old
    let durable_hex = paths[1].file_name().unwrap().to_str().unwrap().to_string();
    let mut index = CountingIndex::new(false);
    index.durable.insert(durable_hex);
    let floor = std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS);
    let none = || std::future::ready(Default::default());

    // Over the byte budget only: no pressure, the floor spares both.
    let bytes_only = EvictGoal {
        budget_bytes: 0,
        inode_need: 0,
        refused: false,
    };
    evict_pass(dir.path(), &index, bytes_only, floor, 10, none())
        .await
        .expect("pass 1");
    assert!(
        paths.iter().all(|p| p.exists()),
        "without pressure the floor spares both"
    );

    // Under the inode floor: pressure.
    let inodes = EvictGoal {
        budget_bytes: u64::MAX,
        inode_need: 2,
        refused: false,
    };
    evict_pass(dir.path(), &index, inodes, floor, 10, none())
        .await
        .expect("pass 2");
    assert!(!paths[1].exists(), "under pressure the durable one goes");
    assert!(paths[0].exists(), "the cache-only one keeps the floor");
}

/// An inode need larger than everything the warm tier holds is a shared
/// disk: evicting the whole cache would not meet it, every pass, forever.
/// The pass drops the inode bound instead.
#[tokio::test]
async fn an_inode_need_the_warm_tier_cannot_repay_evicts_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_aged_blobs(dir.path(), 3);
    let index = CountingIndex::new(true);
    let goal = EvictGoal {
        budget_bytes: u64::MAX,
        inode_need: 4,
        refused: false,
    };
    evict_pass(
        dir.path(),
        &index,
        goal,
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
        10,
        std::future::ready(Default::default()),
    )
    .await
    .expect("the pass must run");
    assert!(paths.iter().all(|p| p.exists()), "nothing evicted");
}

/// A class question that never answers must not hold a full volume full:
/// past the timeout the pass evicts oldest first, as on an error.
#[tokio::test(start_paused = true)]
async fn a_hung_class_question_degrades_to_oldest_first() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_aged_blobs(dir.path(), 2);
    let mut index = CountingIndex::new(true);
    index.hang = true;
    let goal = EvictGoal {
        budget_bytes: u64::MAX,
        inode_need: 1,
        refused: false,
    };
    let skipped_before = WARM_EVICT_PASS_SKIPPED.load(Ordering::Relaxed);
    evict_pass(
        dir.path(),
        &index,
        goal,
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
        10,
        std::future::ready(Default::default()),
    )
    .await
    .expect("the pass must run");
    assert!(!paths[0].exists(), "the oldest goes after the timeout");
    assert!(paths[1].exists());
    assert!(WARM_EVICT_PASS_SKIPPED.load(Ordering::Relaxed) > skipped_before);
}

/// Objects an open pack session holds belong to a drain in progress, which
/// may run longer than the age floor; the sweep spares them, so the drain's
/// record does not find its own objects gone.
#[tokio::test]
async fn objects_of_a_drain_in_progress_are_spared() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_aged_blobs(dir.path(), 2);
    let in_flight = [paths[0].file_name().unwrap().to_str().unwrap().to_string()].into();
    let goal = EvictGoal {
        budget_bytes: u64::MAX,
        inode_need: 1,
        refused: false,
    };
    evict_pass(
        dir.path(),
        &CountingIndex::new(true),
        goal,
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
        10,
        std::future::ready(in_flight),
    )
    .await
    .expect("the pass must run");
    assert!(paths[0].exists(), "the in-flight object is spared");
    assert!(!paths[1].exists(), "the next oldest goes instead");
}

/// A non-empty file that reports no blocks (some FUSE and CSI filesystems,
/// ext4 before delayed allocation) counts its length, or the byte bound
/// would not see it.
#[test]
fn a_file_with_no_blocks_counts_its_length() {
    assert_eq!(blocks_or_len(0, 300), 300);
    assert_eq!(blocks_or_len(8, 300), 4096);
    assert_eq!(blocks_or_len(0, 0), 0);
}

/// A refused write with no bound asking for anything (a shared disk whose
/// inode bound was dropped, a quota smaller than the volume, a budget above
/// the real capacity) still frees space: a fifth of the objects the warm
/// tier holds, oldest first. Without a refusal the same pass does nothing.
#[tokio::test]
async fn a_refused_write_alone_frees_a_fifth_of_the_warm_tier() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = seed_aged_blobs(dir.path(), 10);
    let index = CountingIndex::new(true);
    let floor = std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS);
    let goal = |refused| EvictGoal {
        budget_bytes: u64::MAX,
        inode_need: 0,
        refused,
    };
    let none = || std::future::ready(Default::default());

    evict_pass(dir.path(), &index, goal(false), floor, 10, none())
        .await
        .expect("pass 1");
    assert!(
        paths.iter().all(|p| p.exists()),
        "no refusal, nothing to do"
    );

    evict_pass(dir.path(), &index, goal(true), floor, 10, none())
        .await
        .expect("pass 2");
    assert!(
        !paths[0].exists() && !paths[1].exists(),
        "a refusal frees the oldest fifth"
    );
    assert!(paths[2..].iter().all(|p| p.exists()), "and no more");
}

/// Only a pack session that appended within the age floor protects its
/// objects. A session idle longer belongs to a drain that stopped (a killed
/// Pod, a cancelled Run) and lives until the residue sweep aborts it a day
/// later; protecting it would let never-recorded objects hold a full volume
/// full that long.
#[tokio::test]
async fn an_idle_pack_session_does_not_protect_its_objects() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let blob = b"a drain's blob".to_vec();
    let hash = hash_hex(&blob);
    let fence = h.step_token("run-idle", "build", "a1");
    let (status, body) = h
        .put_raw_as(&fence, &format!("/v1/cas/blobs/{hash}"), blob)
        .await;
    assert!(status.is_success(), "{body}");
    let floor = std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS);

    assert!(
        in_flight_objects(&h.state, floor).await.contains(&hash),
        "a session that just appended protects its objects"
    );

    let sessions: Vec<_> = {
        let map = h
            .state
            .packs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.values().cloned().collect()
    };
    for session in sessions {
        session.lock().await.last_touched_ms -= 2 * 3_600_000;
    }
    assert!(
        !in_flight_objects(&h.state, floor).await.contains(&hash),
        "a session idle past the floor does not"
    );
}
