//! Migration 0126 (overlays and privilege grants keyed by the Project name
//! ignoring case, flow audit B16) over rows an older server stored in
//! several spellings, and `rollback/0126_revert.sql` back again. Skips
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0126_revert.sql");
/// 0137 makes `org_environments.id` NOT NULL with no default; the seed
/// writes an Environment as a server before 0126 did, with no id.
const REVERT_0137: &str = include_str!("../../../../rollback/0137_revert.sql");

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

async fn projects(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar(&format!(
        "SELECT project FROM {table} ORDER BY project COLLATE \"C\""
    ))
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Rows of one Project in several spellings, as an older server stored
/// them: overlays for the bound `Web-API` and grants for `x-svc`, which no
/// binding names. On a schema without 0126.
async fn seed_spellings(pool: &PgPool) {
    let db = PostgresDb::with_pool(pool.clone());
    db.put_connection(&ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    // As a server before 0126 binds: the store's own bind writes the
    // columns of later migrations.
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('gh', 'acme', 'Web-API', 'acme', 'Web-API')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO org_environments
             (org, name, description, created_at, updated_at, updated_by)
         VALUES ('acme', 'prod', '', 0, 0, 'test')",
    )
    .execute(pool)
    .await
    .unwrap();
    for (project, approver, at) in [
        ("web-api", "a", 5),
        ("Web-API", "b", 1),
        ("WEB-API", "c", 9),
    ] {
        sqlx::query(
            "INSERT INTO environment_project_overlays
                 (org, environment, project, approvers, updated_at, updated_by)
             VALUES ('acme', 'prod', $1, ARRAY[$2], $3, 'older-server')",
        )
        .bind(project)
        .bind(approver)
        .bind(at as i64)
        .execute(pool)
        .await
        .unwrap();
    }
    for (project, at) in [("x-svc", 1), ("X-Svc", 2)] {
        sqlx::query(
            "INSERT INTO environment_project_privilege_grants
                 (org, environment, project, permit_k8s_overlay, updated_at, updated_by)
             VALUES ('acme', 'prod', $1, true, $2, 'older-server')",
        )
        .bind(project)
        .bind(at as i64)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// In each group of one Project's rows 0126 keeps the one spelled as the
/// bound Project (the row its Runs read until now), else the one updated
/// last, and moves the others aside whole.
/// Kills: keeping the latest row over the bound spelling (an overlay the
/// Project's Runs were not held to would replace the one they were), or a
/// set-aside that loses a row.
#[tokio::test]
async fn migration_0126_keeps_the_row_runs_read_and_sets_the_others_aside() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < 126).await;
    seed_spellings(&pool).await;
    apply(&pool, |v| v == 126).await;

    assert_eq!(
        projects(&pool, "environment_project_overlays").await,
        ["Web-API"]
    );
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT unnest(approvers) FROM environment_project_overlays")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kept, ["b"], "the bound spelling's row is kept");
    // The key folds ASCII only, as `project_name_key` does.
    let folded: String = sqlx::query_scalar("SELECT lower('Web-API-É' COLLATE \"C\")")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(folded, scarab_forge::project_name_key("Web-API-É"));
    assert_eq!(folded, "web-api-É");
    assert_eq!(
        projects(&pool, "environment_project_privilege_grants").await,
        ["X-Svc"],
        "no binding: the row updated last is kept"
    );
    let aside: Vec<String> = sqlx::query_scalar(
        "SELECT r FROM (SELECT source_table || ':' || (row_data->>'project') AS r
                        FROM environment_project_case_duplicates) d
         ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        aside,
        [
            "environment_project_overlays:WEB-API",
            "environment_project_overlays:web-api",
            "environment_project_privilege_grants:x-svc",
        ]
    );
    tdb.cleanup().await;
}

/// The revert puts the set-aside rows back and drops the key, runs twice,
/// and the migrator runs 0126 again after it.
#[tokio::test]
async fn the_0126_revert_restores_the_rows_runs_twice_and_0126_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(REVERT_0137).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    // As an upgrade runs it: through the migrator.
    db.migrate().await.unwrap();
    assert_eq!(
        projects(&pool, "environment_project_overlays").await,
        ["Web-API"]
    );

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(
        projects(&pool, "environment_project_overlays").await,
        ["WEB-API", "Web-API", "web-api"]
    );
    assert_eq!(
        projects(&pool, "environment_project_privilege_grants").await,
        ["X-Svc", "x-svc"]
    );
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 126")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);

    db.migrate().await.unwrap();
    assert_eq!(
        projects(&pool, "environment_project_overlays").await,
        ["Web-API"]
    );
    tdb.cleanup().await;
}

/// A privilege grant deleted on this release stays deleted after the
/// revert: its set-aside twin is not put back (it would apply again at the
/// next upgrade), while the overlays, whose kept row is still there, are
/// (pre-release review 0.14.0 B-7).
/// Kills: a revert that restores every set-aside row.
#[tokio::test]
async fn the_0126_revert_leaves_out_the_twin_of_a_row_deleted_since() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(REVERT_0137).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    db.migrate().await.unwrap();
    // As this release deletes a grant: by the key.
    sqlx::query(
        "DELETE FROM environment_project_privilege_grants
         WHERE org = 'acme' AND environment = 'prod' AND lower(project COLLATE \"C\") = 'x-svc'",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    assert!(projects(&pool, "environment_project_privilege_grants")
        .await
        .is_empty());
    assert_eq!(
        projects(&pool, "environment_project_overlays").await,
        ["WEB-API", "Web-API", "web-api"]
    );
    tdb.cleanup().await;
}
