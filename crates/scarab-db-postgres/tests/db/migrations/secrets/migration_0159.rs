//! `rollback/0159_revert.sql` (a cloud identity limited to one library): a
//! server that does not read the limit must not find a limited identity.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0159_revert.sql");

/// Kills: a revert that drops the columns whatever they hold, after which
/// the older server gives the identity to any Step that asks.
#[tokio::test]
async fn the_0159_revert_refuses_while_an_identity_is_limited() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    let id = format!("ci{}", "a".repeat(24));
    let insert = |limit: &str| {
        format!(
            "INSERT INTO cloud_identities
                 (id, org, scope, scope_match, name, form, audience, created_by, created_at,
                  updated_at, library_source, library_repository_id)
             VALUES ('{id}', 'acme', 'org:acme', 'org:acme', 'ecr-push', 'token', 'sts', 'amy',
                     1, 1, {limit})"
        )
    };
    let half = sqlx::raw_sql(&insert("'github.com/acme/libs//image.yaml', NULL"))
        .execute(&pool)
        .await
        .expect_err("a limit names its repository");
    assert!(
        half.to_string().contains("cloud_identities_library_limit"),
        "{half}"
    );
    sqlx::raw_sql(&insert("'github.com/acme/libs//image.yaml', 100"))
        .execute(&pool)
        .await
        .unwrap();

    // The refusal raises inside the script's transaction: one connection,
    // rolled back, so the pool gets no aborted one.
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT)
        .execute(&mut *conn)
        .await
        .expect_err("refused while an identity is limited");
    assert!(refused.to_string().contains(&id), "{refused}");
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);

    sqlx::raw_sql(
        "UPDATE cloud_identities SET library_source = NULL, library_repository_id = NULL",
    )
    .execute(&pool)
    .await
    .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    }
    db.migrate().await.expect("0159 runs again");
    tdb.cleanup().await;
}
