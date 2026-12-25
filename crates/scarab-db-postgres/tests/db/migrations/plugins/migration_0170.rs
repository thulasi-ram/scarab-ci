//! Migration 0170 (`step_credential_exchanges.repository_id`) and its revert.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0170_revert.sql");

/// Kills: a revert that drops the open exchanges, leaves the migration's row
/// behind (the older server refuses to start) or fails when it is run again;
/// a migration that cannot run over the row an older server wrote.
#[tokio::test]
async fn the_0170_revert_keeps_the_exchanges_and_the_migration_runs_again() {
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
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 170")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    // As the older server writes it.
    sqlx::query(
        "INSERT INTO step_credential_exchanges
             (token_sha256, installation_id, identity_id, identity_name, org, project, run_id,
              attempt_id, step_id, settings, created_at, expires_at)
         VALUES (repeat('a', 64), 'pi-aws', 'ci' || repeat('a', 24), 'deploy', 'acme', 'web', 'r1',
                 'a1', 's1', '{}', 1, 2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.expect("0170 runs again");
    let ids: Vec<Option<i64>> =
        sqlx::query_scalar("SELECT repository_id FROM step_credential_exchanges")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(ids, [None]);
    tdb.cleanup().await;
}
