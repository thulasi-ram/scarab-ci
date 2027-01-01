//! Migration 0144 (`uploads`) and `rollback/0144_revert.sql`. Skips cleanly
//! when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{SignedInVia, Upload, UploadStore, UploadTotals};
use scarab_engine::Timestamp;
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0144_revert.sql");

async fn has_uploads(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, Option<String>>("SELECT to_regclass('uploads')::TEXT")
        .fetch_one(pool)
        .await
        .unwrap()
        .is_some()
}

/// A row with `signed_in_via` = `via`, written by hand.
async fn insert_via(pool: &PgPool, id: &str, via: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO uploads (id, org, project, object_key, sha256, size, filename, uploader,
                              signed_in_via, created_at, expires_at)
         VALUES ($1, 'acme', 'web', 'uploads/' || $1::TEXT, '', 1, 'f', 'amy', $2, 1, 2)",
    )
    .bind(id)
    .bind(via)
    .execute(pool)
    .await
    .map(|_| ())
}

/// The table takes every way the server records and refuses any other; the
/// revert drops it and its migration row, runs twice, and the migrator then
/// makes it again.
/// Kills: a CHECK missing a value the server writes (an upload by a
/// dev-insecure caller would answer 500), a CHECK that takes anything, a
/// revert that leaves the table or the migration row (a server before 0144
/// refuses a database with a migration it does not know), or one without
/// `IF EXISTS`.
#[tokio::test]
async fn migration_0144_checks_signed_in_via_and_its_revert_runs_twice() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    for via in [
        SignedInVia::Session,
        SignedInVia::CliSession,
        SignedInVia::ApiToken,
        SignedInVia::Oauth,
        SignedInVia::Plugin,
        SignedInVia::DevInsecure,
    ] {
        insert_via(&pool, via.as_str(), via.as_str())
            .await
            .unwrap_or_else(|e| panic!("`{}` refused: {e}", via.as_str()));
    }
    let refused = insert_via(&pool, "bad", "cookie").await;
    assert!(refused.is_err(), "a signed_in_via the CHECK does not name");

    // The newer migrations first (the packs' dedup scope, the link
    // connections, the gate connections, the connection suspend, the named
    // plugin connections): 0145 adds indexes to `uploads`.
    sqlx::raw_sql(include_str!("../../../../rollback/0192_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0191_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0190_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0189_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0188_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0187_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0186_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0185_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0184_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0183_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0182_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0181_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0180_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0179_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0178_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0177_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0176_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0175_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0174_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0173_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0172_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0171_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0170_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0169_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0168_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0167_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0166_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0165_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0164_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0163_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0162_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0161_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0160_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0159_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0158_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0157_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0156_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0155_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0154_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0153_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0152_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0151_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0150_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0148_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0147_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0146_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!("../../../../rollback/0145_revert.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_uploads(&pool).await);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 144")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);

    db.migrate().await.unwrap();
    assert!(has_uploads(&pool).await);
    let row = Upload {
        id: "u1".into(),
        org: "acme".into(),
        project: "web".into(),
        object_key: "uploads/u1".into(),
        sha256: "0".repeat(64),
        size: 3,
        filename: "notes.md".into(),
        uploader: "amy".into(),
        signed_in_via: SignedInVia::Session,
        api_token_id: None,
        created_at: Timestamp(1),
        expires_at: Timestamp(2),
        claimed_by_run: None,
    };
    db.insert_upload(&row, UploadTotals::UNLIMITED)
        .await
        .unwrap();
    assert_eq!(db.upload("u1").await.unwrap(), Some(row));
    tdb.cleanup().await;
}
