//! Migration 0178 (the log of sign-ins) and its revert. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0178_revert.sql");

/// Kills: a revert that leaves the table or the migration's row behind (the
/// older server refuses to start, or 0178 cannot run again), or that fails
/// when it is run again.
#[tokio::test]
async fn the_0178_revert_runs_twice_and_the_migration_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&tdb.pool).await.unwrap();
    }
    let left: (Option<String>, i64) = sqlx::query_as(
        "SELECT to_regclass('sign_ins')::text,
                (SELECT count(*) FROM _sqlx_migrations WHERE version = 178)",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(left, (None, 0));
    db.migrate().await.expect("0178 runs again");
    tdb.cleanup().await;
}
