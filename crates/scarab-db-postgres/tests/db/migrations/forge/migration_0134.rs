//! Migration 0134 (`github_apps`, the GitHub Apps Orgs registered, and the
//! generated `forge_connections.github_app_id`) and
//! `rollback/0134_revert.sql` back again. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{GithubAppStore, RegisteredGithubApp};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0134_revert.sql");

async fn has_github_apps(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT (SELECT count(*) FROM information_schema.tables WHERE table_name = 'github_apps')
              + (SELECT count(*) FROM information_schema.columns
                 WHERE table_name = 'forge_connections' AND column_name = 'github_app_id')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 2
}

/// Rows written before 0134 keep the server's App: the generated column is
/// NULL for every credential reference but a registered App's.
/// Kills: a generation expression that reads another reference as an App.
#[tokio::test]
async fn existing_connections_keep_the_server_app() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    PostgresDb::with_pool(pool.clone()).migrate().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO forge_connections (id, kind, base_url, credential_ref) VALUES
            ('github-install-5', 'github', 'https://api.github.com', 'github-app'),
            ('forgejo-1', 'forgejo', 'https://forge.test', 'forgejo-1-credential'),
            ('odd', 'github', 'https://api.github.com', 'github-app:x')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let named: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM forge_connections WHERE github_app_id IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(named, 0);
    tdb.cleanup().await;
}

/// The revert refuses while an App is registered, naming it; with none it
/// drops the table, the column and the migration row, runs twice, and the
/// migrator runs 0134 again after it.
#[tokio::test]
async fn the_0134_revert_refuses_registered_apps_runs_twice_and_0134_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert!(has_github_apps(&pool).await);

    db.insert_github_app(&RegisteredGithubApp {
        app_id: 42,
        org: "acme".into(),
        slug: "acme-ci".into(),
        name: "Acme CI".into(),
        owner_login: "acme".into(),
        owner_id: 7,
        html_url: "https://github.com/apps/acme-ci".into(),
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: true,
        registered_by: "alice".into(),
        registered_at: 1,
        key_replaced_at: None,
    })
    .await
    .unwrap();
    // The refusal raises inside the script's transaction: run it on one
    // connection and roll that back, so the pool gets no aborted one.
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT)
        .execute(&mut *conn)
        .await
        .expect_err("refused while an App is registered");
    assert!(refused.to_string().contains("42 (org acme)"), "{refused}");
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);
    assert!(has_github_apps(&pool).await, "nothing dropped");

    sqlx::query("DELETE FROM github_apps")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_github_apps(&pool).await);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 134")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    db.migrate().await.unwrap();
    assert!(has_github_apps(&pool).await);
    tdb.cleanup().await;
}

/// A connection whose credential reference names an App nobody registered
/// stops 0134 with a message that names it, not a bare foreign-key error.
/// The database is taken back to 0133 by the revert, and 0134's SQL run by
/// hand. Kills: a migration that reaches the foreign key with such a row.
#[tokio::test]
async fn migration_0134_names_a_connection_of_an_unregistered_app() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    PostgresDb::with_pool(pool.clone()).migrate().await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO forge_connections (id, kind, base_url, credential_ref) VALUES
            ('github-odd', 'github', 'https://api.github.com', 'github-app:99')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(include_str!("../../../../migrations/0134_github_apps.sql"))
        .execute(&mut *conn)
        .await
        .expect_err("0134 refuses a connection of an unregistered App");
    assert!(
        refused.to_string().contains("github-odd (github-app:99)"),
        "{refused}"
    );
    drop(conn);
    assert!(!has_github_apps(&pool).await, "nothing created");
    tdb.cleanup().await;
}
