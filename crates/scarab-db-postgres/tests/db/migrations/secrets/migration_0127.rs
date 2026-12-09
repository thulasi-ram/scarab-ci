//! Migration 0127 (a secret's Project matched by name ignoring case, owner
//! decision 2026-12-06) over sealed rows an older server stored in several
//! spellings, and `rollback/0127_revert.sql` back again. The rows are
//! sealed by the real secret store, so the test sees that the kept and the
//! restored rows still open. Skips cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};
use scarab_secrets_postgres::{PostgresSecrets, SCOPE_MATCH_FUNCTION};
use sqlx::PgPool;

const MIGRATION: &str = include_str!("../../../../migrations/0127_secret_project_case_blind.sql");
const REVERT: &str = include_str!("../../../../rollback/0127_revert.sql");
const MASTER: [u8; 32] = [7u8; 32];

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

fn repo(project: &str) -> SecretScope {
    SecretScope::Repo {
        org: "acme".into(),
        repo: project.into(),
    }
}

fn env(project: &str, environment: &str) -> SecretScope {
    SecretScope::EnvironmentProject {
        org: "acme".into(),
        project: project.into(),
        environment: environment.into(),
    }
}

/// `(scope, key)` of every stored secret, in byte order.
async fn stored(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT r FROM (SELECT scope || ' ' || key AS r FROM secrets) s ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Sealed secrets of one Project in several spellings, as a server before
/// 0127 stored them: `TOKEN` of the bound `Web-API` three times (the bound
/// spelling wrapped first), `TOKEN` of the unbound `x-svc` in Environment
/// `prod` twice, and rows that do not collide: another key of `web-api`
/// and another Environment (`Prod`) of `x-svc`. Sealed one at a time by the
/// real store, then put back together with its index and function gone, on
/// a schema migrated to just before 0127.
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
    // As a server before 0127 binds: the store's own bind writes the
    // columns of later migrations.
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('gh', 'acme', 'Web-API', 'acme', 'Web-API')",
    )
    .execute(pool)
    .await
    .unwrap();

    let secrets = PostgresSecrets::with_master(pool.clone(), MASTER);
    secrets.migrate().await.unwrap();
    sqlx::raw_sql("CREATE TABLE seed AS SELECT * FROM secrets WITH NO DATA")
        .execute(pool)
        .await
        .unwrap();
    for (scope, key, value, wrapped_at) in [
        (repo("web-api"), "TOKEN", "lower", 5),
        (repo("Web-API"), "TOKEN", "bound", 1),
        (repo("WEB-API"), "TOKEN", "upper", 9),
        (repo("web-api"), "OTHER", "other", 1),
        (env("x-svc", "prod"), "TOKEN", "x-first", 1),
        (env("X-Svc", "prod"), "TOKEN", "x-last", 2),
        (env("x-svc", "Prod"), "TOKEN", "x-other-env", 1),
    ] {
        secrets
            .put(
                &scope,
                Secret {
                    key: key.into(),
                    value: value.as_bytes().to_vec(),
                },
            )
            .await
            .unwrap();
        sqlx::query(
            "WITH moved AS (DELETE FROM secrets RETURNING *)
             INSERT INTO seed SELECT * FROM moved",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE seed SET wrapped_at = to_timestamp($1) WHERE wrapped_at > to_timestamp(1000)",
        )
        .bind(wrapped_at as f64)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::raw_sql(
        "DROP INDEX secrets_scope_match_key;
         DROP FUNCTION scarab_secret_scope_match(TEXT);
         INSERT INTO secrets SELECT * FROM seed;
         DROP TABLE seed;",
    )
    .execute(pool)
    .await
    .unwrap();
}

/// The org Environment `name` of `acme`, as the Environments API stores it:
/// with an id (0137), here `en` and the name padded with `a`, so `name` is
/// lowercase ASCII letters.
async fn environment(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO org_environments
             (org, name, id, created_at, updated_at, updated_by)
         VALUES ('acme', $1, $2, 1, 1, 'root')",
    )
    .bind(name)
    .bind(format!("en{name:a<24}"))
    .execute(pool)
    .await
    .unwrap();
}

async fn value(secrets: &PostgresSecrets, scope: &SecretScope, key: &str) -> String {
    String::from_utf8(secrets.get(scope, key).await.unwrap().value).unwrap()
}

/// In each group of one Project's rows holding one key, 0127 keeps the one
/// spelled as the bound Project (the row its Runs read until now), else the
/// one wrapped last, moves the others aside whole, and leaves every row
/// that collides with none. The kept rows open, for any spelling.
/// Kills: keeping the latest row over the bound spelling (a value the
/// Project's Runs never got would replace the one they did), a set-aside
/// that loses a row, or one that folds the Environment.
#[tokio::test]
async fn migration_0127_keeps_the_secret_runs_read_and_sets_the_others_aside() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < 127).await;
    seed_spellings(&pool).await;
    apply(&pool, |v| v == 127).await;

    assert_eq!(
        stored(&pool).await,
        [
            "env:acme/X-Svc/prod TOKEN",
            "env:acme/x-svc/Prod TOKEN",
            "repo:acme/Web-API TOKEN",
            "repo:acme/web-api OTHER",
        ]
    );
    let aside: Vec<String> = sqlx::query_scalar(
        "SELECT r FROM (SELECT (row_data->>'scope') || ' ' || (row_data->>'key') AS r
                        FROM secret_project_case_duplicates) d
         ORDER BY r COLLATE \"C\"",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        aside,
        [
            "env:acme/x-svc/prod TOKEN",
            "repo:acme/WEB-API TOKEN",
            "repo:acme/web-api TOKEN",
        ]
    );

    let secrets = PostgresSecrets::with_master(pool.clone(), MASTER);
    secrets
        .migrate()
        .await
        .expect("the store starts after 0127");
    assert_eq!(value(&secrets, &repo("web-api"), "TOKEN").await, "bound");
    assert_eq!(value(&secrets, &repo("WEB-API"), "OTHER").await, "other");
    assert_eq!(
        value(&secrets, &env("x-svc", "prod"), "TOKEN").await,
        "x-last",
        "no binding: the row wrapped last is kept"
    );
    assert_eq!(
        value(&secrets, &env("X-SVC", "Prod"), "TOKEN").await,
        "x-other-env"
    );
    tdb.cleanup().await;
}

/// The revert puts the set-aside rows back, still sealed (one opens with
/// its value once the store indexes again), drops the function and the
/// index, runs twice, and the migrator runs 0127 again after it.
#[tokio::test]
async fn the_0127_revert_restores_the_secrets_runs_twice_and_0127_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    seed_spellings(&pool).await;
    // As an upgrade runs it: through the migrator.
    db.migrate().await.unwrap();
    assert_eq!(stored(&pool).await.len(), 4);
    environment(&pool, "prod").await;

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(
        stored(&pool).await,
        [
            "env:acme/X-Svc/prod TOKEN",
            "env:acme/x-svc/Prod TOKEN",
            "env:acme/x-svc/prod TOKEN",
            "repo:acme/WEB-API TOKEN",
            "repo:acme/Web-API TOKEN",
            "repo:acme/web-api OTHER",
            "repo:acme/web-api TOKEN",
        ]
    );
    let function: bool =
        sqlx::query_scalar("SELECT to_regprocedure('scarab_secret_scope_match(text)') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!function, "the function is gone");
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 127")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);

    // A restored row is the row as it was sealed: leave it alone of its
    // group, let the store index again, and it opens.
    sqlx::query(
        "DELETE FROM secrets
         WHERE scope IN ('repo:acme/Web-API', 'repo:acme/WEB-API', 'env:acme/X-Svc/prod')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let secrets = PostgresSecrets::with_master(pool.clone(), MASTER);
    secrets.migrate().await.unwrap();
    assert_eq!(value(&secrets, &repo("Web-API"), "TOKEN").await, "lower");
    assert_eq!(
        value(&secrets, &env("X-Svc", "prod"), "TOKEN").await,
        "x-first"
    );
    assert!(matches!(
        secrets.get(&repo("Web-API"), "MISSING").await,
        Err(SecretError::NotFound)
    ));

    db.migrate().await.expect("the migrator runs 0127 again");
    assert_eq!(stored(&pool).await.len(), 4);
    tdb.cleanup().await;
}

/// A set-aside secret of an Environment deleted since 0127 ran is not put
/// back: the delete removed that Environment's secrets, and a row put back
/// would come back to life if an Environment of that name were made again
/// (flow audit 0.14.0 L46).
/// Kills: restoring every set-aside row whatever its Environment.
#[tokio::test]
async fn the_0127_revert_leaves_out_secrets_of_a_deleted_environment() {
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
    // No Environment `prod` in `acme` now.
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    assert_eq!(
        stored(&pool).await,
        [
            "env:acme/X-Svc/prod TOKEN",
            "env:acme/x-svc/Prod TOKEN",
            "repo:acme/WEB-API TOKEN",
            "repo:acme/Web-API TOKEN",
            "repo:acme/web-api OTHER",
            "repo:acme/web-api TOKEN",
        ]
    );
    tdb.cleanup().await;
}

/// The function 0127 creates is the one the secret store creates where
/// 0127 did not run.
#[test]
fn the_migration_and_the_store_define_one_function() {
    let body = |sql: &str| -> String {
        let start = sql.find("$fn$").expect("a $fn$ body") + 4;
        let end = sql[start..].find("$fn$").expect("the body ends") + start;
        sql[start..end].to_string()
    };
    assert_eq!(body(MIGRATION), body(SCOPE_MATCH_FUNCTION));
}

/// A secret deleted on this release stays deleted after the revert: the
/// set-aside rows of its key are not put back (they would be delivered
/// again at the next upgrade), while those whose kept row is still there
/// are (pre-release review 0.14.0 B-7).
/// Kills: a revert that restores every set-aside row.
#[tokio::test]
async fn the_0127_revert_leaves_out_the_twins_of_a_secret_deleted_since() {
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
    environment(&pool, "prod").await;
    let secrets = PostgresSecrets::with_master(pool.clone(), MASTER);
    secrets.delete(&repo("web-api"), "TOKEN").await.unwrap();

    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    assert_eq!(
        stored(&pool).await,
        [
            "env:acme/X-Svc/prod TOKEN",
            "env:acme/x-svc/Prod TOKEN",
            "env:acme/x-svc/prod TOKEN",
            "repo:acme/web-api OTHER",
        ]
    );
    tdb.cleanup().await;
}
