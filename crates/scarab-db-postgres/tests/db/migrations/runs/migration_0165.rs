//! Migration 0165 (`depot_fence_borrows.via_chain` and the row `#complete`) and
//! its revert, against real Postgres (git-bug d34026b). Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0165_revert.sql");

async fn rows(pool: &PgPool) -> Vec<(String, bool)> {
    sqlx::query_as("SELECT borrower_fence, via_chain FROM depot_fence_borrows ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Rows from before get no mark, and an older server beside the new one still
/// writes. A rollback and another upgrade keep what `depot repair-records` wrote.
///
/// Mutations killed: a revert that drops the column, after which the next
/// upgrade would call every marked row unmarked; a second `#complete`.
#[tokio::test]
async fn migration_0165_marks_the_table_whole_and_survives_a_rollback() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    for m in MIGRATOR.iter().filter(|m| m.version < 165) {
        sqlx::raw_sql(&m.sql)
            .execute(&pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
    let edge = "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at)
                VALUES ($1, 'owner', 'r', $2)";
    let write = |fence: &'static str, at: i64| sqlx::query(edge).bind(fence).bind(at);
    write("before", 1).execute(&pool).await.unwrap();
    let migration = MIGRATOR.iter().find(|m| m.version == 165).unwrap();
    sqlx::raw_sql(&migration.sql).execute(&pool).await.unwrap();
    write("older-server", 2).execute(&pool).await.unwrap();
    let mark = |fence: &str, marked| (fence.to_string(), marked);
    let mut want = vec![
        mark("#complete", false),
        mark("before", false),
        mark("older-server", false),
    ];
    assert_eq!(rows(&pool).await, want);
    tdb.cleanup().await;

    let tdb = fresh_db().await.expect("a database, as before");
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    write("before", 1).execute(&pool).await.unwrap();
    sqlx::query("UPDATE depot_fence_borrows SET via_chain = TRUE WHERE borrower_fence = 'before'")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    }
    write("older-server", 2).execute(&pool).await.unwrap();
    db.migrate().await.unwrap();
    want[1].1 = true;
    assert_eq!(rows(&pool).await, want);
    tdb.cleanup().await;
}
