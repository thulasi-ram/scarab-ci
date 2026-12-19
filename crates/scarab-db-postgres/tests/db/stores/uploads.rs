//! `UploadStore` (migration 0144): one contract run against the in-memory
//! store and Postgres, and the sweep's delete against a Run's claim on
//! Postgres. The Postgres tests skip cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset, and fail when `SCARAB_TEST_REQUIRE_PG=1` (CI).

use std::sync::Arc;

use crate::common::{fresh_db, wait_until_blocked};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{Inserted, SignedInVia, Upload, UploadStore, UploadTotals};
use scarab_engine::{RunId, Timestamp};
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
    let Some(tdb) = fresh_db().await else {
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
    let Some(tdb) = fresh_db().await else {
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
    let Some(tdb) = fresh_db().await else {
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
    let Some(tdb) = fresh_db().await else {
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
