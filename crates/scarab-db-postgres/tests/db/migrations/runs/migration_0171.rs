//! Migrations 0171 (`runs.status_claimed_at`) and 0172
//! (`runs_origin_sha_idx`) and their reverts. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::RunStore;
use scarab_engine::{RunId, Timestamp};

/// In the order a rollback runs them.
const REVERTS: [&str; 2] = [
    include_str!("../../../../rollback/0172_revert.sql"),
    include_str!("../../../../rollback/0171_revert.sql"),
];

/// Kills: a revert that leaves a migration's row behind (the older server
/// refuses to start) or fails when it is run again; a migration that cannot
/// run over a Run an older server wrote, or that makes up a claim for it.
#[tokio::test]
async fn the_0172_and_0171_reverts_keep_the_runs_and_the_migrations_run_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    for _ in 0..2 {
        for revert in REVERTS {
            sqlx::raw_sql(revert).execute(&pool).await.unwrap();
        }
    }
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version IN (171, 172)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    // As the older server writes it.
    sqlx::query(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at,
                           tenant_org, tenant_project, origin_sha)
         VALUES ('old', 'running', 1, 1, 7, 9, 'acme', 'web', 'abc123')",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.expect("0171 and 0172 run again");
    let old = RunId("old".into());
    let claims = db.status_claims(&old, "abc123", None, 10).await.unwrap();
    let claims: Vec<_> = claims.into_iter().map(|c| (c.run, c.at)).collect();
    assert_eq!(claims, [(old, Timestamp(7))]);
    tdb.cleanup().await;
}
