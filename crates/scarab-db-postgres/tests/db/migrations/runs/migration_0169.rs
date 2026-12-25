//! Migration 0169 (`outbox_pending_kind_idx`) and its revert. Skips cleanly
//! when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0169_revert.sql");

/// The valid indexes on `outbox` whose names say pending, by name.
async fn pending_indexes(pool: &sqlx::PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
         WHERE i.indrelid = 'outbox'::regclass AND i.indisvalid AND c.relname LIKE '%pending%'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Kills: a revert that leaves the older server's outbox without an index, or
/// the migration's row behind (that server refuses to start), or that fails
/// when it is run again.
#[tokio::test]
async fn the_0169_revert_builds_the_old_index_and_the_migration_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    }
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 169")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    assert_eq!(pending_indexes(&pool).await, ["idx_outbox_pending"]);
    db.migrate().await.expect("0169 runs again");
    assert_eq!(pending_indexes(&pool).await, ["outbox_pending_kind_idx"]);
    tdb.cleanup().await;
}
