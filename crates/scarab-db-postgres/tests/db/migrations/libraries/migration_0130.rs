//! Migration 0130 (a library trust names its source's host, owner and
//! repository ignoring case, flow audit 0.14.0 L40) over trust rows an
//! older server stored in several spellings, the store reading and writing
//! by that key after it, and `rollback/0130_revert.sql` back again. Skips
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_policy::library::{trust_match_key, LibraryStore, TrustGrant, TrustedSource};
use sqlx::PgPool;

/// 0157's index and 0158's revert use the function 0130 made, so their
/// reverts come first, as in a rollback, which goes newest first.
const REVERT_LATER: [&str; 39] = [
    include_str!("../../../../rollback/0195_revert.sql"),
    include_str!("../../../../rollback/0194_revert.sql"),
    include_str!("../../../../rollback/0193_revert.sql"),
    include_str!("../../../../rollback/0192_revert.sql"),
    include_str!("../../../../rollback/0191_revert.sql"),
    include_str!("../../../../rollback/0190_revert.sql"),
    include_str!("../../../../rollback/0189_revert.sql"),
    include_str!("../../../../rollback/0188_revert.sql"),
    include_str!("../../../../rollback/0187_revert.sql"),
    include_str!("../../../../rollback/0186_revert.sql"),
    include_str!("../../../../rollback/0185_revert.sql"),
    include_str!("../../../../rollback/0184_revert.sql"),
    include_str!("../../../../rollback/0183_revert.sql"),
    include_str!("../../../../rollback/0182_revert.sql"),
    include_str!("../../../../rollback/0181_revert.sql"),
    include_str!("../../../../rollback/0180_revert.sql"),
    include_str!("../../../../rollback/0179_revert.sql"),
    include_str!("../../../../rollback/0178_revert.sql"),
    include_str!("../../../../rollback/0177_revert.sql"),
    include_str!("../../../../rollback/0176_revert.sql"),
    include_str!("../../../../rollback/0175_revert.sql"),
    include_str!("../../../../rollback/0174_revert.sql"),
    include_str!("../../../../rollback/0173_revert.sql"),
    include_str!("../../../../rollback/0172_revert.sql"),
    include_str!("../../../../rollback/0171_revert.sql"),
    include_str!("../../../../rollback/0170_revert.sql"),
    include_str!("../../../../rollback/0169_revert.sql"),
    include_str!("../../../../rollback/0168_revert.sql"),
    include_str!("../../../../rollback/0167_revert.sql"),
    include_str!("../../../../rollback/0166_revert.sql"),
    include_str!("../../../../rollback/0165_revert.sql"),
    include_str!("../../../../rollback/0164_revert.sql"),
    include_str!("../../../../rollback/0163_revert.sql"),
    include_str!("../../../../rollback/0162_revert.sql"),
    include_str!("../../../../rollback/0161_revert.sql"),
    include_str!("../../../../rollback/0160_revert.sql"),
    include_str!("../../../../rollback/0159_revert.sql"),
    include_str!("../../../../rollback/0158_revert.sql"),
    include_str!("../../../../rollback/0157_revert.sql"),
];
const REVERT: &str = include_str!("../../../../rollback/0130_revert.sql");

async fn revert_later(pool: &PgPool) {
    for script in REVERT_LATER {
        sqlx::raw_sql(script).execute(pool).await.unwrap();
    }
}

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

/// Every trust row as `source grant`, in byte order.
async fn rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT r FROM (
             SELECT source || ' forge_credentials' AS r FROM library_trusted_sources
             UNION ALL
             SELECT source || ' ' || trust_grant FROM library_source_grants) t
         ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// As a server before 0130 stored them: forge trust in `Acme/Libs`
/// (trusted first) and `acme/libs`; the sandbox grant in `ACME/libs`
/// (trusted last) and `acme/libs`; the registry grant once, in `Acme/Libs`;
/// and forge trust in `B.yaml`, another file.
async fn seed_spellings(pool: &PgPool) {
    sqlx::raw_sql(
        "INSERT INTO library_trusted_sources (org, source, trusted_by, trusted_at) VALUES
             ('acme', 'github.com/Acme/Libs//b.yaml', 'amy', 1),
             ('acme', 'github.com/acme/libs//b.yaml', 'amy', 2),
             ('acme', 'github.com/acme/libs//B.yaml', 'amy', 1);
         INSERT INTO library_source_grants (org, source, trust_grant, trusted_by, trusted_at)
         VALUES
             ('acme', 'github.com/ACME/libs//b.yaml', 'build_sandbox', 'amy', 5),
             ('acme', 'github.com/acme/libs//b.yaml', 'build_sandbox', 'amy', 3),
             ('acme', 'github.com/Acme/Libs//b.yaml', 'registry_credential', 'amy', 1);",
    )
    .execute(pool)
    .await
    .unwrap();
}

fn trust(source: &str, grant: TrustGrant) -> TrustedSource {
    TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: source.into(),
        grant,
        trusted_by: "bob".into(),
        trusted_at: 9,
        step_up_ref: None,
    }
}

/// In each group of one grant held under several spellings, 0130 keeps the
/// row trusted last and sets the others aside whole; a grant held once, and
/// another file, stay. After it the store reads, trusts and untrusts by
/// the key: a trust typed in another spelling finds the row there.
/// Kills: a set-aside that loses a row or folds the file path, and a store
/// that still compares the exact source.
#[tokio::test]
async fn migration_0130_keeps_the_latest_trust_of_each_grant_and_sets_the_others_aside() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < 130).await;
    seed_spellings(&pool).await;
    apply(&pool, |v| v == 130).await;

    assert_eq!(
        rows(&pool).await,
        [
            "github.com/ACME/libs//b.yaml build_sandbox",
            "github.com/Acme/Libs//b.yaml registry_credential",
            "github.com/acme/libs//B.yaml forge_credentials",
            "github.com/acme/libs//b.yaml forge_credentials",
        ]
    );
    let aside: Vec<String> = sqlx::query_scalar(
        "SELECT r FROM (SELECT source_table || ' ' || (row_data->>'source') AS r
                        FROM library_trust_case_duplicates) d
         ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        aside,
        [
            "library_source_grants github.com/acme/libs//b.yaml",
            "library_trusted_sources github.com/Acme/Libs//b.yaml",
        ]
    );

    // What the store writes since: a grant has its repository's id.
    apply(&pool, |v| matches!(v, 157 | 158)).await;
    let db = PostgresDb::with_pool(pool.clone());
    // A trust in another spelling finds the stored row and keeps it.
    let kept = db
        .trust_source(&trust(
            "GitHub.com/ACME/LIBS//b.yaml",
            TrustGrant::ForgeCredentials,
        ))
        .await
        .unwrap();
    assert_eq!(kept.source, "github.com/acme/libs//b.yaml");
    assert_eq!(kept.trusted_by, "amy");
    // An untrust in another spelling removes it; the other file stays.
    let gone = db
        .untrust_source(
            "acme",
            "github.com/Acme/Libs//b.yaml",
            &[TrustGrant::RegistryCredential],
            None,
        )
        .await
        .unwrap();
    assert_eq!(gone.len(), 1);
    assert_eq!(rows(&pool).await.len(), 3);
    tdb.cleanup().await;
}

/// The revert puts the set-aside rows back and drops the key, runs twice,
/// and the migrator runs 0130 again after it.
#[tokio::test]
async fn the_0130_revert_restores_the_rows_runs_twice_and_0130_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    revert_later(&pool).await;
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    db.migrate().await.unwrap();
    assert_eq!(rows(&pool).await.len(), 4);
    assert!(db
        .set_aside_rows()
        .await
        .unwrap()
        .contains(&("library_trust_case_duplicates", 2)));

    revert_later(&pool).await;
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(rows(&pool).await.len(), 6, "every row is back");
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 130")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);

    db.migrate().await.unwrap();
    assert_eq!(rows(&pool).await.len(), 4);
    tdb.cleanup().await;
}

/// The key 0130 indexes is the one the server compares trust by.
#[tokio::test]
async fn the_index_key_is_the_servers_trust_match_key() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    PostgresDb::with_pool(pool.clone()).migrate().await.unwrap();
    for source in [
        "GitHub.com/Acme/Libs//Deploy/Build.yaml",
        "git.example:3000/Org/Repo//x/Y.yaml",
        "Short/Two",
        "a/B/c/D",
        "",
    ] {
        let sql: String = sqlx::query_scalar("SELECT scarab_library_trust_key($1)")
            .bind(source)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(sql, trust_match_key(source), "{source}");
    }
    tdb.cleanup().await;
}

/// A trust untrusted on this release stays untrusted after the revert: its
/// set-aside twin is not put back, while a twin whose kept row is still
/// there is (pre-release review 0.14.0 B-7).
/// Kills: a revert that restores every set-aside row, so a source an admin
/// untrusted gets forge credentials again on the older server.
#[tokio::test]
async fn the_0130_revert_leaves_out_the_twin_of_a_trust_removed_since() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    revert_later(&pool).await;
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    db.migrate().await.unwrap();
    let gone = db
        .untrust_source(
            "acme",
            "github.com/acme/libs//b.yaml",
            &[TrustGrant::ForgeCredentials],
            None,
        )
        .await
        .unwrap();
    assert_eq!(gone.len(), 1);

    revert_later(&pool).await;
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    assert_eq!(
        rows(&pool).await,
        [
            "github.com/ACME/libs//b.yaml build_sandbox",
            "github.com/Acme/Libs//b.yaml registry_credential",
            "github.com/acme/libs//B.yaml forge_credentials",
            "github.com/acme/libs//b.yaml build_sandbox",
        ]
    );
    tdb.cleanup().await;
}
