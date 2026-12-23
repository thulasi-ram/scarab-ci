//! Migration 0137 (`org_environments.id`) over Environments an older server
//! stored, and `rollback/0137_revert.sql` back again. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_project::{OrgEnvironment, OrgEnvironmentStore};
use scarab_testkit::environment_id_for;
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0137_revert.sql");
/// 0164's table has a foreign key on the id 0137 added, so a rollback runs its
/// revert first.
const REVERT_MAINTAINERS: &str = include_str!("../../../../rollback/0164_revert.sql");

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

async fn has_id_column(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.columns
         WHERE table_name = 'org_environments' AND column_name = 'id'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

/// Every Environment made before 0137 gets its own id of the id's shape,
/// and so does one a server of the release before writes after it (a
/// rolling upgrade runs one beside a server that ran 0137): the default
/// stays.
/// Kills: a backfill that gives every row one id (the unique index would
/// fail the migration, or two Environments would share trust), and a
/// dropped default, which refuses an older server's write.
#[tokio::test]
async fn migration_0137_gives_each_environment_its_own_id_and_keeps_the_default() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < 137).await;
    for (org, name) in [("acme", "prod"), ("acme", "staging"), ("globex", "prod")] {
        sqlx::query(
            "INSERT INTO org_environments
                 (org, name, description, created_at, updated_at, updated_by)
             VALUES ($1, $2, '', 0, 0, 'older-server')",
        )
        .bind(org)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }
    apply(&pool, |v| v == 137).await;

    // An older server, still running in a rolling upgrade, names no id.
    sqlx::query(
        "INSERT INTO org_environments
             (org, name, description, created_at, updated_at, updated_by)
         VALUES ('acme', 'dev', '', 0, 0, 'older-server')",
    )
    .execute(&pool)
    .await
    .expect("the default gives an older server's Environment an id");

    let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM org_environments ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids.len(), 4);
    for id in &ids {
        scarab_project::EnvironmentId::parse(id).unwrap_or_else(|e| panic!("{e}"));
    }
    let mut distinct = ids.clone();
    distinct.dedup();
    assert_eq!(distinct, ids, "each Environment has its own id");
    tdb.cleanup().await;
}

/// The revert drops the column and the migration row and runs twice; the
/// migrator runs 0137 again after it, and the Environment then has a new
/// id.
#[tokio::test]
async fn the_0137_revert_runs_twice_and_0137_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    let id = environment_id_for("acme", "prod");
    db.put_org_environment(&OrgEnvironment {
        id: id.clone(),
        org: "acme".into(),
        name: "prod".into(),
        display_name: None,
        description: String::new(),
        protection: Default::default(),
        eligibility: Default::default(),
        created_at: 1,
        updated_at: 1,
        updated_by: "amy".into(),
    })
    .await
    .unwrap();
    assert!(has_id_column(&pool).await);

    sqlx::raw_sql(REVERT_MAINTAINERS)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_id_column(&pool).await);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 137")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    db.migrate().await.unwrap();
    let again = db
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .unwrap();
    assert_ne!(again.id, id, "going forward again gives a new id");
    tdb.cleanup().await;
}
