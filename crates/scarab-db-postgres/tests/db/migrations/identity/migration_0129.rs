//! Migration 0129 (role bindings keyed by the Project name ignoring case,
//! flow audit 0.14.0 M7) over rows an older server stored in several
//! spellings, and `rollback/0129_revert.sql` back again. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_identity::{RbacStore, Role, Scope};
use scarab_testkit::SeedRoles;
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0129_revert.sql");

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

/// Every binding row as `subject:project:role:origin`, in byte order.
async fn rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT r FROM (SELECT subject || ':' || project || ':' || coalesce(role, '-')
                               || ':' || origin AS r FROM rbac_bindings) b
         ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// As an older server stored them: `acme/Web-API` bound; amy holds rows for
/// it in three spellings, bob in two spellings of `x-svc`, which no binding
/// names; carol one row, spelled `web-api`, and an Org row.
async fn seed_spellings(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO forge_connections (id, kind, base_url, credential_ref)
         VALUES ('gh', 'github', 'https://api.github.com', 'github-app')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('gh', 'acme', 'Web-API', 'acme', 'Web-API')",
    )
    .execute(pool)
    .await
    .unwrap();
    for (subject, project, role, origin) in [
        ("amy", "web-api", Some("owner"), "native"),
        ("amy", "Web-API", Some("viewer"), "import"),
        ("amy", "WEB-API", None, "native"),
        ("bob", "x-svc", Some("admin"), "import"),
        ("bob", "X-Svc", Some("member"), "native"),
        ("bob", "X-SVC", Some("viewer"), "native"),
        ("carol", "web-api", Some("viewer"), "native"),
        ("carol", "", Some("member"), "native"),
    ] {
        sqlx::query(
            "INSERT INTO rbac_bindings (subject, org, project, role, origin)
             VALUES ($1, 'acme', $2, $3, $4)",
        )
        .bind(subject)
        .bind(project)
        .bind(role)
        .bind(origin)
        .execute(pool)
        .await
        .unwrap();
    }
}

/// In each group of one subject's rows for one Project 0129 keeps the one
/// spelled as the bound Project (the only one in force until now), else a
/// native row over an import row and the lowest role, and moves the others
/// aside whole. A lone row in another spelling stays and now applies.
/// Kills: keeping the highest role (a dead grant would widen a live one),
/// a set-aside that loses a row, and a `role_of` that still compares the
/// name exactly.
#[tokio::test]
async fn migration_0129_keeps_the_row_in_force_and_sets_the_others_aside() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < 129).await;
    seed_spellings(&pool).await;
    apply(&pool, |v| v == 129).await;

    assert_eq!(
        rows(&pool).await,
        [
            "amy:Web-API:viewer:import",
            "bob:X-SVC:viewer:native",
            "carol::member:native",
            "carol:web-api:viewer:native",
        ]
    );
    let aside: Vec<String> = sqlx::query_scalar(
        "SELECT r FROM (SELECT (row_data->>'subject') || ':' || (row_data->>'project') AS r
                        FROM rbac_binding_case_duplicates) d
         ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        aside,
        ["amy:WEB-API", "amy:web-api", "bob:X-Svc", "bob:x-svc"]
    );

    // The store reads today's tables, so the later migrations run first.
    apply(&pool, |v| v > 129).await;
    let db = PostgresDb::with_pool(pool.clone());
    let web_api = Scope::Project {
        org: "acme".into(),
        name: "Web-API".into(),
    };
    assert_eq!(
        db.role_of("carol", &web_api).await.unwrap(),
        Some(Role::Member),
        "the Org role still inherits down"
    );
    db.revoke("carol", &Scope::Org("acme".into()))
        .await
        .unwrap();
    assert_eq!(
        db.role_of("carol", &web_api).await.unwrap(),
        Some(Role::Viewer),
        "carol's `web-api` row applies to `Web-API`"
    );
    // A second spelling replaces the row, as the Project is spelled now.
    db.revoke("carol", &web_api).await.unwrap();
    assert_eq!(db.role_of("carol", &web_api).await.unwrap(), None);
    assert!(rows(&pool)
        .await
        .contains(&"carol:Web-API:-:native".to_string()));
    tdb.cleanup().await;
}

/// The revert puts the set-aside rows back and drops the key, runs twice,
/// and the migrator runs 0129 again after it.
#[tokio::test]
async fn the_0129_revert_restores_the_rows_runs_twice_and_0129_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    db.migrate().await.unwrap();
    assert_eq!(rows(&pool).await.len(), 4);
    // The server says at start how many rows wait in each set-aside table
    // (flow audit 0.14.0 L46).
    assert_eq!(
        db.set_aside_rows().await.unwrap(),
        vec![("rbac_binding_case_duplicates", 4)]
    );

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(rows(&pool).await.len(), 8, "every row is back");
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 129")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);

    db.migrate().await.unwrap();
    assert_eq!(rows(&pool).await.len(), 4);
    tdb.cleanup().await;
}

/// A binding deleted on this release stays deleted after the revert: amy
/// left the org, so her imported row, the one 0129 kept, was deleted, and
/// the rows set aside beside it are not put back (they would apply again
/// at the next upgrade). Bob's, whose kept row is still there, are
/// (pre-release review 0.14.0 B-7).
/// Kills: a revert that restores every set-aside row.
#[tokio::test]
async fn the_0129_revert_leaves_out_the_twins_of_a_binding_deleted_since() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    db.migrate().await.unwrap();
    let dropped = db.drop_org_imports("amy", "acme").await.unwrap();
    assert_eq!(dropped.len(), 1);

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    assert_eq!(
        rows(&pool).await,
        [
            "bob:X-SVC:viewer:native",
            "bob:X-Svc:member:native",
            "bob:x-svc:admin:import",
            "carol::member:native",
            "carol:web-api:viewer:native",
        ]
    );
    tdb.cleanup().await;
}
