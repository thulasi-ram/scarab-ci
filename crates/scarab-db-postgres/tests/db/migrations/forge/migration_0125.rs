//! Migration 0125 (`forge_repos.hook`, flow audit A1) over the bindings a
//! server before it stored, and `rollback/0125_revert.sql` back again. Skips
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoHook, RepoRef};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0125_revert.sql");

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

async fn has_hook_column(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.columns
         WHERE table_name = 'forge_repos' AND column_name = 'hook'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

/// Every repo enabled through a Forgejo connection before 0125 has its hook
/// on the shared endpoint, so 0125 marks it `shared` (the shared endpoint
/// keeps taking it, and the startup move moves it); a GitHub repo is left
/// unmarked.
/// Kills: an `UPDATE` that matches no row (every existing Forgejo repo would
/// be refused at the shared endpoint and never moved).
#[tokio::test]
async fn migration_0125_marks_the_forgejo_repos_enabled_before_it_shared() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < 125).await;
    let db = PostgresDb::with_pool(pool.clone());
    for (id, kind, owner) in [
        ("forgejo-1a2b3c4d", ForgeKind::Forgejo, "acme"),
        ("github-install-7", ForgeKind::GitHub, "globex"),
    ] {
        db.put_connection(&ForgeConnection {
            id: id.into(),
            kind,
            base_url: "https://forge.test".into(),
            credential_ref: format!("{id}-credential"),
            org: Some(owner.into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        // As a server before 0125 binds: no `hook` column yet.
        sqlx::query(
            "INSERT INTO forge_repos (connection_id, owner, name, org, project)
             VALUES ($1, $2, 'app', $2, 'app')",
        )
        .bind(id)
        .bind(owner)
        .execute(&pool)
        .await
        .unwrap();
    }

    apply(&pool, |v| v == 125).await;
    let app = |owner: &str| RepoRef {
        owner: owner.into(),
        name: "app".into(),
    };
    assert_eq!(
        db.repo_hooks("forgejo-1a2b3c4d").await.unwrap(),
        vec![(app("acme"), Some(RepoHook::Shared))]
    );
    assert_eq!(
        db.repo_hooks("github-install-7").await.unwrap(),
        vec![(app("globex"), None)]
    );
    // The store reads the columns of the migrations after 0125 too.
    apply(&pool, |v| v > 125).await;
    let resolved = db.resolve(&app("acme")).await.unwrap().unwrap();
    assert_eq!(resolved.hook, Some(RepoHook::Shared));

    tdb.cleanup().await;
}

/// The revert drops the column and its migration row, runs twice, and the
/// migrator adds the column again after it.
#[tokio::test]
async fn the_0125_revert_runs_twice_and_the_migrator_runs_0125_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert!(has_hook_column(&pool).await);
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_hook_column(&pool).await);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 125")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    db.migrate().await.unwrap();
    assert!(has_hook_column(&pool).await);
    tdb.cleanup().await;
}
