//! Committed-fence retention expiry (git-bug 6499fb1).

mod early;
mod modes;
mod snapshots;

use std::collections::HashSet;

use axum::http::StatusCode;

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage::{BlobHash, ObjectStore, TreeEntry, TreeTarget};

use crate::depot::workspaced::have::{claim_closure, Claim};
use crate::depot::workspaced::*;
use crate::depot::workspaced::{fence_key, hash_hex};

use crate::depot::workspaced::tests::drain::{drain_record_body, seed_fenced_snapshot};
use crate::depot::workspaced::tests::reclaim::pack_rows_of;
use crate::depot::workspaced::tests::DepotHarness;

// -----------------------------------------------------------------------
// git-bug 6499fb1 — committed-fence retention expiry (crate::depot::depot_expiry)
// -----------------------------------------------------------------------

/// The expiry tests' TTL source: a profile-less registry over flat
/// pack = workspace = 1000s, so "past TTL" is a run backdated an hour
/// and "fresh" is one backdated a minute.
pub(super) fn expiry_ttls() -> crate::depot::depot_expiry::RetentionRegistry {
    crate::depot::depot_expiry::RetentionRegistry::flat(crate::depot::depot_expiry::ExpiryTtls {
        pack_ttl_secs: 1000,
        workspace_ttl_secs: 1000,
    })
}

/// Run one expiry pass to a VERDICT. [`crate::depot::depot_expiry::ExpiryPass::
/// LockBusy`] is retried (bounded, yielding — never sleeping): busy means
/// "some other session is mid-pass", which a fully parallel suite may
/// produce, and a test must never read it as "ran and found nothing" —
/// that distinction existing at all is what this helper leans on.
pub(super) async fn expire_now(
    db: &sqlx::PgPool,
    registry: &crate::depot::depot_expiry::RetentionRegistry,
) -> u32 {
    for _ in 0..10_000 {
        match crate::depot::depot_expiry::expire_committed_fences_once(
            db,
            registry,
            crate::depot::depot_expiry::EXPIRY_BATCH,
        )
        .await
        .expect("expiry pass")
        {
            crate::depot::depot_expiry::ExpiryPass::Ran { expired } => return expired,
            crate::depot::depot_expiry::ExpiryPass::LockBusy => tokio::task::yield_now().await,
        }
    }
    panic!("the expiry pass lock stayed busy across 10k attempts — find the holder");
}

/// Insert one `runs` row the candidate query can join — status and
/// `updated_at` (MILLIS, `age_secs` ago), optionally pinned, `created_at`
/// defaulting to `updated_at` (post-epoch unless backdated separately). A
/// row `runs_of_one_org` already put there keeps its Org. The drain records
/// the Run has by now age with it: one is posted before its Run ends.
pub(super) async fn seed_run(
    db: &sqlx::PgPool,
    id: &str,
    status: &str,
    age_secs: i64,
    pinned: bool,
) {
    let updated_ms = (now_secs() - age_secs) * 1000;
    sqlx::query(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, \
                               updated_at, snapshots_pinned_at) \
             VALUES ($1, $2, 2, 1, $3, $3, $4) \
             ON CONFLICT (id) DO UPDATE SET status = $2, created_at = $3, updated_at = $3, \
                 snapshots_pinned_at = $4",
    )
    .bind(id)
    .bind(status)
    .bind(updated_ms)
    .bind(pinned.then_some(updated_ms))
    .execute(db)
    .await
    .expect("seed run");
    sqlx::query("UPDATE depot_drain_records SET posted_at = LEAST(posted_at, $2) WHERE run = $1")
        .bind(id)
        .bind(updated_ms / 1000)
        .execute(db)
        .await
        .expect("age the run's drain records");
}

/// One full SUCCESS drain of per-test content (`salt` keeps fences from
/// deduping against each other's committed packs — a shared blob would
/// record a borrow edge and change what a test is testing). Answers the
/// fence key.
pub(super) async fn expiry_drain(h: &DepotHarness, run: &str, salt: &str) -> String {
    let token = h.step_token(run, "build", "a1");
    let blob = format!("expiry content {salt}").into_bytes();
    let blob_hash = hash_hex(&blob);
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "out.txt",
        TreeTarget::Blob(BlobHash(blob_hash.clone())),
    )])
    .expect("canonical tree");
    let (status, body) = h
        .put_raw_as(&token, &format!("/v1/cas/blobs/{blob_hash}"), blob)
        .await;
    assert!(status.is_success(), "expiry seed blob: {body}");
    let (status, body) = h
        .put_raw_as(
            &token,
            &format!("/v1/cas/trees/{}", tree_hash.0),
            tree_bytes,
        )
        .await;
    assert!(status.is_success(), "expiry seed tree: {body}");
    let (status, body) = h
        .call_as(
            &token,
            "POST",
            "/v1/drains",
            Some(drain_record_body(&tree_hash.0)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "expiry drain must succeed: {body}");
    fence_key(&Fence {
        run: run.into(),
        step: "build".into(),
        attempt: "a1".into(),
    })
}

/// How many rows each of the four families holds for one fence.
pub(super) async fn expiry_rows_of(db: &sqlx::PgPool, fence: &str) -> (i64, i64, i64, i64) {
    let (packs, members) = pack_rows_of(db, fence).await;
    let records: i64 =
        sqlx::query_scalar("SELECT count(*) FROM depot_drain_records WHERE fence_key = $1")
            .bind(fence)
            .fetch_one(db)
            .await
            .expect("count records");
    let borrows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM depot_fence_borrows WHERE borrower_fence = $1")
            .bind(fence)
            .fetch_one(db)
            .await
            .expect("count borrows");
    (packs, members, records, borrows)
}

/// The recorded arm over a mixed population: ONE pass deletes exactly the
/// terminal + past-TTL + unpinned + unborrowed fence — all four row
/// families — and NEVER the bucket's bytes (pointers only; the rowless
/// reclaimer owns the bytes, a cadence later). A non-terminal run, a
/// fresh terminal run, and a pinned run each keep their fences.
///
/// Mutations killed: drop the terminal filter and the running run's fence
/// goes; compare `updated_at` against a seconds cutoff and the fresh
/// fence goes; drop the pin disjunct and the pinned fence goes; delete
/// bytes anywhere and the bucket count drops.
#[tokio::test]
async fn expiry_deletes_exactly_the_terminal_past_ttl_unpinned_fence_and_no_bytes() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    let fa = expiry_drain(&h, "xa", "a").await; // terminal, old → expires
    let fb = expiry_drain(&h, "xb", "b").await; // running → survives
    let fc = expiry_drain(&h, "xc", "c").await; // terminal, fresh → survives
    let fd = expiry_drain(&h, "xd", "d").await; // terminal, old, PINNED → survives
    seed_run(db, "xa", "succeeded", 3600, false).await;
    seed_run(db, "xb", "running", 3600, false).await;
    seed_run(db, "xc", "failed", 60, false).await;
    seed_run(db, "xd", "cancelled", 3600, true).await;

    let bucket_before = h
        .cold
        .list_objects("packs/")
        .await
        .expect("list packs")
        .len();
    assert!(
        bucket_before > 0,
        "the drains left pack bytes in the bucket"
    );

    let expired = expire_now(db, &expiry_ttls()).await;
    assert_eq!(expired, 1, "exactly the one eligible fence expires");

    assert_eq!(
        expiry_rows_of(db, &fa).await,
        (0, 0, 0, 0),
        "the victim's four row families are gone"
    );
    for (fence, why) in [
        (&fb, "non-terminal run"),
        (&fc, "within TTL"),
        (&fd, "pinned — the pin wins"),
    ] {
        let (packs, _, records, _) = expiry_rows_of(db, fence).await;
        assert!(
            packs > 0 && records > 0,
            "fence with {why} must survive the pass"
        );
    }
    let bucket_after = h
        .cold
        .list_objects("packs/")
        .await
        .expect("list packs")
        .len();
    assert_eq!(
        bucket_after, bucket_before,
        "expiry deletes POINTERS only — the bytes are the rowless reclaimer's"
    );
}

/// The borrow gate and the transitive free (the deletion contract's
/// core): a victim with a live borrower is SKIPPED; once the borrower
/// fence itself expires (taking its record and its outbound edges with
/// it), the next pass collects the owner.
///
/// Mutations killed: drop BOTH borrower checks — the advisory nomination
/// prefilter (git-bug 5cde838) and the victim transaction's authoritative
/// re-check — and pass 1 unbacks B's committed evidence (each alone is
/// pinned by its own test: the prefilter by `a_window_of_borrowed_
/// blockers_cannot_starve_a_victim_behind_them`, the in-txn check by
/// `a_borrower_arriving_inside_the_victim_txn_is_caught_and_counted`);
/// forget to delete the expiring fence's OUTBOUND edges and A starves
/// forever behind a dead borrower.
#[tokio::test]
async fn a_borrowed_victim_survives_until_its_borrower_expires() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["ba", "bb"]).await;
    let db = &h.state.db;

    // A owns; B publishes the same root having PUT only the tree — its
    // blob dedups against A's committed pack, recording the (B, A) edge.
    let ta = h.step_token("ba", "build", "a1");
    let root = seed_fenced_snapshot(&h, &ta).await;
    let (status, body) = h
        .call_as(&ta, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "A's drain: {body}");
    let fa = fence_key(&Fence {
        run: "ba".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });

    let tb = h.step_token("bb", "build", "a1");
    let blob_hash = hash_hex(b"drained output");
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "result.txt",
        TreeTarget::Blob(BlobHash(blob_hash)),
    )])
    .expect("canonical tree");
    let (status, body) = h
        .put_raw_as(&tb, &format!("/v1/cas/trees/{}", tree_hash.0), tree_bytes)
        .await;
    assert!(status.is_success(), "B's tree PUT: {body}");
    let (status, body) = h
        .call_as(&tb, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "B's deduping drain: {body}");
    let fb = fence_key(&Fence {
        run: "bb".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });

    // Both runs terminal and past TTL: A is gated only by B's liveness.
    seed_run(db, "ba", "succeeded", 3600, false).await;
    seed_run(db, "bb", "succeeded", 3600, false).await;
    // Candidate order is by posted_at: put A FIRST, so pass 1 proves the
    // borrower prefilter (git-bug 5cde838) keeps the borrowed owner out
    // of the window even from the window's front — B still expires.
    sqlx::query("UPDATE depot_drain_records SET posted_at = posted_at - 10 WHERE fence_key = $1")
        .bind(&fa)
        .execute(db)
        .await
        .expect("order the candidates");

    let pass1 = expire_now(db, &expiry_ttls()).await;
    assert_eq!(pass1, 1, "pass 1 expires only the borrower B");
    let (packs_a, _, records_a, _) = expiry_rows_of(db, &fa).await;
    assert!(
        packs_a > 0 && records_a > 0,
        "A survives pass 1 — B's record still anchors the edge"
    );
    assert_eq!(
        expiry_rows_of(db, &fb).await,
        (0, 0, 0, 0),
        "B (unborrowed) expired, its outbound edges deleted with it"
    );

    let pass2 = expire_now(db, &expiry_ttls()).await;
    assert_eq!(pass2, 1, "pass 2 collects the transitively-freed owner");
    assert_eq!(expiry_rows_of(db, &fa).await, (0, 0, 0, 0), "A is gone");
}

/// The pre-epoch reachability floor, scoped exactly (the 2026-08-26
/// amendment): while ANY pre-epoch run is still reachable (here: pinned),
/// a PRE-epoch victim is untouchable even though its own run is terminal,
/// past TTL and unpinned — but a POST-epoch victim expires in the same
/// pass, on its (recorded) edges alone. Draining the floor frees the
/// pre-epoch victim on the next pass.
#[tokio::test]
async fn the_reachability_floor_gates_pre_epoch_victims_only() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM depot_borrow_tracking_epoch")
        .fetch_one(db)
        .await
        .expect("epoch");

    // The pre-epoch victim: packs backdated below the epoch.
    let f_pre = expiry_drain(&h, "fpre", "pre").await;
    sqlx::query("UPDATE depot_packs SET created_at = $2 WHERE fence_key = $1")
        .bind(&f_pre)
        .bind(epoch - 5000)
        .execute(db)
        .await
        .expect("backdate packs below the epoch");
    seed_run(db, "fpre", "succeeded", 3600, false).await;

    // The post-epoch victim.
    let f_post = expiry_drain(&h, "fpost", "post").await;
    seed_run(db, "fpost", "succeeded", 3600, false).await;

    // What holds the floor: a PINNED pre-epoch run (terminal and ancient,
    // so the pin is the only reachability disjunct keeping it).
    seed_run(db, "fhold", "succeeded", 30 * 24 * 3600, true).await;
    sqlx::query("UPDATE runs SET created_at = $1 WHERE id = 'fhold'")
        .bind((epoch - 5000) * 1000)
        .execute(db)
        .await
        .expect("make the holder pre-epoch");

    let pass1 = expire_now(db, &expiry_ttls()).await;
    assert_eq!(
        pass1, 1,
        "the post-epoch victim expires with the floor still up"
    );
    assert_eq!(expiry_rows_of(db, &f_post).await, (0, 0, 0, 0));
    let (packs_pre, _, records_pre, _) = expiry_rows_of(db, &f_pre).await;
    assert!(
        packs_pre > 0 && records_pre > 0,
        "the pre-epoch victim is held by the floor — a pre-epoch run could \
             still silently borrow from it"
    );

    // Drain the floor: unpin the holder.
    sqlx::query("UPDATE runs SET snapshots_pinned_at = NULL WHERE id = 'fhold'")
        .execute(db)
        .await
        .expect("unpin the holder");
    let pass2 = expire_now(db, &expiry_ttls()).await;
    assert_eq!(pass2, 1, "the floor drained; the pre-epoch victim expires");
    assert_eq!(expiry_rows_of(db, &f_pre).await, (0, 0, 0, 0));
}

/// The committed-recordless arm rides the SAME floor (audit A3, folded):
/// committed pre-epoch packs whose record was residue-swept are held
/// while the floor is up, and collected — through the same per-victim
/// borrower-checked transaction — once it drains.
#[tokio::test]
async fn the_recordless_arm_waits_for_the_same_floor_then_frees() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM depot_borrow_tracking_epoch")
        .fetch_one(db)
        .await
        .expect("epoch");

    // A committed fence whose record the (pre-epoch) residue sweep took.
    let f = expiry_drain(&h, "rl", "recordless").await;
    sqlx::query("UPDATE depot_packs SET created_at = $2 WHERE fence_key = $1")
        .bind(&f)
        .bind(epoch - 5000)
        .execute(db)
        .await
        .expect("backdate packs below the epoch");
    sqlx::query("DELETE FROM depot_drain_records WHERE fence_key = $1")
        .bind(&f)
        .execute(db)
        .await
        .expect("sweep the record, pre-epoch style");

    // Floor held: a non-terminal pre-epoch run.
    seed_run(db, "rlhold", "running", 3600, false).await;
    sqlx::query("UPDATE runs SET created_at = $1 WHERE id = 'rlhold'")
        .bind((epoch - 5000) * 1000)
        .execute(db)
        .await
        .expect("make the holder pre-epoch");

    let pass1 = expire_now(db, &expiry_ttls()).await;
    assert_eq!(
        pass1, 0,
        "the recordless arm never runs while the floor holds"
    );
    let (packs, members) = pack_rows_of(db, &f).await;
    assert!(packs > 0 && members > 0, "the recordless fence survives");

    // Drain the floor: the holder finishes and ages out.
    sqlx::query("UPDATE runs SET status = 'succeeded', updated_at = $1 WHERE id = 'rlhold'")
        .bind((now_secs() - 3600) * 1000)
        .execute(db)
        .await
        .expect("terminate and age the holder");

    let pass2 = expire_now(db, &expiry_ttls()).await;
    assert_eq!(pass2, 1, "the floor drained; the recordless debris goes");
    assert_eq!(pack_rows_of(db, &f).await, (0, 0), "packs and members gone");
}

/// The in-transaction re-read (audit A2): a rerun that flips the run
/// non-terminal between nomination and the victim transaction is CAUGHT —
/// the constructed interleaving, via the test hook that runs SQL inside
/// the victim transaction right after its FOR UPDATE. With the flip in
/// place the fence survives; without it, the same fence expires.
#[tokio::test]
async fn the_in_txn_re_read_catches_a_rerun_flipping_the_run_non_terminal() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    let f = expiry_drain(&h, "rrf", "reread").await;
    seed_run(db, "rrf", "succeeded", 3600, false).await;

    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = Some((
        f.clone(),
        "UPDATE runs SET status = 'running' WHERE id = 'rrf'".to_string(),
    ));
    let expired = expire_now(db, &expiry_ttls()).await;
    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = None;
    assert_eq!(
        expired, 0,
        "the re-read must see the rerun's flip and refuse the deletion"
    );
    let (packs, _, records, _) = expiry_rows_of(db, &f).await;
    assert!(
        packs > 0 && records > 0,
        "every row family survives the skip"
    );

    // The skip rolled the (injected) flip back with the transaction, so
    // the same fence is still nominable — and without the hook it goes.
    let expired = expire_now(db, &expiry_ttls()).await;
    assert_eq!(expired, 1);
    assert_eq!(expiry_rows_of(db, &f).await, (0, 0, 0, 0));
}

/// A deadlock (SQLSTATE 40P01) in ANY victim transaction aborts the WHOLE
/// pass — nothing deleted, next cadence retries. Constructed with the
/// same hook: a real Postgres `RAISE ... ERRCODE = '40P01'` inside the
/// first victim's transaction, with a second eligible victim behind it
/// that must NOT be processed.
#[tokio::test]
async fn a_deadlock_aborts_the_whole_pass_and_deletes_nothing() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    let f1 = expiry_drain(&h, "dl1", "dead1").await;
    let f2 = expiry_drain(&h, "dl2", "dead2").await;
    seed_run(db, "dl1", "succeeded", 3600, false).await;
    seed_run(db, "dl2", "succeeded", 3600, false).await;
    // Deterministic order: f1 nominates first.
    sqlx::query("UPDATE depot_drain_records SET posted_at = posted_at - 10 WHERE fence_key = $1")
        .bind(&f1)
        .execute(db)
        .await
        .expect("order the candidates");

    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = Some((
        f1.clone(),
        "DO $$ BEGIN RAISE EXCEPTION 'constructed deadlock' USING ERRCODE = '40P01'; \
             END $$"
            .to_string(),
    ));
    let expired = expire_now(db, &expiry_ttls()).await;
    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = None;
    assert_eq!(expired, 0, "the pass aborted before deleting anything");
    for fence in [&f1, &f2] {
        let (packs, _, records, _) = expiry_rows_of(db, fence).await;
        assert!(
            packs > 0 && records > 0,
            "no fence lost a row to the aborted pass"
        );
    }
}

/// Postgres refuses the first victim's transaction with an error that is that
/// victim's own. It keeps its rows, the fence behind it goes, and the pass
/// still answers with the error. It may delete one, so the third stays.
///
/// Mutations killed: the pass ends at the first error. The next one nominates
/// the same fence first, so nothing behind it would ever go. The same happens
/// when a limit of one nominates one (red team D2), and with no limit the third
/// goes too.
#[tokio::test]
async fn a_victim_that_fails_does_not_hold_up_those_behind_it() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let first = expiry_drain(&h, "vf1", "fails").await;
    let second = expiry_drain(&h, "vf2", "goes").await;
    let third = expiry_drain(&h, "vf3", "waits").await;
    seed_run(db, "vf1", "succeeded", 3600, false).await;
    seed_run(db, "vf2", "succeeded", 3600, false).await;
    seed_run(db, "vf3", "succeeded", 3600, false).await;
    for (fence, by) in [(&first, 20), (&second, 10)] {
        sqlx::query(
            "UPDATE depot_drain_records SET posted_at = posted_at - $2 WHERE fence_key = $1",
        )
        .bind(fence)
        .bind(by)
        .execute(db)
        .await
        .expect("order the candidates");
    }

    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = Some((
        first.clone(),
        "DO $$ BEGIN RAISE EXCEPTION 'this victim only'; END $$".to_string(),
    ));
    let pass =
        crate::depot::depot_expiry::expire_committed_fences_once(db, &expiry_ttls(), 1).await;
    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = None;
    let error = pass.expect_err("the pass reports the failure").to_string();
    assert!(error.contains("this victim only"), "{error}");
    let (packs, _, records, _) = expiry_rows_of(db, &first).await;
    assert!(packs > 0 && records > 0, "the failed victim keeps its rows");
    assert_eq!(expiry_rows_of(db, &second).await, (0, 0, 0, 0));
    assert!(expiry_rows_of(db, &third).await.0 > 0, "one a pass");
}

/// A person pins the Run while the pass runs. The pass does not wait for that
/// transaction, and does not delete: the pin that then commits is kept. Had it
/// rolled back, a later pass would take the fence.
///
/// Mutations killed: the Run read without a lock (the fence goes, and the pin
/// answers for a snapshot that is gone); a lock that waits (the pass never
/// returns here).
#[tokio::test]
async fn a_run_that_is_being_pinned_is_left_for_a_later_pass() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let f = expiry_drain(&h, "pin", "pinning").await;
    seed_run(db, "pin", "succeeded", 3600, false).await;
    let pin = "UPDATE runs SET snapshots_pinned_at = 1 WHERE id = 'pin'";

    let mut tx = db.begin().await.expect("begin the pin");
    sqlx::query(pin).execute(&mut *tx).await.expect("pin");
    let ttls = expiry_ttls();
    let pass = expire_now(db, &ttls);
    let expired = tokio::time::timeout(std::time::Duration::from_secs(20), pass).await;
    assert_eq!(expired.expect("the pass waited for the pin"), 0);
    tx.rollback().await.expect("roll back the pin");
    let (packs, _, records, _) = expiry_rows_of(db, &f).await;
    assert!(packs > 0 && records > 0, "every row is there");

    assert_eq!(expire_now(db, &expiry_ttls()).await, 1);
}

/// The expiry side of the ec294b7 lock protocol, against the REAL pass
/// (the mirror of `the_share_lock_serializes_record_and_expiry_in_both_
/// orders`, which pinned the hand-rolled SQL shape): while a record
/// transaction holds `FOR SHARE OF p` on the victim's packs, the pass
/// BLOCKS at its FOR UPDATE; when the record commits — edge and record
/// atomically — the unblocked borrower re-check sees the just-committed
/// edge and SKIPS the victim.
#[tokio::test]
async fn the_expiry_pass_blocks_on_a_committing_record_and_honours_its_edge() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["iva", "ivb"]).await;
    let db = &h.state.db;

    // The victim: committed owner, terminal old run — fully eligible.
    let ta = h.step_token("iva", "build", "a1");
    let root = seed_fenced_snapshot(&h, &ta).await;
    let (status, body) = h
        .call_as(&ta, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "A's drain: {body}");
    let fa = fence_key(&Fence {
        run: "iva".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    seed_run(db, "iva", "succeeded", 3600, false).await;

    // The record txn claims the closure: share locks, and the edge.
    let trees = HashSet::from([root]);
    let blobs = HashSet::from([hash_hex(b"drained output")]);
    let fb = fence_key(&Fence {
        run: "ivb".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    let mut record_tx = db.begin().await.expect("begin the record txn");
    let claim = claim_closure(&mut record_tx, &fb, "ivb", &trees, &blobs, now_secs())
        .await
        .expect("the claim under share locks");
    assert!(
        matches!(claim, Claim::Stands { own: 0, owners: 1 }),
        "precondition: the closure stands on A's pack"
    );

    // The real pass, spawned: it must BLOCK on the held share locks.
    let pass = {
        let db = db.clone();
        tokio::spawn(async move {
            crate::depot::depot_expiry::expire_committed_fences_once(
                &db,
                &expiry_ttls(),
                crate::depot::depot_expiry::EXPIRY_BATCH,
            )
            .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !pass.is_finished(),
        "the pass must be blocked at FOR UPDATE while the record txn holds \
             FOR SHARE OF p — finishing here means it deleted under a committing record"
    );

    // The record commits with its edge…
    sqlx::query(
        "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             VALUES ($1, 'ivb', 'build', 'a1', 1, $2, '{}'::jsonb)",
    )
    .bind(&fb)
    .bind(now_secs())
    .execute(&mut *record_tx)
    .await
    .expect("persist the borrower's record");
    record_tx.commit().await.expect("commit the record txn");

    // …and the unblocked pass sees the edge and skips the victim. The
    // assertion demands `Ran` — a LockBusy here would mean the pass never
    // took the lock at all, which is exactly what this test must not
    // silently accept.
    let outcome = pass.await.expect("join").expect("the pass completes");
    assert_eq!(
        outcome,
        crate::depot::depot_expiry::ExpiryPass::Ran { expired: 0 },
        "the pass must RUN and the borrower re-check must skip the victim"
    );
    let (packs, _, records, _) = expiry_rows_of(db, &fa).await;
    assert!(packs > 0 && records > 0, "the victim survives intact");
}

/// A registry with profiles for the ADR-0065 s2 tests: `short` (1d packs)
/// and `keep` (the default, 30d packs), over a 1d flat workspace TTL.
fn expiry_profiles() -> crate::depot::depot_expiry::RetentionRegistry {
    let profile =
        |name: &str, default: bool, pack_ttl_days: Option<u32>| scarab_pipeline::RetentionProfile {
            name: name.into(),
            default,
            pack_ttl_days,
            log_ttl_days: None,
            artifact_ttl_days: None,
            workspace_ttl_days: None,
        };
    crate::depot::depot_expiry::RetentionRegistry::new(
        vec![
            profile("short", false, Some(1)),
            profile("keep", true, Some(30)),
        ],
        crate::depot::depot_expiry::ExpiryTtls {
            pack_ttl_secs: 30 * 24 * 3600,
            workspace_ttl_secs: 24 * 3600,
        },
    )
    .expect("a valid test registry")
}

/// Stamp a run's IR with a retention profile NAME — all the expiry pass
/// ever reads from `runs.ir` (`ir->>'retention_profile'`).
async fn set_run_profile(db: &sqlx::PgPool, run: &str, profile: &str) {
    sqlx::query(
        "UPDATE runs SET ir = jsonb_build_object('retention_profile', $2::text) \
             WHERE id = $1",
    )
    .bind(run)
    .bind(profile)
    .execute(db)
    .await
    .expect("stamp the run's retention profile");
}

/// Per-run RetentionProfile resolution changes candidacy (ADR-0065 s2):
/// three same-age terminal runs — one naming `short`, one naming nothing
/// (→ the `keep` default), one naming an UNKNOWN profile (→ warn + the
/// default) — and one pass expires exactly the `short` run's fence.
///
/// Mutations killed: resolve against the name without the default
/// fallback and the unknown-name run's fence goes; bind the flat cutoff
/// in SQL as the verdict (the pre-s2 shape) and the default-profile runs
/// go too.
#[tokio::test]
async fn per_run_retention_profiles_change_candidacy() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    let fa = expiry_drain(&h, "pa", "prof-a").await; // short → expires
    let fb = expiry_drain(&h, "pb", "prof-b").await; // unnamed → keep (30d)
    let fc = expiry_drain(&h, "pc", "prof-c").await; // unknown → keep (30d)
    let two_days = 2 * 24 * 3600;
    seed_run(db, "pa", "succeeded", two_days, false).await;
    seed_run(db, "pb", "succeeded", two_days, false).await;
    seed_run(db, "pc", "succeeded", two_days, false).await;
    set_run_profile(db, "pa", "short").await;
    set_run_profile(db, "pc", "no-such-profile").await;

    let expired = expire_now(db, &expiry_profiles()).await;
    assert_eq!(expired, 1, "only the short-profile run is past ITS TTL");
    assert_eq!(expiry_rows_of(db, &fa).await, (0, 0, 0, 0));
    for (fence, why) in [(&fb, "default profile"), (&fc, "unknown → default")] {
        let (packs, _, records, _) = expiry_rows_of(db, fence).await;
        assert!(
            packs > 0 && records > 0,
            "the {why} run's fence must survive"
        );
    }
}

/// The nomination query passes over records posted within the SHORTEST pack
/// TTL (git-bug 06f4c08), whichever way round the TTLs are: here the default
/// is 1 day and the named profile 30. A Run on the default, 2 days old,
/// expires; a Run on the profile, as old, does not.
///
/// Mutation killed: bound by the longest TTL, or by the profiles without the
/// default, and nothing expires.
#[tokio::test]
async fn a_default_shorter_than_every_profile_still_expires() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let registry = crate::depot::depot_expiry::RetentionRegistry::new(
        vec![scarab_pipeline::RetentionProfile {
            name: "keep".into(),
            default: false,
            pack_ttl_days: Some(30),
            log_ttl_days: None,
            artifact_ttl_days: None,
            workspace_ttl_days: None,
        }],
        crate::depot::depot_expiry::ExpiryTtls {
            pack_ttl_secs: 24 * 3600,
            workspace_ttl_secs: 24 * 3600,
        },
    )
    .expect("a valid test registry");

    let short = expiry_drain(&h, "min-a", "min-a").await;
    let kept = expiry_drain(&h, "min-b", "min-b").await;
    let two_days = 2 * 24 * 3600;
    seed_run(db, "min-a", "succeeded", two_days, false).await;
    seed_run(db, "min-b", "succeeded", two_days, false).await;
    set_run_profile(db, "min-b", "keep").await;

    assert_eq!(expire_now(db, &registry).await, 1);
    assert_eq!(expiry_rows_of(db, &short).await, (0, 0, 0, 0));
    let (packs, _, records, _) = expiry_rows_of(db, &kept).await;
    assert!(packs > 0 && records > 0, "inside its profile's 30 days");
}

/// A record posted after its Run ended (a cancelled Run's Step drained last)
/// expires once the record itself is past the TTL: later than the Run would
/// say, and not never.
#[tokio::test]
async fn a_record_posted_after_its_run_ended_expires_by_its_own_age() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let f = expiry_drain(&h, "late", "late-drain").await;
    seed_run(db, "late", "cancelled", 3600, false).await;
    let post = |age: i64| {
        sqlx::query("UPDATE depot_drain_records SET posted_at = $2 WHERE fence_key = $1")
            .bind(f.clone())
            .bind(now_secs() - age)
            .execute(db)
    };

    post(60).await.expect("a late record");
    assert_eq!(expire_now(db, &expiry_ttls()).await, 0, "kept for now");
    post(3000).await.expect("the record ages");
    assert_eq!(expire_now(db, &expiry_ttls()).await, 1);
    assert_eq!(expiry_rows_of(db, &f).await, (0, 0, 0, 0));
}

/// THE PIN WINS across retention classes (the contract's own words): a
/// short-TTL owner pack borrowed by a long-TTL borrower STAYS — the cost
/// is attribution, not waste; the remedy, if ever measured to matter, is
/// copy-forward compaction later.
#[tokio::test]
async fn a_short_ttl_owner_pinned_by_a_long_ttl_borrower_stays() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["ka", "kb"]).await;
    let db = &h.state.db;

    // Owner A (short TTL, past it) and deduping borrower B (default 30d
    // TTL, well within it) — the cross-class version of the borrow gate.
    let ta = h.step_token("ka", "build", "a1");
    let root = seed_fenced_snapshot(&h, &ta).await;
    let (status, body) = h
        .call_as(&ta, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "A's drain: {body}");
    let fa = fence_key(&Fence {
        run: "ka".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });

    let tb = h.step_token("kb", "build", "a1");
    let blob_hash = hash_hex(b"drained output");
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "result.txt",
        TreeTarget::Blob(BlobHash(blob_hash)),
    )])
    .expect("canonical tree");
    let (status, body) = h
        .put_raw_as(&tb, &format!("/v1/cas/trees/{}", tree_hash.0), tree_bytes)
        .await;
    assert!(status.is_success(), "B's tree PUT: {body}");
    let (status, body) = h
        .call_as(&tb, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "B's deduping drain: {body}");
    let fb = fence_key(&Fence {
        run: "kb".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });

    let two_days = 2 * 24 * 3600;
    seed_run(db, "ka", "succeeded", two_days, false).await;
    seed_run(db, "kb", "succeeded", two_days, false).await;
    set_run_profile(db, "ka", "short").await;

    let expired = expire_now(db, &expiry_profiles()).await;
    assert_eq!(expired, 0, "the borrower's record pins the short-TTL owner");
    for (fence, who) in [(&fa, "owner"), (&fb, "borrower")] {
        let (packs, _, records, _) = expiry_rows_of(db, fence).await;
        assert!(packs > 0 && records > 0, "the {who} must survive");
    }
}

/// The nomination window cannot be STARVED by long-TTL blockers (git-bug
/// a543fef): a full window's worth (`EXPIRY_BATCH` + 20) of OLDER
/// `keep`-profile runs — terminal, past the loose flat bound the pre-fix
/// query nominated under, but well within their own 30d TTL — sits first
/// in `posted_at` order, and ONE genuinely-expired `short`-profile victim
/// sits behind all of them. The pre-fix shape (nominate under the loosest
/// cutoff `ORDER BY posted_at LIMIT 100`, skip in code) re-fetched exactly
/// the blockers every pass, forever, and the victim was never nominated;
/// with the per-profile cutoff resolved into the SQL the blockers are
/// never nominated at all and the victim expires in ONE pass.
///
/// Mutations killed: revert to the loose-bound-plus-code-skip shape and
/// `expired` is 0 here; drop the CASE (bind one flat cutoff as the
/// verdict) and the blockers expire too.
#[tokio::test]
async fn a_window_of_long_ttl_blockers_cannot_starve_a_victim_behind_them() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    // The victim: a real drained fence on the 1d `short` profile, 2 days
    // terminal — genuinely expired under ITS OWN TTL.
    let victim = expiry_drain(&h, "starve-v", "starved-victim").await;
    let two_days = 2 * 24 * 3600;
    seed_run(db, "starve-v", "succeeded", two_days, false).await;
    set_run_profile(db, "starve-v", "short").await;
    let victim_posted: i64 =
        sqlx::query_scalar("SELECT posted_at FROM depot_drain_records WHERE fence_key = $1")
            .bind(&victim)
            .fetch_one(db)
            .await
            .expect("the victim's posted_at");

    // A full window of blockers plus slack — DERIVED from the real batch
    // constant, so a retune retunes this test with it — records posted
    // BEFORE the victim's so they own the whole `ORDER BY posted_at
    // LIMIT <batch>` window: terminal `keep` (30d) runs 2 days old —
    // past the victim's cutoff, inside their own TTL. Rows only:
    // blockers exist to crowd nomination, they need no packs.
    let blocker_count = i64::from(crate::depot::depot_expiry::EXPIRY_BATCH) + 20;
    for i in 0..blocker_count {
        let run = format!("starve-b{i}");
        seed_run(db, &run, "succeeded", two_days, false).await;
        set_run_profile(db, &run, "keep").await;
        sqlx::query(
            "INSERT INTO depot_drain_records \
                     (fence_key, run, step, attempt, version, posted_at, record) \
                 VALUES ($1, $2, 'build', 'a1', 1, $3, '{}'::jsonb)",
        )
        .bind(format!("starve-blocker-fence-{i}"))
        .bind(&run)
        .bind(victim_posted - 10_000 + i)
        .execute(db)
        .await
        .expect("seed a blocker record");
    }

    let expired = expire_now(db, &expiry_profiles()).await;
    assert_eq!(
        expired, 1,
        "the victim behind a full window of long-TTL blockers must expire \
             in ONE pass — 0 here is the starved window, >1 means a blocker \
             expired inside its own profile's TTL"
    );
    assert_eq!(expiry_rows_of(db, &victim).await, (0, 0, 0, 0));
    let blockers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM depot_drain_records \
             WHERE fence_key LIKE 'starve-blocker-fence-%'",
    )
    .fetch_one(db)
    .await
    .expect("count blocker records");
    assert_eq!(
        blockers, blocker_count,
        "every blocker survives, within its own TTL"
    );
}

/// The borrowed-blocker starvation shape (git-bug 5cde838): the per-
/// profile-cutoff fix above still nominated a full window of fences that
/// are past TTL yet pinned by LIVE borrowers — each declined inside its
/// victim transaction, every pass, forever — so a genuinely expired
/// unborrowed victim behind them re-starved exactly the same way. The
/// ADVISORY borrower prefilter (the nomination-side mirror of the
/// authoritative in-txn check, minus the locks) keeps them out of the
/// window: the victim expires in ONE pass, every borrowed blocker
/// survives.
///
/// Mutations killed: drop the prefilter's NOT EXISTS and `expired` is 0
/// here (the window is all blockers, each nominated then declined
/// in-txn). The OTHER direction — weakening the liveness join to
/// edge-alone, stricter than the in-txn authority — is killed by
/// `a_dangling_edge_without_a_borrower_record_does_not_hide_the_owner`,
/// not here: fence expiry deletes the expiring borrower's outbound edges
/// in the same transaction, so every edge THIS test leaves behind has a
/// living record anyway.
#[tokio::test]
async fn a_window_of_borrowed_blockers_cannot_starve_a_victim_behind_them() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    // The victim: a real drained fence, terminal an hour — genuinely past
    // the flat 1000s TTL, borrowed by nobody.
    let victim = expiry_drain(&h, "bstarve-v", "borrow-starved-victim").await;
    seed_run(db, "bstarve-v", "succeeded", 3600, false).await;
    let victim_posted: i64 =
        sqlx::query_scalar("SELECT posted_at FROM depot_drain_records WHERE fence_key = $1")
            .bind(&victim)
            .fetch_one(db)
            .await
            .expect("the victim's posted_at");

    // ONE live borrower anchors every blocker's edge: its drain record
    // lives (the liveness the prefilter and the in-txn check both key
    // on) and its run is non-terminal, so the borrower is never a
    // candidate itself and never stops anchoring mid-test.
    seed_run(db, "bstarve-brw", "running", 60, false).await;
    sqlx::query(
        "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             VALUES ('bstarve-borrower-fence', 'bstarve-brw', 'build', 'a1', 1, $1, '{}'::jsonb)",
    )
    .bind(victim_posted)
    .execute(db)
    .await
    .expect("seed the live borrower's record");

    // A full window of blockers plus slack — DERIVED from the real batch
    // constant, so a retune retunes this test with it — terminal, past
    // TTL, posted BEFORE the victim so they own the whole `ORDER BY
    // posted_at LIMIT <batch>` window, and each pinned by a live
    // borrower edge. Rows only: blockers exist to crowd nomination, they
    // need no packs.
    let blocker_count = i64::from(crate::depot::depot_expiry::EXPIRY_BATCH) + 20;
    for i in 0..blocker_count {
        let run = format!("bstarve-b{i}");
        let fence = format!("bstarve-blocker-fence-{i}");
        seed_run(db, &run, "succeeded", 3600, false).await;
        sqlx::query(
            "INSERT INTO depot_drain_records \
                     (fence_key, run, step, attempt, version, posted_at, record) \
                 VALUES ($1, $2, 'build', 'a1', 1, $3, '{}'::jsonb)",
        )
        .bind(&fence)
        .bind(&run)
        .bind(victim_posted - 10_000 + i)
        .execute(db)
        .await
        .expect("seed a blocker record");
        sqlx::query(
            "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
                 VALUES ('bstarve-borrower-fence', $1, 'bstarve-brw', $2)",
        )
        .bind(&fence)
        .bind(victim_posted)
        .execute(db)
        .await
        .expect("seed the live borrower edge");
    }

    let expired = expire_now(db, &expiry_ttls()).await;
    assert_eq!(
        expired, 1,
        "the victim behind a full window of borrowed blockers must expire \
             in ONE pass — 0 here is the re-starved window (the blockers were \
             nominated and declined in-txn), >1 means a borrowed fence expired"
    );
    assert_eq!(expiry_rows_of(db, &victim).await, (0, 0, 0, 0));
    let blockers: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM depot_drain_records \
             WHERE fence_key LIKE 'bstarve-blocker-fence-%'",
    )
    .fetch_one(db)
    .await
    .expect("count blocker records");
    assert_eq!(blockers, blocker_count, "every borrowed blocker survives");
    let edges: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM depot_fence_borrows \
             WHERE borrower_fence = 'bstarve-borrower-fence'",
    )
    .fetch_one(db)
    .await
    .expect("count borrow edges");
    assert_eq!(edges, blocker_count, "every live borrower edge survives");
}

/// A borrower arriving BETWEEN the advisory prefilter and the victim
/// transaction — the race the prefilter deliberately does not close — is
/// caught by the authoritative in-lock re-check, and the residual
/// decline is VISIBLE on the skipped-candidates counter (git-bug
/// a543fef). Constructed with the in-txn hook: the borrow edge lands
/// right after the victim's FOR UPDATE, anchored by a pre-existing live
/// borrower record the prefilter saw no edge for.
///
/// Mutations killed: drop the in-txn borrower re-check (lean on the
/// prefilter alone) and the late-borrowed fence is unbacked here; drop
/// the `skipped.bump()` on the decline and the counter assertion fails.
#[tokio::test]
async fn a_borrower_arriving_inside_the_victim_txn_is_caught_and_counted() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    let f = expiry_drain(&h, "lbw", "late-borrow").await;
    seed_run(db, "lbw", "succeeded", 3600, false).await;

    // The borrower's record exists BEFORE the pass — but no edge does,
    // so the prefilter nominates f. Non-terminal run: the borrower fence
    // is never itself a candidate.
    seed_run(db, "lbw-b", "running", 60, false).await;
    sqlx::query(
        "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             VALUES ('lbw-borrower-fence', 'lbw-b', 'build', 'a1', 1, $1, '{}'::jsonb)",
    )
    .bind(now_secs())
    .execute(db)
    .await
    .expect("seed the borrower's record");

    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = Some((
        f.clone(),
        format!(
            "INSERT INTO depot_fence_borrows \
                     (borrower_fence, owner_fence, run, created_at) \
                 VALUES ('lbw-borrower-fence', '{f}', 'lbw-b', 0)"
        ),
    ));
    let skipped_before = crate::base::metrics::depot_expiry_skipped_candidates();
    let expired = expire_now(db, &expiry_ttls()).await;
    *crate::depot::depot_expiry::TEST_INJECT_IN_VICTIM_TXN
        .lock()
        .unwrap() = None;
    assert_eq!(
        expired, 0,
        "the in-txn borrower re-check must catch the late edge and refuse \
             the deletion"
    );
    // The decline moved the counter. Not by how much: the counter is
    // process-global and the suite runs in parallel.
    assert!(
        crate::base::metrics::depot_expiry_skipped_candidates() > skipped_before,
        "a nominated-then-borrowed victim must count as a skipped candidate"
    );
    let (packs, _, records, _) = expiry_rows_of(db, &f).await;
    assert!(
        packs > 0 && records > 0,
        "every row family survives the skip"
    );

    // The skip rolled the (injected) edge back with the transaction, so
    // the same fence is still nominable — and without the hook it goes.
    let expired = expire_now(db, &expiry_ttls()).await;
    assert_eq!(expired, 1);
    assert_eq!(expiry_rows_of(db, &f).await, (0, 0, 0, 0));
}

/// A DANGLING borrow edge — one whose borrower fence has NO drain record
/// (the migration-0048 `run`-column insurance case: the record went away
/// without the borrower fence expiring — rebuilds, manual sweeps) — pins
/// NOTHING, at nomination exactly as in the victim transaction. The
/// prefilter's liveness is the same edge-JOIN-record shape as the in-txn
/// authority; edge-alone would be STRICTER than the authority and would
/// hide this owner from nomination forever, unnominated and uncounted.
///
/// Mutations killed: weaken the prefilter's liveness join to edge-alone
/// (drop the JOIN on the borrower's living drain record) and `expired`
/// is 0 here — the one direction none of the live-borrower tests can see.
#[tokio::test]
async fn a_dangling_edge_without_a_borrower_record_does_not_hide_the_owner() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;

    let f = expiry_drain(&h, "dang", "dangling-edge").await;
    seed_run(db, "dang", "succeeded", 3600, false).await;
    // The bare edge: no drain record exists for its borrower fence.
    sqlx::query(
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
             VALUES ('dang-borrower-fence', $1, 'dang-brw', $2)",
    )
    .bind(&f)
    .bind(now_secs())
    .execute(db)
    .await
    .expect("seed the dangling edge");

    let expired = expire_now(db, &expiry_ttls()).await;
    assert_eq!(
        expired, 1,
        "a borrow edge whose borrower record is gone pins nothing — the \
             owner must be nominated and expire in ONE pass"
    );
    assert_eq!(expiry_rows_of(db, &f).await, (0, 0, 0, 0));
}

/// What each nomination query answers as shipped, with no floor and no profile.
async fn nominated(db: &sqlx::PgPool) -> (Vec<String>, Vec<String>) {
    let recorded = sqlx::query_scalar(&crate::depot::depot_expiry::nomination_sql(0))
        .bind(100_i64)
        .bind(false)
        .bind(1_000_i64)
        .bind((now_secs() - 1000) * 1000)
        .bind(now_secs() - 1000)
        .fetch_all(db)
        .await
        .expect("nominate recorded");
    let mut recordless: Vec<String> =
        sqlx::query_scalar(&crate::depot::depot_expiry::recordless_sql())
            .bind(1_000_i64)
            .bind(100_i64)
            .fetch_all(db)
            .await
            .expect("nominate recordless");
    recordless.sort();
    (recorded, recordless)
}

/// Both nomination queries pass over an owner exactly when one of its borrow
/// edges has a borrower whose drain record lives: with no borrower, only dead
/// ones, a live one, and both.
#[tokio::test]
async fn nomination_passes_over_exactly_the_owners_with_a_live_borrower() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    seed_run(db, "own", "succeeded", 3600, false).await;
    let old = now_secs() - 3600;
    // `o-*` have a record, `d-*` only a committed pack from before the epoch.
    for (i, owner) in ["none", "dead", "live", "both"].iter().enumerate() {
        sqlx::query(
            "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             VALUES ($1, 'own', 'build', 'a1', 1, $2, '{}'::jsonb)",
        )
        .bind(format!("o-{owner}"))
        .bind(old + i as i64)
        .execute(db)
        .await
        .expect("seed an owner's record");
        sqlx::query(
            "INSERT INTO depot_packs (pack_key, fence_key, kind, bytes, committed, created_at) \
             VALUES ($1, $1, 'pack', 1, TRUE, 5)",
        )
        .bind(format!("d-{owner}"))
        .execute(db)
        .await
        .expect("seed a recordless pack");
    }
    // The living borrower is young, so it is never nominated itself.
    sqlx::query(
        "INSERT INTO depot_drain_records \
             (fence_key, run, step, attempt, version, posted_at, record) \
         VALUES ('alive', 'brw', 'build', 'a1', 1, $1, '{}'::jsonb)",
    )
    .bind(now_secs())
    .execute(db)
    .await
    .expect("seed the borrower's record");
    // `aaa-gone` sorts before `alive`: the dead edge is read first.
    for arm in ["o", "d"] {
        for (borrower, owner) in [
            ("aaa-gone", "dead"),
            ("alive", "live"),
            ("aaa-gone", "both"),
            ("alive", "both"),
        ] {
            sqlx::query(
                "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
                 VALUES ($1, $2, 'brw', 0)",
            )
            .bind(borrower)
            .bind(format!("{arm}-{owner}"))
            .execute(db)
            .await
            .expect("seed an edge");
        }
    }

    let (recorded, recordless) = nominated(db).await;
    assert_eq!(recorded, ["o-none", "o-dead"]);
    assert_eq!(recordless, ["d-dead", "d-none"]);
}

/// git-bug 06f4c08: old records that many live fences borrow from are passed
/// over at the first borrower. Neither nomination query reads an owner's
/// borrowers as a bitmap, or the whole borrows table. It checks the plan, not
/// the time: the fault needs old, borrowed records and analyzed tables.
#[tokio::test]
async fn nomination_reads_one_borrower_of_each_old_record() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let old = now_secs() - 3600;
    // 100 old records and 100 old recordless packs, each borrowed by the same
    // 2000 young records.
    for sql in [
        format!(
            "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at) \
             SELECT 'plan-' || i, 'succeeded', 2, 1, {old}000, {old}000 \
             FROM generate_series(1, 100) i"
        ),
        format!(
            "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             SELECT 'o-' || i, 'plan-' || i, 'build', 'a1', 1, {old}, '{{}}'::jsonb \
             FROM generate_series(1, 100) i"
        ),
        format!(
            "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             SELECT 'y-' || i, 'plan-young', 'build', 'a1', 1, {}, '{{}}'::jsonb \
             FROM generate_series(1, 2000) i",
            now_secs()
        ),
        "INSERT INTO depot_packs (pack_key, fence_key, kind, bytes, committed, created_at) \
         SELECT a || i, a || i, 'pack', 1, TRUE, 5 \
         FROM generate_series(1, 100) i, unnest(ARRAY['o-', 'd-']) a"
            .to_string(),
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         SELECT 'y-' || y, a || o, 'plan-young', 0 \
         FROM generate_series(1, 2000) y, generate_series(1, 100) o, unnest(ARRAY['o-', 'd-']) a"
            .to_string(),
        "ANALYZE runs, depot_drain_records, depot_packs, depot_fence_borrows".to_string(),
    ] {
        sqlx::query(&sql).execute(db).await.expect("seed the plan");
    }

    let recorded = format!(
        "EXPLAIN (FORMAT JSON) {}",
        crate::depot::depot_expiry::nomination_sql(0)
    );
    let recorded: serde_json::Value = sqlx::query_scalar(&recorded)
        .persistent(false)
        .bind(100_i64)
        .bind(false)
        .bind(1_000_i64)
        .bind((now_secs() - 1000) * 1000)
        .bind(now_secs() - 1000)
        .fetch_one(db)
        .await
        .expect("explain recorded");
    let recordless = format!(
        "EXPLAIN (FORMAT JSON) {}",
        crate::depot::depot_expiry::recordless_sql()
    );
    let recordless: serde_json::Value = sqlx::query_scalar(&recordless)
        .persistent(false)
        .bind(1_000_i64)
        .bind(100_i64)
        .fetch_one(db)
        .await
        .expect("explain recordless");

    /// The node types that read `depot_fence_borrows`.
    fn borrow_reads<'a>(node: &'a serde_json::Value, found: &mut Vec<&'a str>) {
        if node["Relation Name"] == "depot_fence_borrows" {
            found.extend(node["Node Type"].as_str());
        }
        for child in node["Plans"].as_array().into_iter().flatten() {
            borrow_reads(child, found);
        }
    }
    for plan in [&recorded, &recordless] {
        let mut reads = Vec::new();
        borrow_reads(&plan[0]["Plan"], &mut reads);
        assert!(
            !reads.is_empty()
                && reads
                    .iter()
                    .all(|r| ["Index Scan", "Index Only Scan"].contains(r)),
            "{reads:?}\n{plan:#}"
        );
    }
    assert_eq!(nominated(db).await, (Vec::new(), Vec::new()));
}
