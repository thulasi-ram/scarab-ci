//! The revert of migration 0189 (a role on all orgs) against real Postgres.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{RbacStore, Role};

const REVERT: &str = include_str!("../../../../rollback/0189_revert.sql");

/// Kills: a revert that loses who holds the role, so that the next upgrade
/// leaves them without it; one that leaves its version, which an older server
/// refuses to start on; one that fails when it is run again; and a migration
/// that cannot run a second time.
#[tokio::test]
async fn a_rollback_and_a_second_upgrade_keep_who_holds_a_role_on_all_orgs() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO principals (id, handle, created_at, claimed_at)
         VALUES ('p', 'github:ada', 0, 1);
         INSERT INTO all_orgs_roles (principal_id, role, granted_by, granted_at)
         VALUES ('p', 'admin', 'root', 1)",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&tdb.pool).await.unwrap();
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 189")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.migrate().await.expect("0189 runs again");
    let held = db.all_orgs_role_of("p").await.unwrap();
    assert_eq!(held, Some(Role::Admin));
    tdb.cleanup().await;
}
