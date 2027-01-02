//! The revert of migration 0199 (since when an org's members are unchecked)
//! against real Postgres. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::ForgeConnectionStore;

const REVERT: &str = include_str!("../../../../rollback/0199_revert.sql");

/// Kills: a revert that leaves its version, which an older server refuses to
/// start on; one that fails when it is run again; a migration that cannot run
/// a second time; and a time lost on the way.
#[tokio::test]
async fn a_rollback_and_a_second_upgrade_keep_since_when_nobody_checks() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql("INSERT INTO orgs (name) VALUES ('acme') ON CONFLICT DO NOTHING")
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.note_members_checked("acme", Some(7)).await.unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&tdb.pool).await.unwrap();
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 199")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.migrate().await.expect("0199 runs again");
    let since = db.given_roles("acme").await.unwrap().unchecked_since;
    assert_eq!(since, Some(7));
    tdb.cleanup().await;
}
