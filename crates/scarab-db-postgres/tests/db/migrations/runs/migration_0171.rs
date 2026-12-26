//! Migrations 0171 (`runs.status_claimed_at`) and 0172
//! (`runs_origin_sha_idx`) and their reverts. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::RunStore;
use scarab_engine::{ProjectCommit, RunId};

/// In the order a rollback runs them.
const REVERTS: [&str; 2] = [
    include_str!("../../../../rollback/0172_revert.sql"),
    include_str!("../../../../rollback/0171_revert.sql"),
];

/// The Runs an older server left on one commit: one never rerun, two rerun
/// (one under the request's old name) and cancelled later, and one cancelled
/// only.
/// Kills: a revert that leaves a migration's row behind (the older server
/// refuses to start) or fails when it is run again; a migration that cannot
/// run over such Runs; a rerun Run back at its creation time after the
/// upgrade; a cancel taken for a claim.
#[tokio::test]
async fn runs_from_before_0171_claim_at_their_last_rerun_and_the_reverts_run_twice() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    for _ in 0..2 {
        for revert in REVERTS {
            sqlx::raw_sql(revert).execute(&pool).await.unwrap();
        }
    }
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version IN (171, 172)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    // As the older server writes them.
    sqlx::raw_sql(
        r#"INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at,
                             tenant_org, tenant_project, origin_sha, rearm_seq)
           VALUES ('plain', 'running', 1, 1, 7, 9, 'acme', 'web', 'abc123', 0),
                  ('rerun', 'running', 1, 1, 1, 9, 'acme', 'web', 'abc123', 3),
                  ('restarted', 'running', 1, 1, 2, 9, 'acme', 'web', 'abc123', 1),
                  ('cancelled', 'cancelled', 1, 1, 3, 9, 'acme', 'web', 'abc123', 1);
           INSERT INTO events (run_id, version, at, payload)
           VALUES ('rerun', 1, 20, '{"RunRerunRequested": {}}'),
                  ('rerun', 1, 30, '{"StepRetryRequested": {}}'),
                  ('rerun', 1, 40, '{"RunTransitioned": {}}'),
                  ('restarted', 1, 25, '{"RunRestartRequested": {}}'),
                  ('cancelled', 1, 50, '{"RunTransitioned": {}}');"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.expect("0171 and 0172 run again");
    let run = RunId("plain".into());
    let commit = ProjectCommit {
        org: "acme",
        project: "web",
        sha: "abc123",
    };
    let claims = db.status_claims(&run, commit, None, 10).await.unwrap();
    let claims: Vec<(&str, i64)> = claims.iter().map(|c| (c.run.0.as_str(), c.at.0)).collect();
    assert_eq!(
        claims,
        [
            ("rerun", 30),
            ("restarted", 25),
            ("plain", 7),
            ("cancelled", 3)
        ]
    );
    tdb.cleanup().await;
}
