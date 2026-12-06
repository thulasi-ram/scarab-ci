//! Migration 0128 (`forge_repos.hook_moved_at`, when a bound repo's hook
//! moved off the shared endpoint), the store's writes and reads of it, and
//! `rollback/0128_revert.sql` back again. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoHook, RepoRef};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0128_revert.sql");

async fn has_moved_at_column(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.columns
         WHERE table_name = 'forge_repos' AND column_name = 'hook_moved_at'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

fn connection(id: &str) -> ForgeConnection {
    ForgeConnection {
        id: id.into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://forge.test".into(),
        credential_ref: format!("{id}-credential"),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    }
}

/// The move time is stamped only when the hook goes from shared to own,
/// kept while it stays own, read back only while it is own, and cleared by
/// any other mark and by a bind through another connection.
/// Kills: a stamp on every mark as own (registering an own hook again
/// would open the hour once more, or a repo enabled fresh would take the
/// move's id); a stamp kept across a bind through another connection.
#[tokio::test]
async fn the_move_time_is_stamped_from_shared_to_own_and_cleared_otherwise() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for id in ["forgejo-a", "forgejo-b"] {
        db.put_connection(&connection(id)).await.unwrap();
    }
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    db.bind_repo("forgejo-a", &app, "acme", "app")
        .await
        .unwrap();
    let moved = || async { db.resolve(&app).await.unwrap().unwrap().hook_moved_age_ms };
    let stored = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT hook_moved_at FROM forge_repos WHERE owner = 'acme' AND name = 'app'",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap()
    };

    // Enabled fresh: no hook before, so no move.
    db.set_repo_hook("forgejo-a", &app, RepoHook::Own)
        .await
        .unwrap();
    assert_eq!(moved().await, None);

    db.set_repo_hook("forgejo-a", &app, RepoHook::Shared)
        .await
        .unwrap();
    assert_eq!(stored().await, None);
    db.set_repo_hook("forgejo-a", &app, RepoHook::Own)
        .await
        .unwrap();
    let at = stored().await.expect("the move is stamped");
    assert!(moved().await.is_some_and(|age| (0..60_000).contains(&age)));

    db.set_repo_hook("forgejo-a", &app, RepoHook::Own)
        .await
        .unwrap();
    assert_eq!(stored().await, Some(at), "registered again: the time stays");

    db.bind_repo("forgejo-b", &app, "acme", "app")
        .await
        .unwrap();
    assert_eq!(stored().await, None, "bound elsewhere: cleared");
    assert_eq!(moved().await, None);

    tdb.cleanup().await;
}

/// The revert drops the column and its migration row, runs twice, and the
/// migrator adds the column again after it.
#[tokio::test]
async fn the_0128_revert_runs_twice_and_the_migrator_runs_0128_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert!(has_moved_at_column(&pool).await);
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_moved_at_column(&pool).await);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 128")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    db.migrate().await.unwrap();
    assert!(has_moved_at_column(&pool).await);
    tdb.cleanup().await;
}
