//! `depot verify` ([`crate::depot::verify`]) over a real Depot's records.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use scarab_storage::{TreeEntry, TreeHash, TreeTarget};
use scarab_storage_s3::S3Storage;

use crate::depot::edges::MigrationWait;
use crate::depot::verify::{read_only_pool, verify, End, Options, Totals, Verified, PIECE_BYTES};
use crate::depot::workspaced::tests::claim::{copies_of, holder};
use crate::depot::workspaced::tests::expiry::{expire_now, expiry_ttls, seed_run};
use crate::depot::workspaced::tests::org_scope::{Drain, Tree};
use crate::depot::workspaced::tests::pack_cut::StallingStore;
use crate::depot::workspaced::tests::{swap_db, DepotHarness};
use crate::depot::workspaced::{fence_key, hash_hex};

/// Check `bucket` as the command does, on a session that cannot write.
async fn check(h: &DepotHarness, bucket: &S3Storage, options: Options) -> (Verified, String) {
    let db = read_only_pool(&swap_db(&h.pg.admin_url, &h.pg.dbname))
        .await
        .expect("a read-only pool");
    let options = Options {
        max_mbps: 1_000,
        migration: MigrationWait {
            at_most: Duration::ZERO,
            ..MigrationWait::default()
        },
        ..options
    };
    let mut lines = Vec::new();
    let out = &mut |line| lines.push(line);
    let verified = verify(&db, bucket, &expiry_ttls(), &options, out).await;
    (verified, lines.join("\n"))
}

pub(super) async fn check_all(h: &DepotHarness) -> (Verified, String) {
    check(h, &h.cold, Options::default()).await
}

/// `run` publishes the one-file tree of `blob` without sending the blob, so its
/// record borrows it. Answers its fence key.
pub(super) async fn borrower(h: &DepotHarness, run: &str, blob: &[u8]) -> String {
    let drain = Drain::of(h, run, "build");
    let tree = Tree::of_blobs(&[hash_hex(blob)]);
    drain.tree(&tree, None).await;
    drain.publish(&tree).await;
    fence_key(&drain.fence)
}

/// Flip the byte `at` of `blob` in `pack`.
pub(super) async fn corrupt(h: &DepotHarness, pack: &str, blob: &str, at: usize) {
    let offset: i64 = sqlx::query_scalar(
        "SELECT byte_offset FROM depot_pack_members WHERE pack_key = $1 AND address = $2",
    )
    .bind(pack)
    .bind(format!("sha256:{blob}"))
    .fetch_one(&h.state.db)
    .await
    .expect("where the blob is");
    let path = h.tmp.path().join("cold").join(pack);
    let mut bytes = std::fs::read(&path).expect("read the pack");
    bytes[offset as usize + at] ^= 0xff;
    std::fs::write(&path, bytes).expect("write the pack");
}

/// The one pack of `fence` that holds `blob`.
pub(super) async fn pack_of(h: &DepotHarness, fence: &str, blob: &str) -> String {
    let mut packs = copies_of(h, blob).await;
    packs.retain(|pack| pack.contains(fence));
    assert_eq!(packs.len(), 1, "{packs:?}");
    packs.remove(0)
}

/// A healthy Depot passes: own members, a borrowed one and a directory in a
/// directory. The packs of a record that expiry may delete now are read too, and
/// its lost one is named, because a new record could borrow from it; it is no
/// damage. A record without a Run is counted and checked.
///
/// Mutations killed: a borrowed member counts as missing; a record that is about
/// to go is damage, or its packs are not read; the session can write.
#[tokio::test]
async fn a_good_depot_passes() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["owner", "borrower", "nested", "old"])
        .await;
    holder(&h, "owner", b"shared", 0).await;
    borrower(&h, "borrower", b"shared").await;
    let nested = Drain::of(&h, "nested", "build");
    nested.blob(b"deep", None).await;
    let inner = Tree::of_blobs(&[hash_hex(b"deep")]);
    let outer = Tree::over(&inner);
    nested.tree(&inner, None).await;
    nested.tree(&outer, None).await;
    nested.publish(&outer).await;
    let old = holder(&h, "old", b"old", 0).await;
    let pack = pack_of(&h, &old, &hash_hex(b"old")).await;
    std::fs::remove_file(h.tmp.path().join("cold").join(&pack)).expect("lose the old pack");
    seed_run(&h.state.db, "old", "succeeded", 3600, false).await;
    sqlx::query("DELETE FROM runs WHERE id = 'nested'")
        .execute(&h.state.db)
        .await
        .expect("lose the Run");

    let (verified, text) = check_all(&h).await;
    let want = Totals {
        checked: 3,
        leaving: 1,
        bad_packs: 1,
        ..Totals::default()
    };
    assert_eq!(
        (&verified.totals, &verified.end),
        (&want, &End::Done),
        "{text}"
    );
    assert_eq!(verified.exit_code(), 0, "{text}");
    assert!(
        text.contains("looks at 4 records and reads about"),
        "{text}"
    );
    assert!(
        text.contains("1 records belong to Runs that no longer"),
        "{text}"
    );
    assert!(
        text.contains("has a good copy that stays. This is about the records that existed"),
        "{text}"
    );
    let named = format!("BAD PACK {pack}: missing from the bucket");
    assert!(text.contains(&named), "{text}");
    assert!(
        text.contains("Look at the bucket before you set `on`"),
        "{text}"
    );
    assert!(!text.contains("Set `on` now"), "{text}");

    let db = read_only_pool(&swap_db(&h.pg.admin_url, &h.pg.dbname))
        .await
        .expect("a read-only pool");
    let write = sqlx::query("DELETE FROM depot_packs").execute(&db).await;
    assert!(write.is_err(), "the session could write");
}

/// A member that no pack holds is lost, and is named with its Run and Step. A
/// member whose only good copy is in a pack the record has no edge to is at
/// risk, and the pack is named.
///
/// Mutations killed: only the members of the packs are read, not the closure;
/// any copy counts as one that stays.
#[tokio::test]
async fn a_member_without_a_copy_that_stays_is_named() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["lost", "owner", "borrower"]).await;
    let (gone, shared) = (hash_hex(b"gone"), hash_hex(b"shared"));
    holder(&h, "lost", b"gone", 0).await;
    let owner = holder(&h, "owner", b"shared", 0).await;
    let loose = borrower(&h, "borrower", b"shared").await;
    for (sql, bind) in [
        (
            "DELETE FROM depot_pack_members WHERE address = $1",
            &format!("sha256:{gone}"),
        ),
        (
            "DELETE FROM depot_fence_borrows WHERE borrower_fence = $1",
            &loose,
        ),
    ] {
        let done = sqlx::query(sql).bind(bind).execute(&h.state.db).await;
        assert_eq!(done.expect("damage the index").rows_affected(), 1, "{sql}");
    }

    let (verified, text) = check_all(&h).await;
    assert_eq!(verified.exit_code(), 1, "{text}");
    let totals = &verified.totals;
    assert_eq!((totals.checked, totals.lost, totals.at_risk), (3, 1, 1));
    let pack = pack_of(&h, &owner, &shared).await;
    for line in [
        format!("LOST: no good copy. Run lost, Step build, Attempt a1: blob {gone}"),
        format!(
            "AT RISK: the good copy in {pack} is not kept for this record. \
             Run borrower, Step build, Attempt a1: blob {shared}"
        ),
    ] {
        assert!(text.contains(&line), "{line}\n{text}");
    }
    let stop = "set it to `report` until this is repaired";
    assert!(!text.contains(stop), "{text}");
    let expiring = Options {
        expiring: true,
        ..Options::default()
    };
    let (_, text) = check(&h, &h.cold, expiring).await;
    assert!(text.contains(stop), "{text}");
}

/// A record's own copy of a large file is corrupt near its end. With no other
/// copy the file is lost. With a good copy that nothing keeps for the record it
/// is at risk, in a pack or as the loose object the reader falls back to. With
/// one that an edge keeps it is only a bad copy, and the check passes. No read
/// asks for more than a piece of the file.
///
/// Mutations killed: a pack is trusted because it is there; only the first piece
/// is hashed; a copy is read whole after a bad one; the first good copy anywhere
/// ends the search; a bad own copy is named only if its pack sorts before the
/// good one; every bad copy is damage; loose objects are not looked at.
#[tokio::test]
async fn a_corrupt_copy_is_judged_by_what_else_stays() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["mine", "other"]).await;
    let content = vec![b'x'; 2 * PIECE_BYTES as usize + 1000];
    let blob = hash_hex(&content);
    let cold = h.tmp.path().join("cold");
    let store = StallingStore::over(&cold);
    let largest_read = store.largest_read.clone();
    let bucket = S3Storage::with_backend("cold", Arc::new(store));
    let mine = holder(&h, "mine", &content, 0).await;
    let pack = pack_of(&h, &mine, &blob).await;
    corrupt(&h, &pack, &blob, content.len() - 1).await;

    let (verified, text) = check(&h, &bucket, Options::default()).await;
    let harm = (verified.totals.lost, verified.totals.at_risk);
    assert_eq!((verified.exit_code(), harm), (1, (1, 0)), "{text}");
    assert!(text.contains(&format!("{pack}: corrupt")), "{text}");
    assert!(
        text.contains(&format!("BAD PACK {pack}: 1 of its")),
        "{text}"
    );

    let loose = cold.join("blobs").join(&blob);
    std::fs::create_dir_all(cold.join("blobs")).expect("mkdir blobs");
    std::fs::write(&loose, &content).expect("a loose object");
    let (verified, text) = check(&h, &bucket, Options::default()).await;
    let harm = (verified.totals.lost, verified.totals.at_risk);
    assert_eq!((verified.exit_code(), harm), (1, (0, 1)), "{text}");
    assert!(
        text.contains(&format!("the good copy in blobs/{blob} is not kept")),
        "{text}"
    );
    std::fs::remove_file(&loose).expect("remove the loose object");

    let other = holder(&h, "other", &content, 0).await;
    let (verified, text) = check(&h, &bucket, Options::default()).await;
    let harm = (verified.totals.lost, verified.totals.at_risk);
    assert_eq!((verified.exit_code(), harm), (1, (0, 1)), "{text}");

    sqlx::query(
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         VALUES ($1, $2, 'mine', 0), ($2, $1, 'other', 0)",
    )
    .bind(&mine)
    .bind(&other)
    .execute(&h.state.db)
    .await
    .expect("an edge each way");
    // Then the other way round, so that in one of the two the good pack's name
    // sorts first.
    let theirs = pack_of(&h, &other, &blob).await;
    for (run, bad) in [("mine", &pack), ("other", &theirs)] {
        if run == "other" {
            corrupt(&h, &pack, &blob, content.len() - 1).await;
            corrupt(&h, &theirs, &blob, content.len() - 1).await;
        }
        let (verified, text) = check(&h, &bucket, Options::default()).await;
        let want = Totals {
            checked: 2,
            bad_packs: 1,
            bad_copies: 1,
            ..Totals::default()
        };
        assert_eq!(
            (verified.exit_code(), &verified.totals),
            (0, &want),
            "{text}"
        );
        let named = format!(
            "BAD COPY of its own, another one stays. Run {run}, Step build, Attempt a1: \
             blob {blob} ({bad}: corrupt)"
        );
        assert!(text.contains(&named), "{named}\n{text}");
    }
    assert_eq!(largest_read.load(Ordering::SeqCst), PIECE_BYTES);
}

/// Expiry deletes a record and its packs between the check's look at the record
/// and its first read. That is no damage.
///
/// Mutation killed: a member that cannot be read is a finding whatever became
/// of its record.
#[tokio::test]
async fn a_record_that_expires_during_the_check_is_no_damage() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["goes"]).await;
    holder(&h, "goes", b"goes", 0).await;
    let cold = h.tmp.path().join("cold");
    let store = StallingStore::over(&cold);
    let db = h.state.db.clone();
    store.before_read.run(async move {
        seed_run(&db, "goes", "succeeded", 3600, false).await;
        let ttls = expiry_ttls();
        assert_eq!(expire_now(&db, &ttls).await, 1);
        std::fs::remove_dir_all(cold.join("packs")).expect("delete the packs");
    });
    let bucket = S3Storage::with_backend("cold", Arc::new(store));

    let (verified, text) = check(&h, &bucket, Options::default()).await;
    let want = Totals {
        expired: 1,
        ..Totals::default()
    };
    assert_eq!(
        (verified.exit_code(), &verified.totals),
        (0, &want),
        "{text}"
    );
}

/// A limited check and one that goes on after it end with 3, however good what
/// they saw is, and say that it was not everything. Together they look at each
/// record once. A limit that leaves nothing out is a full check.
///
/// Mutations killed: a limit of 0 says there is nothing to read; a part ends with
/// 0; a check that goes on repeats the last
/// record or leaves one out; it does not point at the earlier output.
#[tokio::test]
async fn a_check_of_a_part_does_not_end_with_0() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let held = three_records(&h).await;
    let part = |after: Option<&String>, limit| Options {
        after: after.cloned(),
        limit,
        ..Options::default()
    };

    let (none, text) = check(&h, &h.cold, part(None, Some(0))).await;
    assert_eq!((none.exit_code(), none.totals.checked), (3, 0), "{text}");
    assert!(
        text.contains("Without --limit this check looks at 3 records"),
        "{text}"
    );

    let (first, text) = check(&h, &h.cold, part(None, Some(1))).await;
    assert_eq!((first.exit_code(), &first.end), (3, &End::Limit), "{text}");
    assert_eq!(first.last.as_ref(), Some(&held[0].0));
    let go_on = format!("--after {}", held[0].0);
    for said in ["NOT A FULL CHECK", go_on.as_str()] {
        assert!(text.contains(said), "{said}: {text}");
    }

    let (rest, text) = check(&h, &h.cold, part(first.last.as_ref(), None)).await;
    assert_eq!((rest.exit_code(), rest.totals.checked), (3, 2), "{text}");
    for said in ["read their output too", "It reached the last record."] {
        assert!(text.contains(said), "{said}: {text}");
    }

    let (all, text) = check(&h, &h.cold, part(None, Some(3))).await;
    assert_eq!((all.exit_code(), all.totals.checked), (0, 3), "{text}");
    assert!(text.contains("Set `on` now"), "{text}");

    let expiring = Options {
        expiring: true,
        ..Options::default()
    };
    let (all, text) = check(&h, &h.cold, expiring).await;
    assert_eq!(all.exit_code(), 0, "{text}");
    assert!(!text.contains("Set `on` now"), "{text}");
    assert!(text.contains("Expiry is `on` already"), "{text}");
}

/// Without room for what the directories name, each is read again. That takes no
/// search for its copies, which asks for the size of the pack each time, and what
/// the check finds is the same, damage too.
///
/// Mutations killed: a dropped directory is searched for (as before 0.29.1); one
/// that cannot be read again is left out with all below it; the reads stop after
/// the first part of a page.
#[tokio::test]
async fn directories_that_were_dropped_are_read_again_without_a_search() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["wide"]).await;
    let drain = Drain::of(&h, "wide", "build");
    let mut dirs = Vec::new();
    for n in 0..40 {
        let file = format!("file {n}");
        drain.blob(file.as_bytes(), None).await;
        let dir = Tree::of_blobs(&[hash_hex(file.as_bytes())]);
        drain.tree(&dir, None).await;
        let entry = TreeEntry::new(format!("d{n:02}"), TreeTarget::Tree(TreeHash(dir.hash)));
        dirs.push(entry);
    }
    let root = Tree::of(dirs);
    drain.tree(&root, None).await;
    drain.publish(&root).await;
    let no_room = || Options {
        tree_bytes: Some(0),
        ..Options::default()
    };

    let store = StallingStore::over(&h.tmp.path().join("cold"));
    let heads = store.heads.clone();
    let bucket = S3Storage::with_backend("cold", Arc::new(store));
    let (verified, text) = check(&h, &bucket, no_room()).await;
    assert_eq!(
        (verified.exit_code(), verified.totals.checked),
        (0, 1),
        "{text}"
    );
    let bodies = "SELECT count(*) FROM depot_packs WHERE kind = 'body'";
    let packs: i64 = sqlx::query_scalar(bodies)
        .fetch_one(&h.state.db)
        .await
        .expect("count the packs");
    assert_eq!(heads.load(Ordering::SeqCst), packs as u64, "{text}");

    let (blob, fence) = (hash_hex(b"file 39"), fence_key(&drain.fence));
    let pack = pack_of(&h, &fence, &blob).await;
    corrupt(&h, &pack, &blob, 0).await;
    let (with_room, want) = check_all(&h).await;
    assert_eq!(with_room.totals.lost, 1, "{want}");
    let (without, text) = check(&h, &bucket, no_room()).await;
    assert_eq!((without.totals, text), (with_room.totals, want));
}

/// The bucket does not answer for one record's pack. The record is named, the
/// others are checked, and the check ends with 2 and no finding. The key to go on
/// from lies before that record. When it answers
/// for none, the check does not try them all.
///
/// Mutations killed: one record stops every check; a silent store counts as lost
/// members; a record that could not be checked is forgotten in the exit code, or left
/// out by the check that goes on.
#[tokio::test]
async fn a_record_that_cannot_be_checked_does_not_stop_the_others() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let held = three_records(&h).await;
    let store = StallingStore::over(&h.tmp.path().join("cold"));
    let down_for = store.down_for.clone();
    let bucket = S3Storage::with_backend("cold", Arc::new(store));
    let (fence, blob, run) = &held[1];
    *down_for.lock().expect("down_for") = Some(pack_of(&h, fence, blob).await);

    let (verified, text) = check(&h, &bucket, Options::default()).await;
    let want = Totals {
        checked: 2,
        unchecked: 1,
        ..Totals::default()
    };
    assert_eq!(
        (verified.exit_code(), &verified.totals),
        (2, &want),
        "{text}"
    );
    let named = format!("NOT CHECKED. Run {run}, Step build, Attempt a1: the bucket");
    assert!(text.contains(&named), "{text}");
    assert_eq!(verified.last.as_ref(), Some(&held[0].0), "{text}");

    sqlx::query("UPDATE depot_drain_records SET record = record - 'root' - 'pruned_root'")
        .execute(&h.state.db)
        .await
        .expect("damage every record");
    let (verified, text) = check(&h, &h.cold, Options::default()).await;
    assert!(matches!(verified.end, End::Stopped(_)), "{text}");
    assert_eq!((verified.exit_code(), verified.last), (2, None), "{text}");
}

/// The record needs a file of `far`, and its only edge is to `near`, which has
/// one to `middle`, and that one to `far`. When `depot repair-records` marked the edge,
/// the way counts, although the others have no mark. Without a mark on its own
/// edge the file is at risk, whatever mark is further on.
///
/// Mutations killed: only direct owners count; an unmarked edge leads further,
/// which hides a lost edge; the way ends at the first unmarked one (red team F7).
#[tokio::test]
async fn a_marked_edge_leads_to_what_its_owner_borrows() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    h.runs_of_one_org(&["far", "middle", "near", "borrower"])
        .await;
    let far = holder(&h, "far", b"shared", 0).await;
    let middle = holder(&h, "middle", b"middle", 0).await;
    let near = holder(&h, "near", b"near", 0).await;
    let mine = borrower(&h, "borrower", b"shared").await;
    // Whatever the clocks of the Depot and of Postgres say, none is older.
    sqlx::query("UPDATE depot_borrow_tracking_epoch SET epoch = 0")
        .execute(db)
        .await
        .expect("an early epoch");
    let clear = "DELETE FROM depot_fence_borrows WHERE borrower_fence <> '#complete'";
    for (marked, exit) in [(&mine, 0), (&near, 1)] {
        sqlx::query(clear).execute(db).await.expect("clear");
        for (from, to) in [(&mine, &near), (&near, &middle), (&middle, &far)] {
            sqlx::query(
                "INSERT INTO depot_fence_borrows \
                     (borrower_fence, owner_fence, run, created_at, via_chain) \
                 VALUES ($1, $2, 'r', 0, $3)",
            )
            .bind(from)
            .bind(to)
            .bind(from == marked)
            .execute(db)
            .await
            .expect("an edge");
        }
        let (verified, text) = check_all(&h).await;
        assert_eq!(verified.exit_code(), exit, "{text}");
        assert_eq!(verified.totals.at_risk, exit as u64, "{text}");
    }
}

/// A table that is not whole says nothing about what stays: the check ends
/// instead of calling files good or at risk.
#[tokio::test]
async fn without_the_mark_nothing_is_judged() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["one"]).await;
    holder(&h, "one", b"one", 0).await;
    sqlx::query("TRUNCATE depot_fence_borrows")
        .execute(&h.state.db)
        .await
        .expect("empty the table");
    let (verified, text) = check_all(&h).await;
    assert_eq!(verified.exit_code(), 2, "{text}");
    assert_eq!(verified.totals.at_risk, 0, "{text}");
    assert!(text.contains("#complete"), "{text}");

    // Before a server of this version migrated the database (red team C6).
    sqlx::query("ALTER TABLE depot_fence_borrows DROP COLUMN via_chain")
        .execute(&h.state.db)
        .await
        .expect("as before the migration");
    let (verified, text) = check_all(&h).await;
    assert_eq!(verified.exit_code(), 2, "{text}");
    assert!(text.contains("no server of this version"), "{text}");
    assert!(!text.contains("NOT CHECKED"), "{text}");
}

/// Three Runs that share nothing: fence key, blob and Run, in the order of the
/// check.
async fn three_records(h: &DepotHarness) -> Vec<(String, String, &'static str)> {
    let runs = ["r1", "r2", "r3"];
    h.runs_of_one_org(&runs).await;
    let mut held = Vec::new();
    for run in runs {
        let fence = holder(h, run, run.as_bytes(), 0).await;
        held.push((fence, hash_hex(run.as_bytes()), run));
    }
    held.sort();
    held
}
