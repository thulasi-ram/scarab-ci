//! Migration 0136 (`cloud_identities`) and `rollback/0136_revert.sql`
//! back again. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_db_postgres::PostgresDb;
use scarab_secrets::SecretScope;
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0136_revert.sql");
const REVERT_0159: &str = include_str!("../../../../rollback/0159_revert.sql");

async fn has_cloud_identities(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.tables WHERE table_name = 'cloud_identities'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

/// The table refuses a token row with a plugin, which no constructor
/// makes: the form rules hold for a row written by hand too.
/// Kills: a CHECK that lets the two forms' parts mix.
#[tokio::test]
async fn a_token_row_with_a_plugin_is_refused() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    PostgresDb::with_pool(pool.clone()).migrate().await.unwrap();
    let refused = sqlx::raw_sql(&format!(
        "INSERT INTO cloud_identities
             (id, org, scope, scope_match, name, form, audience, plugin, created_by,
              created_at, updated_at)
         VALUES ('ci{}', 'acme', 'org:acme', 'org:acme', 'deploy', 'token', 'sts', 'aws',
                 'amy', 1, 1)",
        "a".repeat(24)
    ))
    .execute(&pool)
    .await
    .expect_err("a token takes no plugin");
    assert!(
        refused.to_string().contains("cloud_identities_form_parts"),
        "{refused}"
    );
    tdb.cleanup().await;
}

/// The revert refuses while an identity exists, naming it; with none it
/// drops the table and the migration row, runs twice, and the migrator runs
/// 0136 again after it.
#[tokio::test]
async fn the_0136_revert_refuses_identities_runs_twice_and_0136_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert!(has_cloud_identities(&pool).await);

    let id = CloudIdentityId::from_random_bytes([0; 24]);
    let inserted = db
        .insert_cloud_identity(&CloudIdentity {
            only_library: None,
            usable_before_approval: false,
            id: id.clone(),
            scope: SecretScope::Org { org: "acme".into() },
            name: CloudIdentityName::parse("deploy").unwrap(),
            service: CloudIdentityService::new(
                CloudIdentityForm::Token,
                Some("sts.example".into()),
                None,
                None,
            )
            .unwrap(),
            created_at: 1,
            updated_at: 1,
            created_by: "amy".into(),
        })
        .await
        .unwrap();
    assert!(inserted);
    // The refusal raises inside the script's transaction: run it on one
    // connection and roll that back, so the pool gets no aborted one.
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT)
        .execute(&mut *conn)
        .await
        .expect_err("refused while an identity exists");
    assert!(refused.to_string().contains(id.as_str()), "{refused}");
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);
    assert!(has_cloud_identities(&pool).await, "nothing dropped");

    assert!(db.delete_cloud_identity("acme", &id).await.unwrap());
    // The latest migration of the table is reverted first.
    sqlx::raw_sql(REVERT_0159).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_cloud_identities(&pool).await);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 136")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.migrate().await.unwrap();
    assert!(has_cloud_identities(&pool).await);
    tdb.cleanup().await;
}
