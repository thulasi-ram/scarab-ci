//! Migration 0131 (`forge_repos.forge_repo_id`, each bound repository's
//! forge id, and the trigger that clears it and the hook when a repository
//! moves to another connection), the store's writes and reads of it, and
//! `rollback/0131_revert.sql` back again. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, RepoHook, RepoRef,
};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0131_revert.sql");

async fn has_forge_repo_id_column(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.columns
         WHERE table_name = 'forge_repos' AND column_name = 'forge_repo_id'",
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

/// The id is recorded only while none is: a different answer later is a
/// repository created again under the name, and taking it would hand it
/// the Project (flow audit B11). It is recorded only for a repository bound
/// through the connection that read it.
/// Kills: an overwrite (a re-sync would adopt a re-created repository); a
/// write through a connection the repository is not bound through.
#[tokio::test]
async fn the_forge_id_is_recorded_once_and_only_through_its_connection() {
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
    let recorded = || async {
        let r = db.resolve(&app).await.unwrap().unwrap();
        (r.forge_repo_id, r.forge_repo_id_by_admin)
    };
    assert_eq!(recorded().await, (None, false));

    assert_eq!(
        db.record_repo_forge_id("forgejo-b", &app, 41, ForgeIdRead::ByAdmin)
            .await
            .unwrap(),
        None,
        "not bound through forgejo-b"
    );
    assert_eq!(recorded().await, (None, false));
    assert_eq!(
        db.record_repo_forge_id("forgejo-a", &app, 42, ForgeIdRead::AtStart)
            .await
            .unwrap(),
        Some(42)
    );
    assert_eq!(recorded().await, (Some(42), false), "read at a start");
    assert_eq!(
        db.record_repo_forge_id("forgejo-a", &app, 99, ForgeIdRead::ByAdmin)
            .await
            .unwrap(),
        Some(42),
        "the first id stays"
    );
    assert_eq!(
        recorded().await,
        (Some(42), false),
        "an admin's read of another id marks nothing"
    );
    db.record_repo_forge_id("forgejo-a", &app, 42, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    assert_eq!(recorded().await, (Some(42), true));
    db.record_repo_forge_id("forgejo-a", &app, 42, ForgeIdRead::AtStart)
        .await
        .unwrap();
    assert_eq!(recorded().await, (Some(42), true), "the mark stays");
    tdb.cleanup().await;
}

/// A repository that moves to another connection loses its id and its
/// hook, whichever server writes the move: the trigger clears them on a
/// write that does not name them, as a server built before 0.14.0 makes
/// (pre-release review 0.14.0 C-9), and the mark that an admin's act read
/// the id. A write that keeps the connection keeps them.
#[tokio::test]
async fn a_move_by_any_writer_clears_the_id_and_the_hook() {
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
    db.set_repo_hook("forgejo-a", &app, RepoHook::Shared)
        .await
        .unwrap();
    db.set_repo_hook("forgejo-a", &app, RepoHook::Own)
        .await
        .unwrap();
    db.record_repo_forge_id("forgejo-a", &app, 42, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    let row = || async {
        sqlx::query_as::<_, (String, Option<String>, Option<i64>, Option<i64>, bool)>(
            "SELECT connection_id, hook, hook_moved_at, forge_repo_id, forge_repo_id_by_admin
             FROM forge_repos
             WHERE owner = 'acme' AND name = 'app'",
        )
        .fetch_one(&tdb.pool)
        .await
        .unwrap()
    };

    // The upsert a 0.13 server makes, which names none of the columns.
    let old_server_bind = |conn: &'static str| {
        sqlx::query(
            "INSERT INTO forge_repos (connection_id, owner, name, org, project)
             VALUES ($1, 'acme', 'app', 'acme', 'app')
             ON CONFLICT (owner, name) DO UPDATE SET
                 connection_id = EXCLUDED.connection_id,
                 org = EXCLUDED.org,
                 project = EXCLUDED.project,
                 unreachable_since = NULL",
        )
        .bind(conn)
        .execute(&tdb.pool)
    };
    old_server_bind("forgejo-a").await.unwrap();
    let (_, hook, moved_at, id, by_admin) = row().await;
    assert_eq!(hook.as_deref(), Some("own"));
    assert!(moved_at.is_some());
    assert_eq!(
        (id, by_admin),
        (Some(42), true),
        "the same connection keeps them"
    );

    old_server_bind("forgejo-b").await.unwrap();
    assert_eq!(
        row().await,
        ("forgejo-b".to_string(), None, None, None, false)
    );
    tdb.cleanup().await;
}

/// The revert drops the column, the index, the trigger and the migration
/// row, runs twice, and the migrator runs 0131 again after it.
#[tokio::test]
async fn the_0131_revert_runs_twice_and_the_migrator_runs_0131_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert!(has_forge_repo_id_column(&pool).await);
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_forge_repo_id_column(&pool).await);
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM pg_trigger WHERE tgname = 'forge_repos_moved')
              + (SELECT count(*) FROM pg_proc WHERE proname = 'forge_repos_moved')
              + (SELECT count(*) FROM _sqlx_migrations WHERE version = 131)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    db.migrate().await.unwrap();
    assert!(has_forge_repo_id_column(&pool).await);
    tdb.cleanup().await;
}
