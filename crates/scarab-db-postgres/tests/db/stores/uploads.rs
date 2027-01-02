//! `UploadStore` (migrations 0144, 0145) and `RunFileStore` (0145): one
//! contract run against the in-memory store and Postgres, and the sweep's
//! delete and release, and two claims, against each other on Postgres. The
//! Postgres tests skip cleanly when `SCARAB_TEST_DATABASE_URL` is unset, and
//! fail when `SCARAB_TEST_REQUIRE_PG=1` (CI).

use std::sync::Arc;

use crate::common::{blocked_count, migrated_db, wait_until_blocked};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{
    Claim, Inserted, RunFileRoot, SignedInVia, Upload, UploadOwner, UploadStore, UploadTotals,
};
use scarab_engine::stores::*;
use scarab_engine::{DbError, RunId, Timestamp};
use scarab_testkit::InMemoryDb;

/// Upload `id` of `uploader`, `size` bytes, expiring at `expires_at`,
/// claimed by `claimed` when given.
fn upload(id: &str, uploader: &str, size: u64, expires_at: i64, claimed: Option<&str>) -> Upload {
    Upload {
        id: id.into(),
        org: "acme".into(),
        project: "Web".into(),
        object_key: format!("uploads/{id}"),
        sha256: "a".repeat(64),
        size,
        filename: format!("{id}.md"),
        uploader: uploader.into(),
        signed_in_via: SignedInVia::ApiToken,
        api_token_id: Some("tok-1".into()),
        created_at: Timestamp(1),
        expires_at: Timestamp(expires_at),
        claimed_by_run: claimed.map(|r| RunId(r.into())),
    }
}

/// Kills: a read that loses a column; a second row under one id; a count
/// that includes claimed, expired or another person's Uploads; a sweep that
/// takes a claimed row, an unexpired row, a row expiring exactly at the
/// cutoff, or more than its limit, or the later expiry before the earlier.
async fn contract(db: &dyn UploadStore) {
    let a = upload("a", "amy", 10, 100, None);
    let b = upload("b", "amy", 20, 200, None);
    let c = upload("c", "amy", 40, 50, Some("r1"));
    let d = upload("d", "amy", 80, 150, None);
    let e = upload("e", "bob", 160, 300, None);
    for u in [&a, &b, &c, &d, &e] {
        db.insert_upload(u, UploadTotals::UNLIMITED).await.unwrap();
    }
    assert!(
        db.insert_upload(&a, UploadTotals::UNLIMITED).await.is_err(),
        "a second row with one id"
    );
    assert_eq!(db.upload("a").await.unwrap(), Some(a.clone()));
    assert_eq!(db.upload("c").await.unwrap(), Some(c.clone()));
    assert_eq!(db.upload("nope").await.unwrap(), None);

    // At 120: amy's b (200) and d (150); a has expired, c is claimed, e is bob's.
    assert_eq!(
        db.unclaimed_uploads_of("amy", Timestamp(120))
            .await
            .unwrap(),
        UploadTotals {
            count: 2,
            bytes: 100
        }
    );

    // Before 150, at most one: a. d expires at 150 exactly and stays; c is claimed.
    let taken = db
        .take_expired_unclaimed_uploads(Timestamp(150), 1)
        .await
        .unwrap();
    assert_eq!(taken, vec![a.clone()]);
    let taken = db
        .take_expired_unclaimed_uploads(Timestamp(150), 10)
        .await
        .unwrap();
    assert!(taken.is_empty(), "{taken:?}");

    // Before 1000, at most one: d (150) goes before b (200).
    let taken = db
        .take_expired_unclaimed_uploads(Timestamp(1000), 1)
        .await
        .unwrap();
    assert_eq!(taken, vec![d]);
    let mut taken = db
        .take_expired_unclaimed_uploads(Timestamp(1000), 10)
        .await
        .unwrap();
    taken.sort_by(|x, y| x.id.cmp(&y.id));
    assert_eq!(taken, vec![b, e]);
    assert_eq!(db.upload("a").await.unwrap(), None);
    assert_eq!(
        db.upload("c").await.unwrap(),
        Some(c),
        "a claimed Upload is kept, expired or not"
    );
}

#[tokio::test]
async fn upload_store_contract_in_memory() {
    contract(&InMemoryDb::new()).await;
}

#[tokio::test]
async fn upload_store_contract_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    contract(&db).await;
    tdb.cleanup().await;
}

/// The insert counts the uploader's unclaimed, unexpired Uploads and
/// stores the new one only within the limit; a forgotten Upload stops
/// counting, a claimed one is never forgotten.
/// Kills: a limit that counts claimed or expired rows, or another person's;
/// a byte limit that leaves out the new file, or is off by one; a refused
/// insert that stores the row anyway; `forget_upload` deleting a claimed
/// row.
async fn insert_limit_contract(db: &dyn UploadStore) {
    let limit = UploadTotals {
        count: 2,
        bytes: 25,
    };
    // Rows that never count: expired at the new rows' `created_at` (1), and claimed.
    db.insert_upload(&upload("old", "amy", 100, 1, None), UploadTotals::UNLIMITED)
        .await
        .unwrap();
    db.insert_upload(
        &upload("cl", "amy", 100, 900, Some("r1")),
        UploadTotals::UNLIMITED,
    )
    .await
    .unwrap();
    let insert = |id: &'static str, size: u64| async move {
        db.insert_upload(&upload(id, "amy", size, 200, None), limit)
            .await
            .unwrap()
    };
    assert_eq!(insert("a", 10).await, Inserted::Stored);
    assert_eq!(insert("big", 16).await, Inserted::OverLimit, "10 + 16 > 25");
    assert_eq!(db.upload("big").await.unwrap(), None);
    assert_eq!(insert("b", 15).await, Inserted::Stored, "10 + 15 = 25");
    assert_eq!(insert("c", 0).await, Inserted::OverLimit, "two held");
    assert_eq!(
        db.insert_upload(&upload("bob-1", "bob", 25, 200, None), limit)
            .await
            .unwrap(),
        Inserted::Stored,
        "bob's count is his own"
    );

    db.forget_upload("cl").await.unwrap();
    assert!(
        db.upload("cl").await.unwrap().is_some(),
        "a claimed Upload stays"
    );
    db.forget_upload("b").await.unwrap();
    db.forget_upload("nope").await.unwrap();
    assert_eq!(db.upload("b").await.unwrap(), None);
    assert_eq!(insert("c", 0).await, Inserted::Stored);
}

#[tokio::test]
async fn upload_insert_limit_in_memory() {
    insert_limit_contract(&InMemoryDb::new()).await;
}

#[tokio::test]
async fn upload_insert_limit_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    insert_limit_contract(&db).await;
    tdb.cleanup().await;
}

/// Eight inserts of one person at once against a limit of two store
/// exactly two.
/// Kills: a count and an insert that are two steps, where every insert
/// counts the rows before any of them commits.
#[tokio::test]
async fn concurrent_inserts_never_pass_the_limit_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    let limit = UploadTotals {
        count: 2,
        bytes: u64::MAX,
    };
    let mut inserts = tokio::task::JoinSet::new();
    for i in 0..8 {
        let db = db.clone();
        inserts.spawn(async move {
            db.insert_upload(&upload(&format!("u{i}"), "amy", 1, 200, None), limit)
                .await
                .unwrap()
        });
    }
    let mut stored = 0;
    while let Some(done) = inserts.join_next().await {
        if done.unwrap() == Inserted::Stored {
            stored += 1;
        }
    }
    assert_eq!(stored, 2);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM uploads")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(rows, 2);
    tdb.cleanup().await;
}

/// A Run's claim holds the Upload's row lock (its transaction is still
/// open) when the sweep's delete reaches the row. The delete waits, the
/// claim commits, and the delete then finds the row claimed: it takes
/// nothing, and the row stays with its Run.
/// Kills: `DELETE … USING (unlocked CTE)` with only `u.id = d.id` in the
/// outer WHERE. Under READ COMMITTED Postgres re-reads the updated row after
/// the wait but re-checks only that join, so it would delete the claimed
/// row and answer it.
#[tokio::test]
async fn the_sweep_never_deletes_an_upload_a_claim_holds() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = Arc::new(PostgresDb::with_pool(pool.clone()));
    db.migrate().await.unwrap();
    db.insert_upload(&upload("u1", "amy", 10, 100, None), UploadTotals::UNLIMITED)
        .await
        .unwrap();

    // The claim, as a Run's creation makes it: unexpired at its own clock.
    let mut claim = pool.begin().await.unwrap();
    let claimed = sqlx::query(
        "UPDATE uploads SET claimed_by_run = 'r1'
         WHERE id = 'u1' AND claimed_by_run IS NULL AND expires_at > 50",
    )
    .execute(&mut *claim)
    .await
    .unwrap();
    assert_eq!(claimed.rows_affected(), 1);

    let sweep = {
        let db = db.clone();
        tokio::spawn(async move { db.take_expired_unclaimed_uploads(Timestamp(1000), 10).await })
    };
    wait_until_blocked(&pool, "%WITH doomed%").await;
    claim.commit().await.unwrap();

    let taken = sweep.await.unwrap().unwrap();
    assert!(
        taken.is_empty(),
        "the sweep took a claimed Upload: {taken:?}"
    );
    let row = db.upload("u1").await.unwrap().expect("the row stays");
    assert_eq!(row.claimed_by_run, Some(RunId("r1".into())));
    tdb.cleanup().await;
}

/// `uploader`'s Upload `id` for `org`/`project`, expiring at `expires_at`,
/// claimed by `claimed` when given.
fn upload_in(
    id: &str,
    uploader: &str,
    org: &str,
    project: &str,
    expires_at: i64,
    claimed: Option<&str>,
) -> Upload {
    Upload {
        org: org.into(),
        project: project.into(),
        ..upload(id, uploader, 1, expires_at, claimed)
    }
}

/// A Run row being created, as the first write of a Run's creation makes it.
async fn creating_run(db: &dyn Db, run: &str) -> RunId {
    let run = RunId(run.into());
    db.begin_run_creation(&run, 1, 1, Timestamp(1))
        .await
        .unwrap();
    run
}

/// A Run whose creation the sweep failed: still `creating`, now Failed.
async fn ended_creation(db: &dyn Db, run: &str) -> RunId {
    let run = creating_run(db, run).await;
    scarab_engine::fail_run_creation(db, &run, "stopped".into(), Timestamp(2))
        .await
        .unwrap();
    run
}

/// A Run whose creation finished: Pending, no longer `creating`.
async fn finished_creation(db: &dyn Db, run: &str) -> RunId {
    let run = creating_run(db, run).await;
    assert!(db.finish_run_creation(&run).await.unwrap());
    run
}

async fn claimed_by(db: &dyn Db, id: &str) -> Option<RunId> {
    db.upload(id)
        .await
        .unwrap()
        .expect("the row")
        .claimed_by_run
}

fn ids(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

fn file_root(param: &str, path: &str, root: &str) -> RunFileRoot {
    RunFileRoot {
        param: param.into(),
        path: path.into(),
        root: root.into(),
        upload_id: Some(format!("up-{param}")),
        from_run: None,
    }
}

/// A claim takes every Upload it names or none; it takes only the owner's
/// unexpired, unclaimed Uploads of the Run's Project, while the Run is
/// being created; the org and Project compare ignoring ASCII case. The
/// release frees only the named Run's claims, and none once its creation
/// finished. A Run's file roots come back in path order, byte-wise, and a
/// second row for one (param, path) is refused with the rows beside it.
/// Kills: a claim that takes some and leaves the rest; one that skips the
/// uploader, org, Project, expiry (or takes an Upload expiring exactly
/// now), the `claimed_by_run IS NULL` compare-and-set, or the Run's state;
/// a repeated id claimed once and answered as all; an exact org or Project
/// compare that refuses a dispatch spelled `ACME`; a release that frees
/// another Run's claim, or a finished creation's; roots in insertion or
/// locale order; a partial insert; a `from_run` bound out of order (into
/// `upload_id`) or not read back.
async fn claim_contract(db: &dyn Db) {
    let rows = [
        upload_in("u1", "amy", "acme", "Web", 200, None),
        upload_in("u2", "amy", "acme", "Web", 200, None),
        upload_in("u3", "amy", "acme", "Web", 200, None),
        upload_in("now", "amy", "acme", "Web", 100, None),
        upload_in("bob", "bob", "acme", "Web", 200, None),
        upload_in("proj", "amy", "acme", "api", 200, None),
        upload_in("org", "amy", "beta", "Web", 200, None),
        upload_in("taken", "amy", "acme", "Web", 200, Some("r0")),
    ];
    for u in &rows {
        db.insert_upload(u, UploadTotals::UNLIMITED).await.unwrap();
    }
    let r1 = creating_run(db, "r1").await;
    let r2 = creating_run(db, "r2").await;
    let done = finished_creation(db, "done").await;
    let failed = ended_creation(db, "failed").await;
    let owner = UploadOwner {
        uploader: "amy".into(),
        org: "ACME".into(),
        project: "web".into(),
    };
    let now = Timestamp(100);

    assert_eq!(
        db.claim_uploads(&[], &r1, &owner, now).await.unwrap(),
        Claim::Claimed
    );
    for (bad, why) in [
        ("bob", "another person's"),
        ("proj", "another Project's"),
        ("org", "another org's"),
        ("now", "expiring exactly now"),
        ("taken", "claimed by another Run"),
        ("nope", "no such Upload"),
        ("u3", "named twice"),
    ] {
        assert_eq!(
            db.claim_uploads(&ids(&["u3", bad]), &r2, &owner, now)
                .await
                .unwrap(),
            Claim::Lost,
            "u3 with {why}"
        );
    }
    for (run, why) in [(&done, "finished"), (&failed, "ended")] {
        assert_eq!(
            db.claim_uploads(&ids(&["u3"]), run, &owner, now)
                .await
                .unwrap(),
            Claim::Lost,
            "a Run whose creation {why}"
        );
    }
    assert_eq!(claimed_by(db, "u3").await, None, "nothing was taken");
    assert_eq!(claimed_by(db, "taken").await, Some(RunId("r0".into())));

    // Named out of id order, as ACME/web: both claimed by r1.
    assert_eq!(
        db.claim_uploads(&ids(&["u2", "u1"]), &r1, &owner, now)
            .await
            .unwrap(),
        Claim::Claimed
    );
    assert_eq!(claimed_by(db, "u1").await, Some(r1.clone()));
    assert_eq!(claimed_by(db, "u2").await, Some(r1.clone()));
    assert_eq!(
        db.claim_uploads(&ids(&["u1"]), &r2, &owner, now)
            .await
            .unwrap(),
        Claim::Lost,
        "a claimed Upload is never taken again"
    );
    assert_eq!(
        db.claim_uploads(&ids(&["u3"]), &r2, &owner, now)
            .await
            .unwrap(),
        Claim::Claimed
    );
    assert_eq!(claimed_by(db, "u3").await, Some(r2.clone()));

    // The release is r1's alone.
    assert_eq!(db.release_upload_claims(&r1).await.unwrap(), 2);
    assert_eq!(db.release_upload_claims(&r1).await.unwrap(), 0);
    assert_eq!(claimed_by(db, "u1").await, None);
    assert_eq!(claimed_by(db, "u2").await, None);
    assert_eq!(claimed_by(db, "u3").await, Some(r2.clone()));
    assert_eq!(claimed_by(db, "taken").await, Some(RunId("r0".into())));

    // A Run whose creation finished keeps its Uploads: a late release
    // from its creation frees nothing.
    assert!(db.finish_run_creation(&r2).await.unwrap());
    assert_eq!(db.release_upload_claims(&r2).await.unwrap(), 0);
    assert_eq!(claimed_by(db, "u3").await, Some(r2.clone()));
    // One whose creation failed gives them back.
    let rf = creating_run(db, "rf").await;
    assert_eq!(
        db.claim_uploads(&ids(&["u1"]), &rf, &owner, now)
            .await
            .unwrap(),
        Claim::Claimed
    );
    scarab_engine::fail_run_creation(db, &rf, "stopped".into(), Timestamp(2))
        .await
        .unwrap();
    assert_eq!(db.release_upload_claims(&rf).await.unwrap(), 1);
    assert_eq!(claimed_by(db, "u1").await, None);

    // File roots.
    assert!(db.run_file_roots(&r1).await.unwrap().is_empty());
    let a = file_root("notes", "a.md", "t-a");
    let b = file_root("cfg", "B.md", "t-b");
    // One input at two paths; the second a reused file, which records the
    // Run it came from beside the original Upload.
    let z = RunFileRoot {
        from_run: Some(RunId("r0".into())),
        ..file_root("notes", "z/b.md", "t-z")
    };
    db.insert_run_file_roots(&r1, &[z.clone(), a.clone()], now)
        .await
        .unwrap();
    db.insert_run_file_roots(&r1, std::slice::from_ref(&b), now)
        .await
        .unwrap();
    db.insert_run_file_roots(&r1, &[], now).await.unwrap();
    let dup = db
        .insert_run_file_roots(
            &r1,
            &[
                file_root("x", "c.md", "t-c"),
                file_root("notes", "a.md", "t-a2"),
            ],
            now,
        )
        .await;
    assert!(matches!(dup, Err(DbError::Conflict)), "{dup:?}");
    assert_eq!(db.run_file_roots(&r1).await.unwrap(), vec![b, a, z]);
    assert!(db.run_file_roots(&r2).await.unwrap().is_empty());
}

#[tokio::test]
async fn upload_claim_contract_in_memory() {
    claim_contract(&InMemoryDb::new()).await;
}

#[tokio::test]
async fn upload_claim_contract_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    claim_contract(&db).await;
    tdb.cleanup().await;
}

/// The sweep's release arm frees the claims of Runs that ended while being
/// created, earliest expiry first, at most `limit`, among Uploads that
/// expire after `after`; a Run still being created and one whose creation
/// finished keep theirs.
/// Kills: a release arm that reads `status <> 'pending'` without
/// `creating` (it would free a finished Run's Upload, once it ran), or
/// `creating` without the status (it would free a live creation's claim
/// mid-copy), or ignores the window or the limit.
async fn release_arm_contract(db: &dyn Db) {
    let live = creating_run(db, "live").await;
    let done = finished_creation(db, "done").await;
    let ended = ended_creation(db, "ended").await;
    for u in [
        upload_in("e2", "amy", "acme", "Web", 400, Some("ended")),
        upload_in("e1", "amy", "acme", "Web", 300, Some("ended")),
        upload_in("old", "amy", "acme", "Web", 100, Some("ended")),
        upload_in("l1", "amy", "acme", "Web", 300, Some("live")),
        upload_in("d1", "amy", "acme", "Web", 300, Some("done")),
    ] {
        db.insert_upload(&u, UploadTotals::UNLIMITED).await.unwrap();
    }
    let after = Timestamp(100);
    assert_eq!(
        db.release_claims_of_ended_creations(after, 1)
            .await
            .unwrap(),
        1
    );
    assert_eq!(claimed_by(db, "e1").await, None, "the earlier expiry first");
    assert_eq!(claimed_by(db, "e2").await, Some(ended.clone()));
    assert_eq!(
        db.release_claims_of_ended_creations(after, 10)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        db.release_claims_of_ended_creations(after, 10)
            .await
            .unwrap(),
        0
    );
    assert_eq!(claimed_by(db, "e2").await, None);
    assert_eq!(
        claimed_by(db, "old").await,
        Some(ended),
        "outside the window"
    );
    assert_eq!(claimed_by(db, "l1").await, Some(live), "being created");
    assert_eq!(claimed_by(db, "d1").await, Some(done), "creation finished");
}

#[tokio::test]
async fn upload_release_arm_contract_in_memory() {
    release_arm_contract(&InMemoryDb::new()).await;
}

/// On Postgres also: a finished creation whose Run then succeeded keeps
/// its claim.
#[tokio::test]
async fn upload_release_arm_contract_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    release_arm_contract(&db).await;
    sqlx::query("UPDATE runs SET status = 'succeeded' WHERE id = 'done'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(
        db.release_claims_of_ended_creations(Timestamp(100), 10)
            .await
            .unwrap(),
        0
    );
    assert_eq!(claimed_by(&db, "d1").await, Some(RunId("done".into())));
    tdb.cleanup().await;
}

/// The release arm reaches an Upload whose claim another transaction is
/// moving from an ended creation to a live Run's. It waits on the row,
/// the move commits, and it then finds the row claimed by the live Run:
/// it frees nothing.
/// Kills: an UPDATE that re-checks only `u.id = f.id` against the locked
/// CTE. Under READ COMMITTED Postgres re-reads the moved row after the wait
/// but re-checks only the outer WHERE, so it would free the live Run's
/// claim.
#[tokio::test]
async fn the_release_arm_never_frees_a_live_runs_claim() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = Arc::new(PostgresDb::with_pool(pool.clone()));
    db.migrate().await.unwrap();
    ended_creation(db.as_ref(), "r1").await;
    let r2 = creating_run(db.as_ref(), "r2").await;
    db.insert_upload(
        &upload_in("u1", "amy", "acme", "Web", 300, Some("r1")),
        UploadTotals::UNLIMITED,
    )
    .await
    .unwrap();

    let mut moving = pool.begin().await.unwrap();
    sqlx::query("UPDATE uploads SET claimed_by_run = 'r2' WHERE id = 'u1'")
        .execute(&mut *moving)
        .await
        .unwrap();
    let release = {
        let db = db.clone();
        tokio::spawn(async move {
            db.release_claims_of_ended_creations(Timestamp(100), 10)
                .await
        })
    };
    wait_until_blocked(&pool, "%WITH freed%").await;
    moving.commit().await.unwrap();

    assert_eq!(release.await.unwrap().unwrap(), 0);
    assert_eq!(claimed_by(db.as_ref(), "u1").await, Some(r2));
    tdb.cleanup().await;
}

/// Wait until at least `n` backends of the pool's database are blocked on
/// a lock running a query like `like`: [`wait_until_blocked`] for more than
/// one waiter.
async fn wait_until_blocked_n(pool: &sqlx::PgPool, like: &str, n: i64) {
    for _ in 0..200 {
        if blocked_count(pool, like).await >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("fewer than {n} queries like {like:?} blocked on a lock within 5 s");
}

const CLAIM_QUERY: &str = "%WITH want%";

fn amy() -> UploadOwner {
    UploadOwner {
        uploader: "amy".into(),
        org: "acme".into(),
        project: "Web".into(),
    }
}

/// Spawn a claim of `names` for `run`.
fn spawn_claim(
    db: &Arc<PostgresDb>,
    names: &[&str],
    run: &RunId,
) -> tokio::task::JoinHandle<Result<Claim, DbError>> {
    let (db, names, run) = (db.clone(), ids(names), run.clone());
    tokio::spawn(async move { db.claim_uploads(&names, &run, &amy(), Timestamp(100)).await })
}

/// Exactly one of two claims answers `Claimed`, the other `Lost`, and
/// neither an error.
async fn one_wins(
    a: tokio::task::JoinHandle<Result<Claim, DbError>>,
    b: tokio::task::JoinHandle<Result<Claim, DbError>>,
) {
    let (a, b) = (a.await.unwrap(), b.await.unwrap());
    let won = |c: &Result<Claim, DbError>| matches!(c, Ok(Claim::Claimed));
    let lost = |c: &Result<Claim, DbError>| matches!(c, Ok(Claim::Lost));
    assert!(
        (won(&a) && lost(&b)) || (lost(&a) && won(&b)),
        "one claim wins, one loses, neither errs: {a:?} / {b:?}"
    );
}

/// Two Runs claim one Upload while a third transaction holds its row. Both
/// wait; when it lets go, one takes the Upload and the other is told it
/// lost.
/// Kills: a claim that does not re-check `claimed_by_run IS NULL` after the
/// wait (both would answer Claimed, the second overwriting the first).
#[tokio::test]
async fn two_claims_of_one_upload_one_wins_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = Arc::new(PostgresDb::with_pool(pool.clone()));
    db.migrate().await.unwrap();
    let r1 = creating_run(db.as_ref(), "r1").await;
    let r2 = creating_run(db.as_ref(), "r2").await;
    db.insert_upload(
        &upload_in("u1", "amy", "acme", "Web", 300, None),
        UploadTotals::UNLIMITED,
    )
    .await
    .unwrap();

    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM uploads WHERE id = 'u1' FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let a = spawn_claim(&db, &["u1"], &r1);
    let b = spawn_claim(&db, &["u1"], &r2);
    wait_until_blocked_n(&pool, CLAIM_QUERY, 2).await;
    hold.rollback().await.unwrap();

    one_wins(a, b).await;
    let holder = claimed_by(db.as_ref(), "u1").await;
    assert!(holder == Some(r1) || holder == Some(r2), "{holder:?}");
    tdb.cleanup().await;
}

/// Two Runs claim the same two Uploads, named in opposite orders, while a
/// third transaction holds the second by id. The rows were inserted, and
/// expire, in the order opposite to their ids. Both claims lock in id
/// order, so they queue instead of deadlocking: one takes both, the other
/// is told it lost, and neither is an error.
/// Kills: a claim that locks in the order it was given, in insertion
/// order or in expiry order (Postgres would break the deadlock by failing
/// one claim with an error).
#[tokio::test]
async fn two_claims_in_opposite_orders_never_deadlock_on_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = Arc::new(PostgresDb::with_pool(pool.clone()));
    db.migrate().await.unwrap();
    let r1 = creating_run(db.as_ref(), "r1").await;
    let r2 = creating_run(db.as_ref(), "r2").await;
    for u in [
        upload_in("u2", "amy", "acme", "Web", 400, None),
        upload_in("u1", "amy", "acme", "Web", 500, None),
    ] {
        db.insert_upload(&u, UploadTotals::UNLIMITED).await.unwrap();
    }

    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM uploads WHERE id = 'u2' FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let a = spawn_claim(&db, &["u1", "u2"], &r1);
    let b = spawn_claim(&db, &["u2", "u1"], &r2);
    wait_until_blocked_n(&pool, CLAIM_QUERY, 2).await;
    hold.rollback().await.unwrap();

    one_wins(a, b).await;
    let (h1, h2) = (
        claimed_by(db.as_ref(), "u1").await,
        claimed_by(db.as_ref(), "u2").await,
    );
    assert_eq!(h1, h2, "both Uploads went to one Run");
    assert!(h1 == Some(r1) || h1 == Some(r2), "{h1:?}");
    tdb.cleanup().await;
}
