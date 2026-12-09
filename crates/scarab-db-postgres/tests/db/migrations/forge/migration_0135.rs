//! Migration 0135 (`connection_move` Diagnoses, the `expired` reason,
//! `forge_repos.reach_unproven_from`) and `rollback/0135_revert.sql` back
//! again.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0135_revert.sql");

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn has_mark(pool: &PgPool) -> bool {
    count(
        pool,
        "SELECT count(*) FROM information_schema.columns
         WHERE table_name = 'forge_repos' AND column_name = 'reach_unproven_from'",
    )
    .await
        == 1
}

/// Up keeps the reasons rows were closed with before it and accepts
/// `expired`; the trigger clears the mark when a binding changes
/// connection. The revert deletes move Diagnoses and expired ones, drops
/// the mark, leaves an applied move applied, restores the CHECK, runs
/// twice, and the migrator runs 0135 again after it.
#[tokio::test]
async fn the_0135_revert_drops_moves_keeps_bindings_runs_twice_and_0135_runs_again() {
    let tdb = fresh_db().await.expect("SCARAB_TEST_DATABASE_URL");
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert!(has_mark(&pool).await);
    sqlx::raw_sql(
        "INSERT INTO forge_connections (id, kind, base_url, credential_ref) VALUES
            ('a', 'forgejo', 'https://forge.test', 'a-cred'),
            ('b', 'forgejo', 'https://forge.test', 'b-cred');
         INSERT INTO forge_repos (owner, name, connection_id, org, project, forge_repo_id,
                                  reach_unproven_from)
         VALUES ('acme', 'app', 'b', 'acme', 'app', 11, 'a');
         INSERT INTO diagnoses (id, kind, org, subject, fingerprint, facts, state,
                                cleared_because, repaired_by, opened_at, last_seen_at,
                                closed_at) VALUES
            ('dg_old', 'repository_recreated', 'acme', 'acme/app', 'f', '{}', 'cleared',
             'repository_gone', NULL, 1, 1, 2),
            ('dg_move', 'connection_move', 'acme', 'acme/app', 'g', '{}', 'repaired', NULL,
             'p_admin', 1, 1, 2),
            ('dg_expired', 'connection_move', 'acme', 'acme/other', 'h', '{}', 'cleared',
             'expired', NULL, 1, 1, 2);",
    )
    .execute(&pool)
    .await
    .unwrap();
    // The trigger clears the mark with the rest when the connection changes.
    sqlx::query("UPDATE forge_repos SET connection_id = 'a'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM forge_repos WHERE reach_unproven_from IS NULL"
        )
        .await,
        1
    );
    sqlx::query("UPDATE forge_repos SET connection_id = 'b'")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_mark(&pool).await);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM diagnoses").await,
        1,
        "only the move rows go"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM forge_repos WHERE connection_id = 'b'"
        )
        .await,
        1,
        "an applied move stays applied"
    );
    let refused = sqlx::query("UPDATE diagnoses SET cleared_because = 'expired'")
        .execute(&pool)
        .await;
    assert!(refused.is_err(), "the CHECK is 0133's again");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM _sqlx_migrations WHERE version = 135"
        )
        .await,
        0
    );
    db.migrate().await.unwrap();
    assert!(has_mark(&pool).await);
    tdb.cleanup().await;
}
