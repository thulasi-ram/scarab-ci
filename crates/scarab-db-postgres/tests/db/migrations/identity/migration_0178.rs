//! Migrations 0178 (the log of sign-ins) and 0179 (the event relay's places)
//! and their reverts. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

/// Newest first, as a rollback runs them, each with a table it drops.
const REVERTS: [(i64, &str, &str); 3] = [
    (
        179,
        "event_relay_cursors",
        include_str!("../../../../rollback/0179_revert.sql"),
    ),
    (
        179,
        "event_relay_refused",
        include_str!("../../../../rollback/0179_revert.sql"),
    ),
    (
        178,
        "sign_ins",
        include_str!("../../../../rollback/0178_revert.sql"),
    ),
];

/// Kills: a revert that leaves a table or the migration's row behind (the
/// older server refuses to start, or the migration cannot run again), or that
/// fails when it is run again.
#[tokio::test]
async fn the_0178_and_0179_reverts_run_twice_and_the_migrations_run_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    // 0183 and 0193 add a column to `sign_ins`, so they have to run again as
    // well.
    for later in [
        include_str!("../../../../rollback/0193_revert.sql"),
        include_str!("../../../../rollback/0183_revert.sql"),
    ] {
        sqlx::raw_sql(later).execute(&tdb.pool).await.unwrap();
    }
    for (version, table, revert) in REVERTS {
        for _ in 0..2 {
            sqlx::raw_sql(revert).execute(&tdb.pool).await.unwrap();
        }
        let left: (Option<String>, i64) = sqlx::query_as(
            "SELECT to_regclass($1)::text,
                    (SELECT count(*) FROM _sqlx_migrations WHERE version = $2)",
        )
        .bind(table)
        .bind(version)
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        assert_eq!(left, (None, 0), "{table}");
    }
    db.migrate().await.expect("0178 and 0179 run again");
    tdb.cleanup().await;
}
