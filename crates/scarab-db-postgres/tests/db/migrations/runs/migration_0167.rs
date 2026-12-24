//! Migration 0167 (`runs.forge_repo_id`) and its revert. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::RunFactStore;
use scarab_engine::RunId;

const REVERT: &str = include_str!("../../../../rollback/0167_revert.sql");

/// Kills: a revert that leaves the migration's row behind (the older server
/// refuses to start) or fails when it is run again; a migration that cannot
/// run over a Run an older server wrote, or that makes up an id for it.
#[tokio::test]
async fn the_0167_revert_keeps_the_runs_and_the_migration_runs_again() {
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
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 167")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    // As the older server writes it.
    sqlx::query(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at,
                           tenant_org, tenant_project)
         VALUES ('old', 'running', 1, 1, 1, 1, 'acme', 'web')",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.expect("0167 runs again");
    let old = RunId("old".into());
    assert_eq!(db.run_repository_id(&old).await.unwrap(), None);
    assert_eq!(
        db.run_tenant(&old).await.unwrap(),
        Some(("acme".into(), "web".into()))
    );
    tdb.cleanup().await;
}
