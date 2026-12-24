//! What a success record claims (git-bug d34026b): one owner for each member
//! its own packs lack, and what that leaves readable once other fences expire.

use std::collections::HashSet;
use std::sync::Arc;

use axum::http::StatusCode;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::json;

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage::{BlobHash, TreeEntry, TreeHash, TreeTarget};
use scarab_storage_s3::S3Storage;

use crate::depot::workspaced::drain::read_drain_record;
use crate::depot::workspaced::have::{claim_closure, Claim};
use crate::depot::workspaced::pack::pack_session;
use crate::depot::workspaced::reclaim::reclaim_orphan_packs_once;
use crate::depot::workspaced::*;
use crate::depot::workspaced::{fence_key, hash_hex};

use crate::depot::workspaced::tests::drain::{drain_record_body, seed_fenced_snapshot};
use crate::depot::workspaced::tests::expiry::{expire_now, expiry_ttls, seed_run};
use crate::depot::workspaced::tests::org_scope::{Drain, Tree};
use crate::depot::workspaced::tests::pack_cut::StallingStore;
use crate::depot::workspaced::tests::{call_on, DepotHarness};

/// The bytes of the empty tree, and of a file that says `[]`.
const EMPTY: &[u8] = b"[]";

/// The fences `borrower` has an edge to, sorted.
pub(super) async fn owners_of(h: &DepotHarness, borrower: &Fence) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT owner_fence FROM depot_fence_borrows WHERE borrower_fence = $1 \
         ORDER BY owner_fence",
    )
    .bind(fence_key(borrower))
    .fetch_all(&h.state.db)
    .await
    .expect("read the edges")
}

/// `run` stores `blob` in its own pack and publishes the one-file tree of it,
/// `age` seconds ago. Answers its fence key.
pub(super) async fn holder(h: &DepotHarness, run: &str, blob: &[u8], age: i64) -> String {
    let drain = Drain::of(h, run, "build");
    drain.blob(blob, None).await;
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    drain.publish(&tree).await;
    let key = fence_key(&drain.fence);
    sqlx::query("UPDATE depot_packs SET created_at = created_at - $2 WHERE fence_key = $1")
        .bind(&key)
        .bind(age)
        .execute(&h.state.db)
        .await
        .expect("age the holder's packs");
    key
}

/// Another replica: the same database and bucket, an empty warm volume of its
/// own. What it serves comes from the packs.
pub(super) fn replica(h: &DepotHarness) -> (tempfile::TempDir, WorkspaceState) {
    let warm = tempfile::tempdir().expect("tempdir");
    let state = open_state(
        warm.path(),
        h.cold.clone(),
        b"export-secret".to_vec(),
        h.state.db.clone(),
    )
    .expect("open another replica");
    (warm, state)
}

/// What `state` serves for a member. The test contents are all ASCII.
async fn read(h: &DepotHarness, state: &WorkspaceState, kind: &str, hex: &str) -> (u16, String) {
    let uri = format!("/v1/cas/{kind}s/{hex}");
    let (status, body) = call_on(state, &h.token, "GET", &uri, None).await;
    (status.as_u16(), body)
}

// --- how many edges ---------------------------------------------------------

/// Every Run stores all its trees, so the empty tree is in the packs of nearly
/// every Run. A drain that has it does not borrow it.
///
/// Mutation killed: own members that also get an owner (one edge here, and as
/// many as there are records in a Depot that has run for a while).
#[tokio::test]
async fn two_drains_that_share_the_empty_tree_record_no_edge() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1", "r2"]).await;
    let empty = Tree::of(vec![]);
    assert_eq!(empty.bytes, EMPTY);
    for run in ["r1", "r2"] {
        let drain = Drain::of(&h, run, "build");
        let file = format!("the file of {run}").into_bytes();
        drain.blob(&file, None).await;
        drain.tree(&empty, None).await;
        let root = Tree::of(vec![
            TreeEntry::new("empty", TreeTarget::Tree(TreeHash(empty.hash.clone()))),
            TreeEntry::new("file", TreeTarget::Blob(BlobHash(hash_hex(&file)))),
        ]);
        drain.tree(&root, None).await;
        drain.publish(&root).await;
        assert_eq!(owners_of(&h, &drain.fence).await, [""; 0], "{run}");
        // The earlier drain's packs are the newer ones, so a claim that asked
        // for an owner here would find the other fence, not itself.
        sqlx::query("UPDATE depot_packs SET created_at = created_at + 100")
            .execute(&h.state.db)
            .await
            .expect("make the packs newer");
    }
}

/// A blob the drain did not send stands on one of the fences that hold it, the
/// newest.
///
/// Mutations killed: an edge to every holder; no edge; the oldest holder,
/// which expiry takes first.
#[tokio::test]
async fn a_deduplicated_blob_records_one_edge_among_many_holders() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["h1", "h2", "h3", "borrower"]).await;
    let blob = b"held three times";
    holder(&h, "h1", blob, 100).await;
    let newest = holder(&h, "h2", blob, 0).await;
    holder(&h, "h3", blob, 200).await;

    let drain = Drain::of(&h, "borrower", "build");
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    drain.publish(&tree).await;
    assert_eq!(owners_of(&h, &drain.fence).await, [newest]);
}

/// The newest holder is another Org's. The edge goes to the older one, which
/// the drain may stand on.
///
/// Mutation killed: any committed pack may own a blob.
#[tokio::test]
async fn a_blob_of_another_org_is_never_an_owner() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["acme-1", "acme-2"]).await;
    h.run_of("globex-1", Some("globex")).await;
    let blob = b"held by two orgs";
    let ours = holder(&h, "acme-1", blob, 100).await;
    holder(&h, "globex-1", blob, 0).await;

    let drain = Drain::of(&h, "acme-2", "build");
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    drain.publish(&tree).await;
    assert_eq!(owners_of(&h, &drain.fence).await, [ours]);
}

// --- an owner deleted while the claim waits ---------------------------------

/// `drain` posts `root` while an expiry transaction that has deleted `owner`
/// is still open. The transaction commits once the POST waits for its lock.
pub(super) async fn post_while_expiry_deletes(
    h: &DepotHarness,
    owner: &str,
    drain: &Drain<'_>,
    root: &Tree,
) -> (StatusCode, String) {
    let db = &h.state.db;
    let mut expiry = db.begin().await.expect("begin the expiry transaction");
    let doomed: Vec<String> =
        sqlx::query_scalar("SELECT pack_key FROM depot_packs WHERE fence_key = $1 FOR UPDATE")
            .bind(owner)
            .fetch_all(&mut *expiry)
            .await
            .expect("lock the owner's packs");
    assert!(!doomed.is_empty(), "the owner has packs");
    for sql in [
        "DELETE FROM depot_pack_members WHERE pack_key = ANY($1)",
        "DELETE FROM depot_packs WHERE pack_key = ANY($1)",
    ] {
        sqlx::query(sql)
            .bind(&doomed)
            .execute(&mut *expiry)
            .await
            .expect("delete the owner's rows");
    }

    let commit = async {
        for _ in 0..1_000 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(db)
            .await
            .expect("read the waits");
            if waiting > 0 {
                expiry.commit().await.expect("commit the expiry");
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the claim never waited for the owner's lock");
    };
    let (answer, ()) = tokio::join!(drain.post(root), commit);
    answer
}

/// Expiry deletes the holder the claim chose while it waits for its lock. The
/// claim takes the next holder, and the drain is stored.
///
/// Mutation killed: owners read first and locked by a second statement. The
/// POST is then a 422 (or, if nothing looks at what the lock returned, a
/// record whose edge names a fence that is gone).
#[tokio::test]
async fn an_owner_deleted_while_the_claim_waits_gives_the_edge_to_the_next_holder() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["old", "new", "borrower"]).await;
    let blob = b"held twice";
    let next = holder(&h, "old", blob, 100).await;
    let first = holder(&h, "new", blob, 0).await;

    let drain = Drain::of(&h, "borrower", "build");
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    let (status, body) = post_while_expiry_deletes(&h, &first, &drain, &tree).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(owners_of(&h, &drain.fence).await, [next]);
}

/// The holder that expiry deletes was the last one. The gate before the
/// transaction still counted it.
///
/// Mutations killed: presence taken from the gate; a claim that does not lock,
/// so the POST never waits.
#[tokio::test]
async fn the_last_holder_deleted_while_the_claim_waits_is_a_422_and_writes_nothing() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["only", "borrower"]).await;
    let blob = b"held once";
    let only = holder(&h, "only", blob, 0).await;

    let drain = Drain::of(&h, "borrower", "build");
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    let (status, body) = post_while_expiry_deletes(&h, &only, &drain, &tree).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.contains(DRAIN_STATE_INCOMPLETE_CODE)
            && body.contains(&format!("blob {}", hash_hex(blob))),
        "the refusal can be retried and names the blob: {body}"
    );
    let record = read_drain_record(&h.state, &drain.fence).await;
    assert!(record.expect("read the record").is_none(), "a record");
    assert_eq!(owners_of(&h, &drain.fence).await, [""; 0]);
    let committed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM depot_packs WHERE fence_key = $1 AND committed")
            .bind(fence_key(&drain.fence))
            .fetch_one(&h.state.db)
            .await
            .expect("count committed packs");
    assert_eq!(committed, 0, "the flip was rolled back");
}

/// The fence's own packs are locked too. They can be committed without a record
/// (it was swept before the borrow-tracking epoch), and expiry may then take
/// them while the fence drains again.
///
/// Mutation killed: own members read without the lock.
#[tokio::test]
async fn the_claim_locks_the_fences_own_packs() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1"]).await;
    let blob = b"its own";
    let own = holder(&h, "r1", blob, 0).await;
    let trees = HashSet::from([Tree::of_blobs(&[hash_hex(blob)]).hash]);
    let blobs = HashSet::from([hash_hex(blob)]);

    let mut record = h.state.db.begin().await.expect("begin the record");
    let claim = claim_closure(&mut record, &own, "r1", &trees, &blobs, now_secs())
        .await
        .expect("the claim");
    assert!(matches!(claim, Claim::Stands { own: 2, owners: 0 }));
    let taken = sqlx::query(
        "SELECT 1 FROM depot_packs WHERE fence_key = $1 AND kind = 'body' FOR UPDATE NOWAIT",
    )
    .bind(&own)
    .execute(&h.state.db)
    .await;
    assert!(taken.is_err(), "expiry must wait for the claim");
}

/// A tree that another fence has only staged is no owner: that fence may never
/// post its record, and the reclaimer then deletes the rows. Once it is
/// committed it is one.
///
/// Mutation killed: the tree arm of the claim without `p.committed`.
#[tokio::test]
async fn a_tree_another_fence_has_only_staged_is_never_an_owner() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["staging", "borrower"]).await;
    let staging = Drain::of(&h, "staging", "build");
    let tree = Tree::of(vec![]);
    staging.tree(&tree, None).await;
    seal(&h, &staging.fence).await;

    let borrower = Drain::of(&h, "borrower", "build").fence;
    let trees = HashSet::from([tree.hash.clone()]);
    let claim = || async {
        let mut tx = h.state.db.begin().await.expect("begin the record");
        let key = fence_key(&borrower);
        claim_closure(&mut tx, &key, "borrower", &trees, &HashSet::new(), 0)
            .await
            .expect("the claim")
    };
    match claim().await {
        Claim::Lost(member) => assert_eq!(member, format!("tree {}", tree.hash)),
        Claim::Stands { .. } => panic!("the record stands on staged rows"),
    }
    staging.publish(&tree).await;
    let claim = claim().await;
    assert!(matches!(claim, Claim::Stands { own: 0, owners: 1 }));
}

/// Postgres ends a record's transaction to break a deadlock with expiry. The
/// drain tries once more and is stored, edge and all. At a second deadlock it
/// answers 500, which the helper's caller retries, and nothing was written.
///
/// The deadlock is raised by a trigger: a real one needs two packs of one
/// owner and an order of members that the claim does not promise.
///
/// Mutations killed: no second try (500 the first time); a try until it works
/// (more than two).
#[tokio::test]
async fn a_deadlock_in_the_record_transaction_is_tried_once_more() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    h.runs_of_one_org(&["owner", "borrower"]).await;
    let blob = b"held by the owner";
    let owner = holder(&h, "owner", blob, 0).await;
    sqlx::raw_sql(
        "CREATE SEQUENCE tries; \
         CREATE TABLE deadlocks (n bigint NOT NULL); \
         INSERT INTO deadlocks VALUES (1000); \
         CREATE FUNCTION raise_deadlock() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
             IF nextval('tries') <= (SELECT n FROM deadlocks) THEN \
                 RAISE EXCEPTION 'constructed deadlock' USING ERRCODE = '40P01'; \
             END IF; \
             RETURN NEW; END $$; \
         CREATE TRIGGER raise_deadlock BEFORE INSERT ON depot_fence_borrows \
             FOR EACH ROW EXECUTE FUNCTION raise_deadlock();",
    )
    .execute(db)
    .await
    .expect("the trigger");

    let drain = Drain::of(&h, "borrower", "build");
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    let (status, body) = drain.post(&tree).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let tries: i64 = sqlx::query_scalar("SELECT last_value FROM tries")
        .fetch_one(db)
        .await
        .expect("count the tries");
    assert_eq!(tries, 2);
    let record = read_drain_record(&h.state, &drain.fence).await;
    assert!(record.expect("read the record").is_none(), "a record");

    // The next POST meets one more deadlock, and then none.
    sqlx::query("UPDATE deadlocks SET n = 3")
        .execute(db)
        .await
        .expect("end the deadlocks");
    let (status, body) = drain.post(&tree).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(owners_of(&h, &drain.fence).await, [owner]);
}

// --- one row for two kinds --------------------------------------------------

/// A file whose bytes are `[]` beside an empty directory: one address, two
/// kinds, and one row in the pack, of the kind that was PUT first. The POST
/// meets a restarted Depot, so only that row can answer for both, and another
/// replica serves both from it.
///
/// Mutations killed, each in one of the two orders: the exact kind in the gate
/// for a blob, in the gate for a tree, or in the claim (422 at every
/// re-drive); in the reader (404 for a file that is there).
#[tokio::test]
async fn a_file_that_reads_as_an_empty_tree_survives_a_restart_and_reads_back() {
    for tree_first in [true, false] {
        // A harness each: the rows of one order would answer for the other.
        let Some(h) = DepotHarness::start().await else {
            return;
        };
        h.runs_of_one_org(&["r1"]).await;
        let drain = Drain::of(&h, "r1", "build");
        let empty = Tree::of(vec![]);
        if tree_first {
            drain.tree(&empty, None).await;
        }
        drain.blob(EMPTY, None).await;
        drain.tree(&empty, None).await;
        let root = Tree::of(vec![
            TreeEntry::new("dir", TreeTarget::Tree(TreeHash(empty.hash.clone()))),
            TreeEntry::new("file", TreeTarget::Blob(BlobHash(empty.hash.clone()))),
        ]);
        drain.tree(&root, None).await;
        seal(&h, &drain.fence).await;
        let kinds: Vec<String> =
            sqlx::query_scalar("SELECT kind FROM depot_pack_members WHERE address = $1")
                .bind(format!("sha256:{}", empty.hash))
                .fetch_all(&h.state.db)
                .await
                .expect("read the rows");
        assert_eq!(kinds, [if tree_first { "tree" } else { "blob" }], "one row");

        let (_warm, restarted) = replica(&h);
        let (status, body) = drain.post_on(&restarted, &root).await;
        assert_eq!(status, StatusCode::OK, "tree first: {tree_first}: {body}");

        let (_warm, fresh) = replica(&h);
        for kind in ["blob", "tree"] {
            assert_eq!(
                read(&h, &fresh, kind, &empty.hash).await,
                (200, "[]".to_string()),
                "tree first: {tree_first}: the {kind}"
            );
        }
    }
}

/// Seal the fence's open pack, so that its rows are staged and not committed.
pub(super) async fn seal(h: &DepotHarness, fence: &Fence) {
    pack_session(&h.state, &fence_key(fence))
        .lock()
        .await
        .seal_open()
        .await
        .expect("seal the open pack");
}

/// The PUTs went to one replica and the POST meets another, whose warm volume
/// has nothing: it reads the closure's trees from packs that are only staged.
///
/// Mutation killed: a reader of committed packs only. It cannot find the root,
/// and the POST fails at every re-drive.
#[tokio::test]
async fn a_redriven_drain_stands_on_trees_another_replica_staged() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1"]).await;
    let drain = Drain::of(&h, "r1", "build");
    let blob = b"put to the first replica";
    drain.blob(blob, None).await;
    let sub = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&sub, None).await;
    let root = Tree::over(&sub);
    drain.tree(&root, None).await;
    seal(&h, &drain.fence).await;

    let (_warm, other) = replica(&h);
    let (status, body) = drain.post_on(&other, &root).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(owners_of(&h, &drain.fence).await, [""; 0]);
}

// --- a bad copy ---------------------------------------------------------------

/// Three packs hold the member. The first the index gives is not in the bucket
/// and the second has other bytes: a read serves the third, and counts two bad
/// copies. When the third is bad as well the read is an error, never the wrong
/// bytes and never "not found".
///
/// Mutations killed: one row per lookup; an end at a missing pack; an end at a
/// wrong hash; bytes that are not checked; bad copies that are not counted.
#[tokio::test]
async fn a_read_passes_over_a_missing_and_a_corrupt_copy() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1", "r2", "r3"]).await;
    let token = |run: &str| h.step_token(run, "build", "a1");
    let mut root = String::new();
    for run in ["r1", "r2", "r3"] {
        root = seed_fenced_snapshot(&h, &token(run)).await;
        let record = Some(drain_record_body(&root));
        let (status, body) = h.call_as(&token(run), "POST", "/v1/drains", record).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let blob = hash_hex(b"drained output");
    let packs = copies_of(&h, &blob).await;
    let [first, second, third] = packs.as_slice() else {
        panic!("three copies, not {packs:?}");
    };
    let at = |key: &str| h.tmp.path().join("cold").join(key);
    let corrupt = |key: &str| {
        let len = std::fs::metadata(at(key)).expect("the pack").len();
        std::fs::write(at(key), vec![b'x'; len as usize]).expect("corrupt the pack");
    };
    std::fs::remove_file(at(first)).expect("lose the pack");
    corrupt(second);

    let bad_before = PACK_COPY_BAD.load(Ordering::Relaxed);
    let (_warm, fresh) = replica(&h);
    let good = (200, "drained output".to_string());
    assert_eq!(read(&h, &fresh, "blob", &blob).await, good);
    // `>=`: the counter is one per process.
    assert!(PACK_COPY_BAD.load(Ordering::Relaxed) >= bad_before + 2);
    let (status, _) = read(&h, &fresh, "tree", &root).await;
    assert_eq!(status, 200, "a tree is read the same way");

    corrupt(third);
    let (_warm, fresh) = replica(&h);
    let (status, body) = read(&h, &fresh, "blob", &blob).await;
    assert_eq!(status, 500, "{body}");
}

/// The packs that hold a blob, in the order the reader's lookup gives them.
pub(super) async fn copies_of(h: &DepotHarness, blob: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT pack_key FROM depot_pack_members WHERE address = $1 ORDER BY pack_key",
    )
    .bind(format!("sha256:{blob}"))
    .fetch_all(&h.state.db)
    .await
    .expect("read the copies")
}

/// Six packs hold the blob and the last one the lookup gives is the only good
/// one: the read goes on until the rows end. A read gives up after a number of
/// bad copies, and that is an error, not "not found": the good copy is there.
///
/// Mutations killed: a fixed number of rows per lookup (404 or 500 at every
/// retry); a next page that starts at the first row again; a read that gives up
/// without an error.
#[tokio::test]
async fn a_read_goes_on_to_the_last_copy_and_giving_up_is_an_error() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let runs = ["r1", "r2", "r3", "r4", "r5", "r6"];
    h.runs_of_one_org(&runs).await;
    let content = b"held in six packs";
    for run in runs {
        holder(&h, run, content, 0).await;
    }
    let blob = hash_hex(content);
    let packs = copies_of(&h, &blob).await;
    let (last, bad) = packs.split_last().expect("six copies");
    assert_eq!(bad.len(), 5);
    for key in bad {
        std::fs::remove_file(h.tmp.path().join("cold").join(key)).expect("lose the pack");
    }
    let (_warm, fresh) = replica(&h);
    let good = (200, String::from_utf8_lossy(content).to_string());
    assert_eq!(read(&h, &fresh, "blob", &blob).await, good);

    // As many rows before the good one as a read tries, none with a pack.
    sqlx::query(
        "WITH lost AS (INSERT INTO depot_packs (pack_key, fence_key, kind, created_at, bytes) \
             SELECT 'packs/!' || n, 'lost', 'body', 0, 0 FROM generate_series(1, 64) n \
             RETURNING pack_key) \
         INSERT INTO depot_pack_members (address, kind, pack_key, byte_offset, byte_len) \
         SELECT m.address, m.kind, lost.pack_key, 0, m.byte_len \
         FROM depot_pack_members m, lost \
         WHERE m.address = $1 AND m.pack_key = $2",
    )
    .bind(format!("sha256:{blob}"))
    .bind(last)
    .execute(&h.state.db)
    .await
    .expect("rows of lost packs");
    let first = &copies_of(&h, &blob).await[0];
    assert!(first.starts_with("packs/!"), "{first}");
    let (_warm, fresh) = replica(&h);
    let (status, body) = read(&h, &fresh, "blob", &blob).await;
    assert_eq!(status, 500, "{body}");
}

/// A pack that ends before the member does is a bad copy: the store refuses the
/// range, or gives fewer bytes, and the next copy is read. A store that does
/// not answer for the first copy is an error, and the reader does not go on:
/// it knows nothing about that copy.
///
/// Mutations killed: every store error ends the read (a cut pack hides the good
/// copy); every store error is a bad copy (an outage reads as lost bytes).
#[tokio::test]
async fn a_cut_pack_is_a_bad_copy_and_a_silent_store_is_not() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1", "r2"]).await;
    let content = b"held in two packs";
    holder(&h, "r1", content, 0).await;
    holder(&h, "r2", content, 0).await;
    let blob = hash_hex(content);
    let packs = copies_of(&h, &blob).await;
    assert_eq!(packs.len(), 2);

    let backend = StallingStore::over(&h.tmp.path().join("cold"));
    let down_for = backend.down_for.clone();
    let warm = tempfile::tempdir().expect("tempdir");
    let cold = S3Storage::with_backend("cold", Arc::new(backend));
    let secret = b"export-secret".to_vec();
    let state = open_state(warm.path(), Arc::new(cold), secret, h.state.db.clone())
        .expect("open a replica over the store");
    *down_for.lock().expect("down_for") = Some(packs[0].clone());
    let (status, body) = read(&h, &state, "blob", &blob).await;
    assert_eq!(status, 500, "{body}");

    let first = std::fs::OpenOptions::new()
        .write(true)
        .open(h.tmp.path().join("cold").join(&packs[0]))
        .expect("open the first pack");
    let (offset, len): (i64, i64) = sqlx::query_as(
        "SELECT byte_offset, byte_len FROM depot_pack_members WHERE address = $1 AND pack_key = $2",
    )
    .bind(format!("sha256:{blob}"))
    .bind(&packs[0])
    .fetch_one(&h.state.db)
    .await
    .expect("the first copy's range");
    // One byte short, then nothing of the member at all.
    for left in [offset + len - 1, 0] {
        first.set_len(left as u64).expect("cut the pack");
        let (_warm, fresh) = replica(&h);
        let (status, body) = read(&h, &fresh, "blob", &blob).await;
        assert_eq!(
            (status, body.as_bytes()),
            (200, &content[..]),
            "{left} left"
        );
    }
}

// --- the rule as a whole --------------------------------------------------------

/// A record the property test made, and whether its Run still lives.
struct Record {
    run: String,
    root: String,
    fence: String,
    living: bool,
}

/// A directory below the root, with the files in it.
#[derive(Clone)]
struct Sub {
    tree: Arc<Tree>,
    blobs: Vec<Vec<u8>>,
}

/// One random drain of `run`, as the helper does it: ask `/have`, send the
/// blobs that are missing (and some that are not), send every tree, post. Its
/// blobs come from a small pool, so most drains share most of their content.
/// It keeps about half of the directories `before` has, those of the Step
/// before it, and leaves its own there.
async fn random_drain(
    h: &DepotHarness,
    rng: &mut StdRng,
    run: &str,
    step: usize,
    before: &mut Vec<Sub>,
) -> Record {
    let drain = Drain::of(h, run, &format!("step{step}"));
    let mut blobs = Vec::new();
    let level = |rng: &mut StdRng, blobs: &mut Vec<Vec<u8>>, own: bool| {
        let mut entries = Vec::new();
        for i in 0..rng.gen_range(0..4) {
            let bytes = match rng.gen_range(0..12) {
                0 => EMPTY.to_vec(),
                1 if own => format!("only in {run}").into_bytes(),
                n => format!("shared file {n}").into_bytes(),
            };
            let target = TreeTarget::Blob(BlobHash(hash_hex(&bytes)));
            entries.push(TreeEntry::new(format!("f{i}"), target));
            blobs.push(bytes);
        }
        entries
    };
    let mut root = level(rng, &mut blobs, true);
    before.retain(|_| rng.gen_bool(0.5));
    for _ in 0..rng.gen_range(0..3) {
        // A sub-directory without files is the empty tree.
        let mut files = Vec::new();
        let tree = Arc::new(Tree::of(level(rng, &mut files, false)));
        before.push(Sub { tree, blobs: files });
    }
    let mut trees = Vec::new();
    for (i, sub) in before.iter().enumerate() {
        let target = TreeTarget::Tree(TreeHash(sub.tree.hash.clone()));
        root.push(TreeEntry::new(format!("d{i}"), target));
        trees.push(sub.tree.clone());
        blobs.extend(sub.blobs.iter().cloned());
    }
    trees.push(Arc::new(Tree::of(root)));

    let hashes: Vec<String> = blobs.iter().map(|b| hash_hex(b)).collect();
    let asked: Vec<&str> = hashes.iter().map(String::as_str).collect();
    let answer: serde_json::Value =
        serde_json::from_str(&drain.have(&asked, &[]).await).expect("have body");
    for (bytes, hash) in blobs.iter().zip(&hashes) {
        let missing = answer["missing_blobs"]
            .as_array()
            .is_some_and(|m| m.contains(&json!(hash)));
        if missing || rng.gen_bool(0.2) {
            drain.blob(bytes, None).await;
        }
    }
    for tree in &trees {
        drain.tree(tree, None).await;
    }
    let root = trees.last().expect("the root");
    drain.publish(root).await;
    Record {
        run: run.into(),
        root: root.hash.clone(),
        fence: fence_key(&drain.fence),
        living: true,
    }
}

/// Expire until nothing more goes, then scan the bucket twice. Answers how
/// many fences and objects went.
pub(super) async fn expire_and_scan(h: &DepotHarness) -> (u32, u64) {
    let db = &h.state.db;
    let mut fences = 0;
    loop {
        match expire_now(db, &expiry_ttls()).await {
            0 => break,
            n => fences += n,
        }
    }
    // Two days pass for the bucket and the ledger, which the scan looks at.
    sqlx::query("UPDATE depot_fence_writes SET written_at = 0")
        .execute(db)
        .await
        .expect("age the ledger");
    for object in h.cold.list_objects("packs/").await.expect("list the packs") {
        let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        filetime::set_file_mtime(h.tmp.path().join("cold").join(&object.key), old)
            .expect("age an object");
    }
    let (skip, mut pending) = (HashSet::new(), HashSet::new());
    let mut objects = 0;
    for _ in 0..2 {
        objects += reclaim_orphan_packs_once(db, &h.cold, &skip, &mut pending)
            .await
            .expect("the byte scan")
            .0;
    }
    (fences, objects)
}

/// Every member of the closure at `root` that `state` does not serve.
pub(super) async fn unreadable(
    h: &DepotHarness,
    state: &WorkspaceState,
    root: &str,
) -> Vec<String> {
    let mut lost = Vec::new();
    let mut todo = vec![("tree", root.to_string())];
    while let Some((kind, hex)) = todo.pop() {
        let (status, body) = read(h, state, kind, &hex).await;
        if status != 200 || hash_hex(body.as_bytes()) != hex {
            lost.push(format!("{kind} {hex}: {status}"));
            continue;
        }
        if kind == "tree" {
            let entries: Vec<TreeEntry> = serde_json::from_str(&body).expect("a tree");
            todo.extend(entries.into_iter().map(|e| match e.target {
                TreeTarget::Tree(t) => ("tree", t.0),
                TreeTarget::Blob(b) => ("blob", b.0),
            }));
        }
    }
    lost
}

/// Random drains that share content, one to three Steps a Run, in two Orgs and
/// outside any, with Runs that end in between and expiry and the byte scan run on real rows and
/// objects. After each round every record of a living Run reads back whole,
/// through a replica that has nothing warm.
///
/// It is the only test of the rule as a whole: a member must stay in a pack
/// for as long as a record needs it, and with one edge per member no other
/// edge hides a wrong one.
///
/// Mutations killed: no edges at all; an edge to a fence other than the chosen
/// one; an own member of a fence taken for a foreign one's; a directory of the
/// Run that is neither stored nor borrowed.
#[tokio::test]
async fn every_living_record_reads_back_after_everything_else_expired() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let mut records: Vec<Record> = Vec::new();
    let (mut fences, mut objects) = (0, 0);
    for seed in 0..20u64 {
        let mut rng = StdRng::seed_from_u64(seed);
        for i in 0..30 {
            let run = format!("s{seed}-r{i}");
            let org = [Some("acme"), Some("acme"), Some("globex"), None];
            h.run_of(&run, org[rng.gen_range(0..4)]).await;
            let mut before = Vec::new();
            for step in 0..rng.gen_range(1..4) {
                records.push(random_drain(&h, &mut rng, &run, step, &mut before).await);
            }
        }
        // Most Runs end, those of earlier rounds too.
        for steps in records.chunk_by_mut(|a, b| a.run == b.run) {
            if steps[0].living && rng.gen_bool(0.8) {
                seed_run(&h.state.db, &steps[0].run, "succeeded", 3600, false).await;
                steps.iter_mut().for_each(|step| step.living = false);
            }
        }
        let gone = expire_and_scan(&h).await;
        fences += gone.0;
        objects += gone.1;

        let (_warm, fresh) = replica(&h);
        for record in records.iter().filter(|r| r.living) {
            let lost = unreadable(&h, &fresh, &record.root).await;
            assert!(
                lost.is_empty(),
                "seed {seed}: {} ({}) lost {lost:#?}",
                record.run,
                record.fence
            );
        }
    }
    let living = records.iter().filter(|r| r.living).count();
    assert!(
        living > 0 && fences > 200 && objects > 200,
        "expiry must have had something to delete: {living} living, {fences} fences and \
         {objects} objects gone"
    );
}
