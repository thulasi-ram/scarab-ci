//! `rollback/0158_revert.sql` (the forge's repository id on library versions,
//! grants and identity choices): what a server that matches by the name
//! alone may be left with. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0158_revert.sql");

/// Grants and choices of an installed version's own repository stay, and so
/// do those of a source with nothing installed. One given to another
/// repository than the installed version is from goes. The script runs twice,
/// and 0158 runs again after it.
/// Kills: a revert that only drops the columns, after which the older server
/// gives a taken-over name what the first repository was trusted with.
#[tokio::test]
async fn the_0158_revert_drops_what_an_installed_version_was_not_given() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    // `kept` is installed from repository 100, which holds its grants;
    // `taken` from 200, while 100 holds them; `gone` is not installed.
    for (file, version_id) in [("kept", 100), ("taken", 200)] {
        let source = format!("github.com/acme/libs//{file}.yaml");
        sqlx::query(
            "INSERT INTO library_versions
                 (org, content_hash, content, source, name, fetched_by, fetched_at,
                  resolved_commit, repository_id)
             VALUES ('acme', rpad(encode($1::text::bytea, 'hex'), 64, '0'), 'x', $2 || '@aaaa', $1, 'amy', 1, 'aaaa', $3)",
        )
        .bind(file)
        .bind(&source)
        .bind(version_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO library_installations
                 (org, name, content_hash, installed_by, installed_at, resolved_commit)
             VALUES ('acme', $1, rpad(encode($1::text::bytea, 'hex'), 64, '0'), 'amy', 1,
                     'aaaa')",
        )
        .bind(file)
        .execute(&pool)
        .await
        .unwrap();
    }
    for file in ["kept", "taken", "gone"] {
        let source = format!("github.com/Acme/libs//{file}.yaml");
        for insert in [
            "INSERT INTO library_trusted_sources (org, source, trusted_by, trusted_at, repository_id)
             VALUES ('acme', $1, 'amy', 1, 100)",
            "INSERT INTO library_source_grants
                 (org, source, trust_grant, trusted_by, trusted_at, repository_id)
             VALUES ('acme', $1, 'build_sandbox', 'amy', 1, 100)",
            "INSERT INTO library_cloud_identities
                 (org, source, request, identity_name, chosen_by, chosen_at, repository_id)
             VALUES ('acme', $1, 'registry', 'ecr-push', 'amy', 1, 100)",
        ] {
            sqlx::query(insert)
                .bind(&source)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    for table in [
        "library_trusted_sources",
        "library_source_grants",
        "library_cloud_identities",
    ] {
        let left: Vec<String> =
            sqlx::query_scalar(&format!("SELECT source FROM {table} ORDER BY source"))
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            left,
            [
                "github.com/Acme/libs//gone.yaml",
                "github.com/Acme/libs//kept.yaml",
            ],
            "{table}"
        );
    }
    db.migrate().await.expect("0158 runs again");
    tdb.cleanup().await;
}
