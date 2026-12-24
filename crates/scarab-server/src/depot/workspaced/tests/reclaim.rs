//! The pack reclaimer's row pass and byte scan (git-bug ad79c90).

use std::collections::HashSet;

use axum::http::StatusCode;

use scarab_executor_k8s::workspace_token::{Fence, WORKSPACE_TOKEN_HEADER};
use scarab_storage::ObjectStore;

use crate::depot::workspaced::fence_key;
use crate::depot::workspaced::pack::pack_session;
use crate::depot::workspaced::reclaim::{reclaim_orphan_packs_once, reclaim_stale_staging_once};
use crate::depot::workspaced::*;

use crate::depot::workspaced::tests::drain::{drain_record_body, seed_fenced_snapshot};
use crate::depot::workspaced::tests::{swap_db, DepotHarness};

/// Seed and SEAL one fence's pack, so its rows are STAGED
/// (`committed = FALSE`) — the state a dead drain leaves behind. Answers
/// the fence key.
async fn seed_and_seal(h: &DepotHarness, run: &str, step: &str, attempt: &str) -> String {
    let token = h.step_token(run, step, attempt);
    seed_fenced_snapshot(h, &token).await;
    let key = fence_key(&Fence {
        run: run.into(),
        step: step.into(),
        attempt: attempt.into(),
    });
    let session = pack_session(&h.state, &key);
    session
        .lock()
        .await
        .seal_open()
        .await
        .expect("seal the open pack");
    key
}

/// Backdate one fence's reclaim clocks in Postgres — packs, ledger,
/// record, each only where asked — the tests' way of making a fence
/// stale/quiet without waiting two days.
async fn backdate(db: &sqlx::PgPool, fence_key: &str, packs: bool, ledger: bool, record: bool) {
    let delta = PACK_RECLAIM_STALE_SECS + 3600;
    if packs {
        sqlx::query(
            "UPDATE depot_packs SET created_at = \
                 EXTRACT(EPOCH FROM now())::bigint - $2 WHERE fence_key = $1",
        )
        .bind(fence_key)
        .bind(delta)
        .execute(db)
        .await
        .expect("backdate packs");
    }
    if ledger {
        sqlx::query(
            "UPDATE depot_fence_writes SET written_at = \
                 EXTRACT(EPOCH FROM now())::bigint - $2 WHERE fence_key = $1",
        )
        .bind(fence_key)
        .bind(delta)
        .execute(db)
        .await
        .expect("backdate ledger");
    }
    if record {
        sqlx::query(
            "UPDATE depot_drain_records SET posted_at = \
                 EXTRACT(EPOCH FROM now())::bigint - $2 WHERE fence_key = $1",
        )
        .bind(fence_key)
        .bind(delta)
        .execute(db)
        .await
        .expect("backdate record");
    }
}

pub(super) async fn pack_rows_of(db: &sqlx::PgPool, fence_key: &str) -> (i64, i64) {
    let packs: i64 = sqlx::query_scalar("SELECT count(*) FROM depot_packs WHERE fence_key = $1")
        .bind(fence_key)
        .fetch_one(db)
        .await
        .expect("count packs");
    let members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM depot_pack_members m \
             JOIN depot_packs p ON p.pack_key = m.pack_key WHERE p.fence_key = $1",
    )
    .bind(fence_key)
    .fetch_one(db)
    .await
    .expect("count members");
    (packs, members)
}

/// The stale-staging ROW pass over a mixed population (git-bug ad79c90,
/// slice 1): ONE pass must delete exactly the stale-and-quiet staging and
/// nothing else. Six fences, one verdict each:
///
/// - A stale + quiet, no record            → DELETED
/// - B committed (success drain), ancient  → untouched, any age
/// - C staged, fresh                       → untouched
/// - D staged, stale packs, FRESH ledger   → untouched (a live drain
///   refreshes `written_at` — slice 0's DO UPDATE is what makes this arm
///   real)
/// - E SUCCESS record over an un-flipped row, everything ancient
///   → untouched (success records protect unconditionally; an
///   uncommitted row under one is for a human, never this pass)
/// - F stale + quiet with an old ERROR record → DELETED (error records
///   are precisely "the drain did not finish")
///
/// Mutations killed: drop the `NOT committed` guard and B/E lose rows;
/// drop the ledger arm and D loses rows; drop the
/// `record->>'error' IS NULL` arm and E loses rows; compare against
/// replica time instead of PG `now()` and the backdates stop meaning
/// anything.
#[tokio::test]
async fn the_row_pass_deletes_exactly_the_stale_and_quiet_staging() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.pg.pool;

    // A — stale, quiet, recordless.
    let fa = seed_and_seal(&h, "ra", "build", "a1").await;
    backdate(db, &fa, true, true, false).await;

    // B — a full success drain (rows committed), then everything ancient.
    let tb = h.step_token("rb", "build", "a1");
    let root_b = seed_fenced_snapshot(&h, &tb).await;
    let (status, body) = h
        .call_as(&tb, "POST", "/v1/drains", Some(drain_record_body(&root_b)))
        .await;
    assert_eq!(status, StatusCode::OK, "B's drain must succeed: {body}");
    let fb = fence_key(&Fence {
        run: "rb".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    backdate(db, &fb, true, true, true).await;

    // C — staged and fresh.
    let fc = seed_and_seal(&h, "rc", "build", "a1").await;

    // D — stale packs, fresh ledger.
    let fd = seed_and_seal(&h, "rd", "build", "a1").await;
    backdate(db, &fd, true, false, false).await;

    // E — success record, then one row knocked back to staged, all ancient.
    let te = h.step_token("re", "build", "a1");
    let root_e = seed_fenced_snapshot(&h, &te).await;
    let (status, body) = h
        .call_as(&te, "POST", "/v1/drains", Some(drain_record_body(&root_e)))
        .await;
    assert_eq!(status, StatusCode::OK, "E's drain must succeed: {body}");
    let fe = fence_key(&Fence {
        run: "re".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    sqlx::query(
        "UPDATE depot_packs SET committed = FALSE \
             WHERE fence_key = $1 AND kind = 'body'",
    )
    .bind(&fe)
    .execute(db)
    .await
    .expect("knock E's body pack back to staged");
    backdate(db, &fe, true, true, true).await;

    // F — staged, then an ERROR record, all ancient.
    let ff = seed_and_seal(&h, "rf", "build", "a1").await;
    let tf = h.step_token("rf", "build", "a1");
    let mut error_record = drain_record_body("f".repeat(64).as_str());
    error_record["error"] =
        serde_json::json!({ "kind": "Ingest", "detail": "drain died mid-flight" });
    let (status, body) = h
        .call_as(&tf, "POST", "/v1/drains", Some(error_record))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "F's error record must deposit: {body}"
    );
    backdate(db, &ff, true, true, true).await;

    let (a_before, _) = pack_rows_of(db, &fa).await;
    assert!(a_before > 0, "precondition: A has staged rows");

    let (member_rows, deleted) = reclaim_stale_staging_once(&h.state.db)
        .await
        .expect("the row pass");

    assert!(member_rows > 0, "A's and F's member rows were deleted");
    assert_eq!(
        pack_rows_of(db, &fa).await,
        (0, 0),
        "A: stale quiet staging goes"
    );
    assert_eq!(
        pack_rows_of(db, &ff).await,
        (0, 0),
        "F: an old error record protects nothing"
    );
    let (b_packs, b_members) = pack_rows_of(db, &fb).await;
    assert!(
        b_packs > 0 && b_members > 0,
        "B: committed rows are untouchable at any age"
    );
    let (c_packs, _) = pack_rows_of(db, &fc).await;
    assert!(c_packs > 0, "C: fresh staging stays");
    let (d_packs, _) = pack_rows_of(db, &fd).await;
    assert!(
        d_packs > 0,
        "D: a fresh ledger keeps stale-looking staging alive"
    );
    let (e_packs, _) = pack_rows_of(db, &fe).await;
    assert!(
        e_packs > 0,
        "E: a success record protects even an un-flipped row"
    );
    for key in &deleted {
        let gone: i64 = sqlx::query_scalar("SELECT count(*) FROM depot_packs WHERE pack_key = $1")
            .bind(key)
            .fetch_one(db)
            .await
            .expect("check deleted key");
        assert_eq!(
            gone, 0,
            "every returned skip-set key really is deleted: {key}"
        );
    }
    assert!(
        !deleted.is_empty(),
        "the skip set carries the deleted pack keys for the byte scan"
    );
}

/// Fail-closed (git-bug ad79c90): a Postgres error ABORTS the row pass —
/// `Err`, nothing deleted — never an empty "nothing stale" answer.
///
/// Mutation killed: swallow the error into `Ok((0, vec![]))` and this
/// fails; a caller that then ran the byte scan would treat every object
/// as rowless and delete the world.
#[tokio::test]
async fn a_database_error_aborts_the_row_pass_with_nothing_deleted() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let fa = seed_and_seal(&h, "rerr", "build", "a1").await;
    backdate(&h.pg.pool, &fa, true, true, false).await;

    // A second pool onto the same database, closed — every acquire fails.
    let url = swap_db(&h.pg.admin_url, &h.pg.dbname);
    let dead_pool = sqlx::PgPool::connect(&url).await.expect("second pool");
    dead_pool.close().await;
    let result = reclaim_stale_staging_once(&dead_pool).await;
    assert!(
        result.is_err(),
        "a pool that cannot answer must abort the pass"
    );
    let (packs, members) = pack_rows_of(&h.pg.pool, &fa).await;
    assert!(
        packs > 0 && members > 0,
        "and the stale rows must still be there — fail-closed deleted nothing"
    );
}

/// Plant one raw object under `packs/` in the harness's cold store; `old`
/// backdates its mtime past the staleness bound (the local cold store's
/// `modified_ms` is the file's mtime).
async fn plant_pack_object(h: &DepotHarness, key: &str, old: bool) {
    h.cold
        .put(key, b"not a real pack, just bytes".to_vec())
        .await
        .expect("plant object");
    if old {
        backdate_pack_object(h, key);
    }
}

fn backdate_pack_object(h: &DepotHarness, key: &str) {
    filetime::set_file_mtime(
        h.tmp.path().join("cold").join(key),
        filetime::FileTime::from_unix_time(1_000_000_000, 0), // 2001 — ancient
    )
    .expect("backdate object mtime");
}

async fn cold_has(h: &DepotHarness, key: &str) -> bool {
    h.cold
        .list_objects("packs/")
        .await
        .expect("list packs/")
        .iter()
        .any(|o| o.key == key)
}

/// The orphan BYTE scan's whole verdict table (git-bug ad79c90, slice 2),
/// over one population and two scans:
///
/// - old + rowless             → kept on the FIRST look (first-seen-rowless
///   map), deleted on the SECOND
/// - old + a commit pack without a row → same lifecycle (a succeeded drain
///   always has a `kind='commit'` row, so rowless-old = pre-record crash)
/// - young + rowless           → kept, both looks
/// - old + ROWED               → kept forever (the stop line: any row,
///   committed or staged, makes bytes untouchable here)
/// - old + rowless under a fence with FRESH staging → kept (a live fence
///   whose one seal failed to stage must not lose the object)
///
/// Mutations killed: drop the pending map and the first scan deletes;
/// drop the rowed lookup and the rowed object dies; drop the quiet-fence
/// arm and the live fence's object dies; invert the age filter and the
/// young object dies.
#[tokio::test]
async fn the_byte_scan_deletes_old_rowless_objects_only_on_the_second_look() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.pg.pool;

    let orphan = format!("packs/{}/dead-000001.pack", "1".repeat(64));
    let orphan_commit = format!(
        "packs/{}/commit-00000000000040008000000000000002.pack",
        "2".repeat(64)
    );
    let young = format!("packs/{}/young-000001.pack", "3".repeat(64));
    let rowed = format!("packs/{}/rowed-000001.pack", "4".repeat(64));
    plant_pack_object(&h, &orphan, true).await;
    plant_pack_object(&h, &orphan_commit, true).await;
    plant_pack_object(&h, &young, false).await;
    plant_pack_object(&h, &rowed, true).await;
    // The rowed object's row: committed, ancient — age must not matter.
    sqlx::query(
        "INSERT INTO depot_packs (pack_key, fence_key, kind, created_at, bytes, committed) \
             VALUES ($1, $2, 'body', 0, 27, TRUE)",
    )
    .bind(&rowed)
    .bind("4".repeat(64))
    .execute(db)
    .await
    .expect("the rowed object's row");
    // The live fence: real fresh staging, plus one old rowless object of
    // its own (a seal whose row staging failed).
    let live_fence = seed_and_seal(&h, "rlive", "build", "a1").await;
    let live_orphan = format!("packs/{live_fence}/lost-000001.pack");
    plant_pack_object(&h, &live_orphan, true).await;

    let skip = HashSet::new();
    let mut pending = HashSet::new();

    let (deleted, _) = reclaim_orphan_packs_once(&h.state.db, &h.state.cold, &skip, &mut pending)
        .await
        .expect("first scan");
    assert_eq!(
        deleted, 0,
        "the FIRST look at a rowless object never deletes"
    );
    assert!(pending.contains(&orphan) && pending.contains(&orphan_commit));
    assert!(
        !pending.contains(&young) && !pending.contains(&rowed),
        "young and rowed objects are not pending-rowless"
    );
    assert!(
        !pending.contains(&live_orphan),
        "a live fence's object is not pending-rowless"
    );

    let (deleted, bytes) =
        reclaim_orphan_packs_once(&h.state.db, &h.state.cold, &skip, &mut pending)
            .await
            .expect("second scan");
    assert_eq!(deleted, 2, "the second look deletes both true orphans");
    assert!(bytes > 0, "and reports their bytes");
    assert!(!cold_has(&h, &orphan).await, "the orphan body pack is gone");
    assert!(
        !cold_has(&h, &orphan_commit).await,
        "the commit pack without a row is gone"
    );
    assert!(cold_has(&h, &young).await, "young rowless bytes stay");
    assert!(
        cold_has(&h, &rowed).await,
        "rowed bytes are untouchable at any age"
    );
    assert!(
        cold_has(&h, &live_orphan).await,
        "a live fence keeps its rowless object"
    );

    // Fail-closed: with a database that cannot answer, the scan is an
    // Err and deletes nothing — even for an object it has already seen
    // rowless twice.
    let survivor = format!("packs/{}/survivor-000001.pack", "5".repeat(64));
    plant_pack_object(&h, &survivor, true).await;
    pending.insert(survivor.clone());
    let url = swap_db(&h.pg.admin_url, &h.pg.dbname);
    let dead_pool = sqlx::PgPool::connect(&url).await.expect("second pool");
    dead_pool.close().await;
    let result = reclaim_orphan_packs_once(&dead_pool, &h.state.cold, &skip, &mut pending).await;
    assert!(result.is_err(), "no database answer must skip the scan");
    assert!(cold_has(&h, &survivor).await, "and delete nothing");
}

/// The skip set is the cadence guarantee (git-bug ad79c90): a pack whose
/// ROWS died in this pass keeps its BYTES through this pass (skip set)
/// AND the next (first-seen-rowless map) — deleted only on the scan
/// after that. Three passes, wired exactly as `pack_reclaim_pass` wires
/// them.
///
/// Mutation killed: feed the byte scan an empty skip set and the bytes
/// die one cadence early (the second pass's deletion count trips).
#[tokio::test]
async fn a_row_pass_deletion_keeps_its_bytes_for_a_full_cadence() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.pg.pool;

    let fa = seed_and_seal(&h, "rcad", "build", "a1").await;
    backdate(db, &fa, true, true, false).await;
    // The sealed pack's object is fresh on disk; make it old so ONLY the
    // skip set and the pending map are keeping it alive.
    let (member_rows, keys) = reclaim_stale_staging_once(&h.state.db)
        .await
        .expect("row pass");
    assert!(
        member_rows > 0 && keys.len() == 1,
        "A's staging died: {keys:?}"
    );
    let pack_object = keys[0].clone();
    assert!(
        cold_has(&h, &pack_object).await,
        "the sealed pack object exists"
    );
    backdate_pack_object(&h, &pack_object);

    // Pass 1 (same pass as the row deletions): the skip set protects.
    let skip: HashSet<String> = keys.into_iter().collect();
    let mut pending = HashSet::new();
    let (deleted, _) = reclaim_orphan_packs_once(&h.state.db, &h.state.cold, &skip, &mut pending)
        .await
        .expect("scan 1");
    assert_eq!(deleted, 0);
    assert!(
        cold_has(&h, &pack_object).await,
        "skip-set bytes survive their pass"
    );
    assert!(
        !pending.contains(&pack_object),
        "a skipped object is not even observed rowless yet"
    );

    // Pass 2: skip set empty (fresh pass), first rowless observation.
    let (deleted, _) =
        reclaim_orphan_packs_once(&h.state.db, &h.state.cold, &HashSet::new(), &mut pending)
            .await
            .expect("scan 2");
    assert_eq!(deleted, 0);
    assert!(
        cold_has(&h, &pack_object).await,
        "first-seen bytes survive one more pass"
    );

    // Pass 3: second consecutive rowless observation — now it goes.
    let (deleted, _) =
        reclaim_orphan_packs_once(&h.state.db, &h.state.cold, &HashSet::new(), &mut pending)
            .await
            .expect("scan 3");
    assert_eq!(deleted, 1);
    assert!(
        !cold_has(&h, &pack_object).await,
        "reclaimed two full cadences after its rows"
    );
}

/// Every object under one fence's `packs/` prefix, sorted.
async fn fence_objects(h: &DepotHarness, fence_key: &str) -> Vec<String> {
    let mut keys: Vec<String> = h
        .cold
        .list_objects(&format!("packs/{fence_key}/"))
        .await
        .expect("list the fence's packs")
        .into_iter()
        .map(|o| o.key)
        .collect();
    keys.sort();
    keys
}

/// A drain re-driven after its fence's success record (git-bug 10502a1,
/// found by chaos I10 in `depot-down`): the re-drive's PUTs fill a NEW pack
/// session (the first one ended with the record), its POST answers 409, and
/// the linger ticker seals the session afterwards. That pack must leave
/// nothing behind: no staged row (no record transaction can ever flip it,
/// and the row pass protects success-recorded fences), no object, and no
/// place in the session's `sealed` list (a commit pack must not name it).
///
/// Mutations killed: drop the record check in `stage_pack_rows` and an
/// uncommitted row appears; skip the delete and the bucket holds one more
/// object; push the refused pack into `sealed` and the last assert fails.
#[tokio::test]
async fn a_pack_sealed_after_its_fence_has_a_success_record_leaves_nothing() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.pg.pool;
    let token = h.step_token("rre", "build", "a1");
    let root = seed_fenced_snapshot(&h, &token).await;
    let (status, body) = h
        .call_as(&token, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the first drain must succeed: {body}"
    );
    let key = fence_key(&Fence {
        run: "rre".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    let rows_before = pack_rows_of(db, &key).await;
    let objects_before = fence_objects(&h, &key).await;

    // The re-drive: the same snapshot PUT again under the same fence, then
    // the seal the linger ticker would run.
    seed_fenced_snapshot(&h, &token).await;
    let session = pack_session(&h.state, &key);
    let mut guard = session.lock().await;
    assert!(
        guard.open.is_some(),
        "precondition: the re-drive's PUTs opened a new pack"
    );
    guard.seal_open().await.expect("the seal itself succeeds");

    let staged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM depot_packs WHERE fence_key = $1 AND NOT committed",
    )
    .bind(&key)
    .fetch_one(db)
    .await
    .expect("count staged rows");
    assert_eq!(staged, 0, "no uncommitted row under a success record");
    assert_eq!(
        pack_rows_of(db, &key).await,
        rows_before,
        "the committed rows are untouched"
    );
    assert_eq!(
        fence_objects(&h, &key).await,
        objects_before,
        "the refused pack's object is deleted; the committed ones stay"
    );
    assert!(
        guard.sealed.is_empty(),
        "no commit pack may name the refused pack"
    );
}

/// Wait until `task` either finishes or waits on an advisory lock in this
/// test's database. Answers whether it waited. Polls `pg_locks` rather than
/// sleeping, so the answer does not depend on how fast the task runs.
async fn waits_on_an_advisory_lock<T>(
    db: &sqlx::PgPool,
    task: &tokio::task::JoinHandle<T>,
) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if task.is_finished() {
            return false;
        }
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
             WHERE d.datname = current_database() AND l.locktype = 'advisory' \
               AND NOT l.granted",
        )
        .fetch_one(db)
        .await
        .expect("read pg_locks");
        if waiting > 0 {
            return true;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the task neither finished nor waited on a lock within 30 s"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// The fence commit lock orders seal-time staging against the record
/// transaction's commit flip (git-bug 10502a1), from both sides. A raw
/// transaction holds the lock and plays the other side:
///
/// - staging side: the holder writes a success record. The seal must wait
///   for it, then see the record and stage nothing.
/// - record side: the holder stages an uncommitted pack row. The record
///   POST must wait for it, then flip it committed.
///
/// Mutations killed: drop the lock from `stage_pack_rows` and the seal
/// stages without waiting (an uncommitted row under the record); drop it
/// from `insert_pack_rows` and the POST commits without waiting, its flip
/// blind to the held row, which then commits uncommitted.
#[tokio::test(flavor = "multi_thread")]
async fn the_fence_commit_lock_orders_staging_against_the_commit_flip() {
    use tower::ServiceExt;

    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.pg.pool;
    let lock_key = |key: &str| format!("depot_fence_commit:{key}");
    let staged_rows = move |key: String| async move {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM depot_packs WHERE fence_key = $1 AND NOT committed",
        )
        .bind(key)
        .fetch_one(db)
        .await
        .expect("count staged rows")
    };

    // Staging side.
    let ta = h.step_token("rla", "build", "a1");
    let root_a = seed_fenced_snapshot(&h, &ta).await;
    let ka = fence_key(&Fence {
        run: "rla".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    let mut holder = db.begin().await.expect("begin the holder");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key(&ka))
        .execute(&mut *holder)
        .await
        .expect("take the fence lock");
    sqlx::query(
        "INSERT INTO depot_drain_records \
             (fence_key, run, step, attempt, version, posted_at, record) \
         VALUES ($1, 'rla', 'build', 'a1', 1, EXTRACT(EPOCH FROM now())::bigint, $2)",
    )
    .bind(&ka)
    .bind(drain_record_body(&root_a))
    .execute(&mut *holder)
    .await
    .expect("write the success record");
    let session = pack_session(&h.state, &ka);
    let seal = tokio::spawn(async move { session.lock().await.seal_open().await });
    let waited = waits_on_an_advisory_lock(db, &seal).await;
    holder.commit().await.expect("commit the record");
    seal.await
        .expect("the seal task")
        .expect("a refused staging is not a seal failure");
    assert!(waited, "the seal must wait for the fence lock");
    assert_eq!(
        staged_rows(ka.clone()).await,
        0,
        "the seal saw the record and staged nothing"
    );
    assert!(
        fence_objects(&h, &ka).await.is_empty(),
        "the refused pack's object is deleted"
    );

    // Record side.
    let tb = h.step_token("rlb", "build", "a1");
    let root_b = seed_fenced_snapshot(&h, &tb).await;
    let kb = fence_key(&Fence {
        run: "rlb".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    // Sealed up front, so the POST's own seal has nothing to stage and the
    // only place it can take the lock is the commit flip.
    pack_session(&h.state, &kb)
        .lock()
        .await
        .seal_open()
        .await
        .expect("seal the drain's pack");
    let mut holder = db.begin().await.expect("begin the holder");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key(&kb))
        .execute(&mut *holder)
        .await
        .expect("take the fence lock");
    sqlx::query(
        "INSERT INTO depot_packs (pack_key, fence_key, kind, created_at, bytes) \
         VALUES ($1, $2, 'body', EXTRACT(EPOCH FROM now())::bigint, 0)",
    )
    .bind(format!("packs/{kb}/held-000001.pack"))
    .bind(&kb)
    .execute(&mut *holder)
    .await
    .expect("stage a pack row");
    let state = h.state.clone();
    let body = serde_json::to_vec(&drain_record_body(&root_b)).expect("body");
    let post = tokio::spawn(async move {
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/drains")
            .header(WORKSPACE_TOKEN_HEADER, &tb)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body))
            .expect("request");
        build_router(state)
            .oneshot(request)
            .await
            .expect("response")
            .status()
    });
    let waited = waits_on_an_advisory_lock(db, &post).await;
    holder.commit().await.expect("commit the staged row");
    assert_eq!(post.await.expect("the POST task"), StatusCode::OK);
    assert!(
        waited,
        "the record transaction must wait for the fence lock"
    );
    assert_eq!(
        staged_rows(kb.clone()).await,
        0,
        "the commit flip saw the held row and committed it"
    );
}
