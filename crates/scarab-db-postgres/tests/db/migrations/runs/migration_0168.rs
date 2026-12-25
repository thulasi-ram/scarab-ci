//! Migration 0168 (`step_runs.check_lane`) and its revert. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::{RunCreationStore, StepStore};
use scarab_engine::{RunId, StepId, StepSpec, Timestamp};

const REVERT: &str = include_str!("../../../../rollback/0168_revert.sql");

/// Kills: a revert that leaves the migration's row behind (the older server
/// refuses to start) or fails when it is run again; a migration that cannot
/// run over a Step an older server wrote, or a Step written after it whose
/// lane is not stored; a pending message the older server never claims, or
/// one of another kind or already sent, deleted with it.
#[tokio::test]
async fn the_0168_revert_keeps_the_steps_and_the_migration_runs_again() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    let run = RunId("r".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    sqlx::query(
        "INSERT INTO outbox (run_id, kind, payload, idempotency_key, created_at, dispatched_at)
         VALUES ('r', 'check_lane_changed', '{}', 'lane-pending', 1, NULL),
                ('r', 'check_lane_changed', '{}', 'lane-sent', 1, 2),
                ('r', 'run_status_changed', '{}', 'run-pending', 1, NULL)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    }
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 168")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    let kept: Vec<String> =
        sqlx::query_scalar("SELECT idempotency_key FROM outbox ORDER BY idempotency_key")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kept, ["lane-sent", "run-pending"]);
    // As the older server writes it.
    sqlx::query(
        "INSERT INTO step_runs (run_id, step_id, status, spec, needs, created_at, updated_at)
         VALUES ('r', 'a-old', 'pending', '{\"image\": \"img\"}', '[]', 1, 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.expect("0168 runs again");
    let spec: StepSpec = serde_json::from_value(serde_json::json!({
        "image": "img", "command": [], "env": [], "check_lane": "security",
    }))
    .unwrap();
    db.create_step_run(
        &run,
        &StepId("b-new".into()),
        Some(&spec),
        &[],
        Timestamp(2),
    )
    .await
    .unwrap();
    let steps = db.steps_of_run(&run).await.unwrap();
    let lanes: Vec<(&str, Option<&str>)> = steps
        .iter()
        .map(|s| (s.step.0.as_str(), s.check_lane.as_deref()))
        .collect();
    assert_eq!(lanes, [("a-old", None), ("b-new", Some("security"))]);
    tdb.cleanup().await;
}
