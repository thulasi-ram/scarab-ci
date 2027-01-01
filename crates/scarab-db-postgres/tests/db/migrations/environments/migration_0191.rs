//! Migration 0191 (who may approve their own Run) and its revert against real
//! Postgres. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProtectionRules,
    SelfApproval,
};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0191_revert.sql");

/// An Environment written as a server from before 0191 writes it.
async fn insert(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO org_environments (org, name, created_at, updated_at, updated_by)
         VALUES ('acme', $1, 1, 1, 'amy')",
    )
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

async fn setting(db: &PostgresDb, name: &str) -> SelfApproval {
    let env = db.org_environment("acme", name).await.unwrap().unwrap();
    env.protection.approval_gate.self_approval
}

/// Kills: an upgrade that turns the rule on, a rollback that forgets where it
/// was on, one an older server refuses to start on, and one that fails when it
/// is run again.
#[tokio::test]
async fn self_approval_is_allowed_until_set_and_a_rollback_keeps_it() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    insert(&tdb.pool, "prod").await;
    assert_eq!(setting(&db, "prod").await, SelfApproval::Allow);
    let mut rules = EnvironmentProtectionRules::default();
    rules.approval_gate.self_approval = SelfApproval::Refuse;
    db.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &rules,
            expected: None,
        },
        "amy",
        2,
        None,
    )
    .await
    .unwrap();

    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&tdb.pool).await.unwrap();
    }
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 191")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    insert(&tdb.pool, "staging").await;
    db.migrate().await.expect("0191 runs again");
    assert_eq!(setting(&db, "prod").await, SelfApproval::Refuse);
    assert_eq!(setting(&db, "staging").await, SelfApproval::Allow);
    tdb.cleanup().await;
}
