//! The warm tier: the recency key (git-bug cba7165), the space bound and its
//! sweep, and writes that land warm-only.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::http::StatusCode;

use scarab_storage::{BlobHash, ObjectStore, StorageError, TreeEntry, TreeTarget};
use scarab_storage_s3::S3Storage;

use crate::depot::workspaced::hash_hex;
use crate::depot::workspaced::health::dir_size;
use crate::depot::workspaced::warm::{relstat_victim, warm_evict_once};
use crate::depot::workspaced::*;
use crate::depot::workspaced::{touch_if_stale, warm_blob_path, warm_has};

use crate::depot::workspaced::tests::drain::drain_record_body;
use crate::depot::workspaced::tests::DepotHarness;

/// The warm-size walk must not descend a symlink — nothing should plant
/// one on the warm volume any more (the Snapshot Farms that did are gone,
/// git-bug 0ec3b39), and this pins that an unexpected one stays harmless.
///
/// `alias` points at a sibling directory, so a walk that follows it counts
/// `nested/big` twice and reports 2024. That is the assertion, because it
/// fails cleanly.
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

    assert_eq!(
        dir_size(root),
        1024,
        "only the two real files count: a followed `alias` reports 2024"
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
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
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
    warm_evict_once(&h.state.warm_dir, &h.state.db, 0, floor)
        .await
        .expect("pass 1");
    assert!(
        warm_blob_path(&h.state, &scratch_hash).exists(),
        "the floor must spare content younger than WARM_EVICT_MIN_AGE_SECS"
    );

    // Aged past the floor, the blob IS evicted — and the garbage and the
    // probe still are not.
    age_warm_files(&h.state.warm_dir, 7200);
    warm_evict_once(&h.state.warm_dir, &h.state.db, 0, floor)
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
        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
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
        Some(12),
        "a still-cold victim is confirmed with its fresh length"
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
