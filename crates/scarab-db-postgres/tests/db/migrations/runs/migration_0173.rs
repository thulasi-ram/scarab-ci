//! Migrations 0173 (`runs.start_key`, `runs.start_request`) and 0174
//! (`runs_start_key_idx`) and their reverts. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::RunCreationStore;
use scarab_engine::{KeyedRunWrite, RunId, RunStartKey, Timestamp};

/// In the order a rollback runs them.
const REVERTS: [&str; 20] = [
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
];

/// Kills: a revert that leaves a migration's row behind (the older server
/// refuses to start) or fails when it is run again; a migration that cannot
/// run over Runs an older server wrote, which have no key.
#[tokio::test]
async fn runs_from_before_0173_hold_no_key_and_the_reverts_run_twice() {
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
    // 0180, 0181 and 0184 have no test of their own: their indexes are gone too.
    let left: (i64, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM _sqlx_migrations WHERE version >= 173),
                to_regclass('runs_active_idx')::text, to_regclass('runs_finished_idx')::text,
                to_regclass('events_gate_approved_idx')::text",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, (0, None, None, None));
    // As the older server writes them.
    sqlx::raw_sql(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at)
         VALUES ('old-1', 'running', 1, 1, 7, 9), ('old-2', 'succeeded', 1, 1, 7, 9)",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.expect("0173 to 0186 run again");
    let start = RunStartKey {
        key: "k".into(),
        request: "q".into(),
    };
    for (run, answer) in [
        ("new-1", KeyedRunWrite::Written),
        ("new-2", KeyedRunWrite::Held),
    ] {
        let written = db
            .begin_keyed_run_creation(&RunId(run.into()), 1, 1, &start, Timestamp(10))
            .await
            .unwrap();
        assert_eq!(written, answer);
    }
    tdb.cleanup().await;
}
