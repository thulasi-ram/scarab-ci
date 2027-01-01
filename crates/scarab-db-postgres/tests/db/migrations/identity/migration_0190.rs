//! The revert of migration 0190 (a removed person) against real Postgres.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0190_revert.sql");

/// Kills: a revert that forgets who was removed, so that the next upgrade lets
/// them sign in; one that leaves its version, which an older server refuses to
/// start on; one that fails when it is run again; and a migration that cannot
/// run a second time.
#[tokio::test]
async fn a_rollback_and_a_second_upgrade_keep_who_was_removed() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::query(
        "INSERT INTO principals (id, handle, created_at, claimed_at, removed_at, removed_by)
         VALUES ('p', 'github:ada', 0, 1, 7, 'root')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&tdb.pool).await.unwrap();
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 190")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.migrate().await.expect("0190 runs again");
    let removed = db.removed_people().await.unwrap();
    assert_eq!((removed[0].id.as_str(), removed[0].removed_at), ("p", 7));
    tdb.cleanup().await;
}
