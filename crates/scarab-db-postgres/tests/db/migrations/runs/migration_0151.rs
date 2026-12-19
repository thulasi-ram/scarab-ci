//! Migration 0151 (`step_runs.gate_connections`, ADR 0097 §3) and
//! `rollback/0151_revert.sql`. Skips cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset.

use std::collections::BTreeMap;

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{RunId, StepId, Timestamp};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0151_revert.sql");

async fn has_column(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.columns
          WHERE table_schema = current_schema()
            AND table_name = 'step_runs' AND column_name = 'gate_connections'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

async fn migrated_151(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _sqlx_migrations WHERE version = 151")
        .fetch_one(pool)
        .await
        .unwrap()
        == 1
}

/// Runs the revert on one connection, expecting its guard to refuse, and
/// rolls back the transaction the refusal left open, so that connection is
/// not returned to the pool aborted.
async fn refused_revert(pool: &PgPool) -> String {
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT)
        .execute(&mut *conn)
        .await
        .expect_err("the revert's guard refuses")
        .to_string();
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    refused
}

/// A stored choice that is not a map of names fails the read rather than
/// reading as `default`. The revert refuses while a plugin gate of a Run
/// that has not ended chose a connection other than `default`, the gate
/// pending or ended, changing nothing; once that Run is cancelled it drops the column and its
/// migration row, and a second run changes nothing.
/// Kills: a malformed choice read as `default` (a wait sent to a connection
/// nobody chose); a revert without the guard (an older server tells the
/// plugin of an open wait on `qa` nothing, and it calls `default`); a revert
/// that fails on its second run.
#[tokio::test]
async fn a_malformed_choice_fails_and_the_revert_waits_for_open_choices() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();

    let run = RunId("r-0151".into());
    let live = StepId("live".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(&run, &live, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(&run, &live, "plugin", None).await.unwrap();
    let chosen = BTreeMap::from([("argocd".to_string(), "qa".to_string())]);
    db.set_gate_releaser(&run, &live, "plugin:argo", Some(&chosen))
        .await
        .unwrap();
    assert_eq!(
        db.gate_connections(&run, &live).await.unwrap(),
        Some(chosen)
    );

    for malformed in [r#"["qa"]"#, r#"{"argocd": 1}"#, r#""qa""#] {
        sqlx::query("UPDATE step_runs SET gate_connections = $1::jsonb WHERE step_id = 'live'")
            .bind(malformed)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            db.gate_connections(&run, &live).await.is_err(),
            "{malformed} was read"
        );
    }
    sqlx::query(r#"UPDATE step_runs SET gate_connections = '{"argocd": "qa"}'"#)
        .execute(&pool)
        .await
        .unwrap();

    let message = refused_revert(&pool).await;
    assert!(message.contains("other than `default`"), "{message}");
    assert!(has_column(&pool).await && migrated_151(&pool).await);

    // A gate that ended in a Run that has not: the Run can still rerun it.
    sqlx::query("UPDATE step_runs SET status = 'failed' WHERE run_id = $1")
        .bind(&run.0)
        .execute(&pool)
        .await
        .unwrap();
    let message = refused_revert(&pool).await;
    assert!(message.contains("other than `default`"), "{message}");
    assert!(has_column(&pool).await && migrated_151(&pool).await);

    sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = $1")
        .bind(&run.0)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    assert!(!has_column(&pool).await);
    assert!(!migrated_151(&pool).await);
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    tdb.cleanup().await;
}
