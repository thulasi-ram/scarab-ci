//! Migration 0183 (who ended a session, and Idempotency keys that outlive their
//! API token) and its revert. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0183_revert.sql");

/// Kills: a revert that loses an Idempotency key, so that a request sent again
/// mints a second token, or that leaves its column behind; one that fails when
/// it is run again; and a migration that cannot run a second time.
#[tokio::test]
async fn the_0183_revert_keeps_every_mint_key_and_runs_twice() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO api_tokens (id, token_hash, name, owner_subject, scope_org, role,
                                 expires_at, created_by, created_at)
         VALUES ('t-1', 'h-1', 'laptop', 'amy', 'acme', 'viewer', 9, 'amy', 1);
         INSERT INTO api_token_mint_keys (mint_key, mint_request, token_id)
         VALUES ('kept', 'q', 't-1'), ('of a deleted token', 'q', 't-0');
         INSERT INTO sign_ins (at, kind, principal_id, ended_by)
         VALUES (1, 'ended', 'amy', 'root')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&tdb.pool).await.unwrap();
    }
    let left: (Vec<String>, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT array_agg(mint_key ORDER BY mint_key) FROM api_token_mint_keys),
                (SELECT count(*) FROM sign_ins),
                (SELECT count(*) FROM information_schema.columns
                  WHERE table_schema = current_schema()
                    AND (table_name, column_name) IN
                        (('api_token_mint_keys', 'first_used_at'), ('sign_ins', 'ended_by'))),
                (SELECT count(*) FROM _sqlx_migrations WHERE version = 183)",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    let keys = vec!["kept".to_string(), "of a deleted token".to_string()];
    assert_eq!(left, (keys, 1, 0, 0));
    db.migrate().await.expect("0183 runs again");
    tdb.cleanup().await;
}
