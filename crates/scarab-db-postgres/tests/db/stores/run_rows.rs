//! The statements that look for Runs by whether they ended: their plans and
//! their answers. Of Postgres alone. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::{BTreeMap, BTreeSet};

use crate::common::migrated_db;
use scarab_db_postgres::{sql::runs, PostgresDb};
use scarab_engine::stores::*;
use scarab_engine::Timestamp;

/// The plan of the prepared statement `plan_{name}`, with `args`.
async fn explain(tx: &mut sqlx::PgConnection, name: &str, args: &str) -> String {
    let rows = sqlx::raw_sql(&format!("EXPLAIN EXECUTE plan_{name}{args}"))
        .fetch_all(tx)
        .await
        .unwrap();
    rows.iter()
        .map(|r| sqlx::Row::get::<String, _>(r, 0))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each statement that looks for Runs by whether they ended can be answered
/// from the index made for it, without a read of all of `runs`, and the CAS
/// GC's looks up the Steps and Attempts of the Runs it found.
///
/// It proves that Postgres sees each statement's condition as part of the
/// index's own: full reads and bitmaps are turned off, and the one other index
/// that would do is dropped. It does not prove that Postgres picks the index on
/// a table of any size: that is a matter of cost, and on a small table a full
/// read is the right choice. That Steps and Attempts are looked up by Run is
/// checked by cost, with one live Run among a thousand and nothing turned off.
/// Kills: a condition edited in the statement or in the index alone; `status`
/// left out of `runs_finished_idx`, so that the count reads every row; the
/// Runs found last, after a read of every Step and Attempt.
#[tokio::test]
async fn the_statements_by_whether_a_run_ended_can_use_their_index() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let mut tx = tdb.pool.begin().await.unwrap();
    sqlx::raw_sql(
        "DROP INDEX runs_created_at_idx;
         SET LOCAL enable_seqscan = off;
         SET LOCAL enable_bitmapscan = off",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    const ACTIVE: &str = "using runs_active_idx on runs";
    for (name, sql, args, reads) in [
        ("active", runs::ACTIVE, "", vec![ACTIVE]),
        (
            "unfinished",
            runs::UNFINISHED_CREATIONS,
            "(7)",
            vec![ACTIVE],
        ),
        (
            "in_flight",
            runs::COUNT_IN_FLIGHT,
            "('acme/web')",
            vec![ACTIVE],
        ),
        ("running", runs::COUNT_RUNNING, "('acme/web')", vec![ACTIVE]),
        (
            "by_status",
            runs::COUNT_BY_STATUS,
            "",
            vec![ACTIVE, "Index Only Scan using runs_finished_idx on runs"],
        ),
        (
            "roots",
            runs::WORKSPACE_ROOTS,
            "(7)",
            vec![
                ACTIVE,
                "using runs_finished_idx on runs",
                "using runs_snapshots_pinned_idx on runs",
            ],
        ),
    ] {
        sqlx::raw_sql(&format!("PREPARE plan_{name} AS {sql}"))
            .execute(&mut *tx)
            .await
            .unwrap();
        let plan = explain(&mut tx, name, args).await;
        for read in reads {
            assert!(plan.contains(read), "{name}: no `{read}` in\n{plan}");
        }
        assert!(!plan.contains("Seq Scan"), "{name}:\n{plan}");
    }

    // The CAS GC's again, by cost: a thousand Runs, one of them still going.
    sqlx::raw_sql(
        "SET LOCAL enable_seqscan = on;
         SET LOCAL enable_bitmapscan = on;
         INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at)
         SELECT 'r' || i, CASE i WHEN 1 THEN 'running' ELSE 'succeeded' END, 1, 1, 1, 1
         FROM generate_series(1, 1000) i;
         INSERT INTO step_runs (run_id, step_id, status, created_at, updated_at, output_snapshot)
         SELECT 'r' || i, 's' || j, 'succeeded', 1, 1, 'root'
         FROM generate_series(1, 1000) i, generate_series(1, 5) j;
         INSERT INTO attempts (run_id, step_id, attempt_id, started_at, output_snapshot)
         SELECT run_id, step_id, 'a1', 1, 'root' FROM step_runs;
         ANALYZE runs, step_runs, attempts",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    let plan = explain(&mut tx, "roots", "(7)").await;
    // The CTE is `live` in one half and `live_1` in the other.
    let by_run = plan.matches("Index Cond: (run_id = live").count();
    assert_eq!(by_run, 2, "Steps and Attempts by Run:\n{plan}");
    tx.rollback().await.unwrap();
    tdb.cleanup().await;
}

/// The two statements that were written again for the indexes answer as
/// before, for each status, on both sides of the cutoff, pinned or not, and for
/// a status that only a newer server knows: its Runs' snapshots stay.
/// Kills: a live Run's snapshot missing from the mark, which the CAS GC would
/// then delete; an old Run's snapshot kept for good; a Run counted twice or not
/// at all.
#[tokio::test]
async fn the_mark_and_the_counts_miss_no_run() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    const CUTOFF: i64 = 1_000;
    let statuses = [
        ("pending", false),
        ("running", false),
        ("suspended", false),
        ("of_a_newer_server", false),
        ("succeeded", true),
        ("failed", true),
        ("cancelled", true),
        ("dead_lettered", true),
    ];
    let mut live = BTreeSet::new();
    let mut counts = BTreeMap::new();
    for (status, ended) in statuses {
        for updated_at in [CUTOFF - 1, CUTOFF] {
            for pinned in [false, true] {
                let run = format!("{status}-{updated_at}-{pinned}");
                sqlx::query(
                    "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at,
                                       updated_at, snapshots_pinned_at)
                     VALUES ($1, $2, 1, 1, 1, $3, CASE WHEN $4 THEN 5::bigint END)",
                )
                .bind(&run)
                .bind(status)
                .bind(updated_at)
                .bind(pinned)
                .execute(&tdb.pool)
                .await
                .unwrap();
                sqlx::query(
                    "INSERT INTO step_runs (run_id, step_id, status, created_at, updated_at,
                                            output_snapshot)
                     VALUES ($1::text, 'build', 'succeeded', 1, 30, 'step-' || $1::text),
                            ($1::text, 'lint', 'succeeded', 1, 30, NULL)",
                )
                .bind(&run)
                .execute(&tdb.pool)
                .await
                .unwrap();
                // Two Attempts with one root: the earlier time is reported.
                sqlx::query(
                    "INSERT INTO attempts (run_id, step_id, attempt_id, started_at, output_snapshot)
                     VALUES ($1::text, 'build', 'a1', 20, 'attempt-' || $1::text),
                            ($1::text, 'build', 'a2', 25, 'attempt-' || $1::text)",
                )
                .bind(&run)
                .execute(&tdb.pool)
                .await
                .unwrap();
                if !ended || updated_at >= CUTOFF || pinned {
                    live.insert((format!("step-{run}"), 30));
                    live.insert((format!("attempt-{run}"), 20));
                }
                *counts.entry(status.to_string()).or_insert(0) += 1;
            }
        }
    }

    let roots = db.gc_workspace_roots(Timestamp(CUTOFF)).await.unwrap();
    let listed: BTreeSet<_> = roots.iter().map(|(r, at)| (r.clone(), at.0)).collect();
    assert_eq!(listed, live);
    assert_eq!(roots.len(), live.len(), "each root once");

    let by_status = db.run_status_counts().await.unwrap();
    assert_eq!(by_status.len(), counts.len(), "each status once");
    assert_eq!(by_status.into_iter().collect::<BTreeMap<_, _>>(), counts);
    tdb.cleanup().await;
}
