//! Migration 0177 and `rollback/0177_revert.sql` (a cloud identity's targets):
//! a server from before them reads an identity that has some as one with no
//! settings, and must not write over it. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;

const REVERT: &str = include_str!("../../../../rollback/0177_revert.sql");

/// Kills: an older server's save taken over a row with targets, which would
/// then have settings or an audience no Step gets; a revert that drops the
/// targets whatever they hold.
#[tokio::test]
async fn an_older_server_cannot_change_an_identity_with_targets_and_the_0177_revert_refuses() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    let id = |c: &str| format!("ci{}", c.repeat(24));
    let (certificate, token) = (id("a"), id("b"));
    sqlx::raw_sql(&format!(
        r#"INSERT INTO cloud_identities
               (id, org, scope, scope_match, name, form, audience, plugin, created_by, created_at,
                updated_at, targets)
           VALUES ('{certificate}', 'acme', 'org:acme', 'org:acme', 'aws-app-secrets-read',
                   'certificate', NULL, 'aws', 'amy', 1, 1, '{{"data": {{"region": "eu-west-1"}}}}'),
                  ('{token}', 'acme', 'org:acme', 'org:acme', 'push-gcp', 'token',
                   'scarab:targets', NULL, 'amy', 1, 1, '{{"data": {{"audience": "d"}}}}')"#
    ))
    .execute(&pool)
    .await
    .unwrap();
    // What such a server writes: the settings or the audience a person typed.
    for (id, write) in [
        (&certificate, r#"settings = '{"region": "us-east-1"}'"#),
        (&token, "audience = 'w'"),
    ] {
        let refused = sqlx::raw_sql(&format!(
            "UPDATE cloud_identities SET {write} WHERE id = '{id}'"
        ))
        .execute(&pool)
        .await
        .expect_err("refused");
        assert!(
            refused.to_string().contains("cloud_identities_targets"),
            "{refused}"
        );
    }

    // The refusal raises inside the script's transaction: one connection,
    // rolled back, so the pool gets no aborted one.
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT)
        .execute(&mut *conn)
        .await
        .expect_err("refused while an identity has targets")
        .to_string();
    assert!(
        refused.contains(&certificate) && refused.contains(&token),
        "{refused}"
    );
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);

    sqlx::raw_sql("UPDATE cloud_identities SET targets = NULL")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    }
    db.migrate().await.expect("0177 runs again");
    tdb.cleanup().await;
}
