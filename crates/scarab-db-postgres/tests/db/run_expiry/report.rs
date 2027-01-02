//! What the report counts, and what it reads for that. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::run_expiry::{OldRuns, RunExpiryReport};
use scarab_db_postgres::sql::run_expiry::{ENDED, PAST_PERIOD};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{AttemptId, EventKind, EventPayload, RunId, StepId, Timestamp};
use scarab_pipeline::FORK_RUN_APPROVAL_GATE_KIND;

const DAY: i64 = 24 * 60 * 60 * 1000;
const NOW: i64 = 1_000 * DAY;
const PERIOD: i64 = 400 * DAY;
/// When a Run ended that is past the period.
const OLD: i64 = NOW - PERIOD - DAY;

async fn migrated() -> Option<(TestDb, PostgresDb)> {
    let tdb = migrated_db().await?;
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    Some((tdb, db))
}

/// A Run in `status` since `at`, made long before, with an approval Gate `ship`
/// and the one of a fork's Run, `fork`.
async fn run(tdb: &TestDb, id: &str, status: &str, at: i64) {
    sqlx::query(
        "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at, ir)
         VALUES ($1, $2, 1, 1, 0, $3, $4)",
    )
    .bind(id)
    .bind(status)
    .bind(at)
    .bind(serde_json::json!({ "steps": [
        { "id": "ship" },
        { "id": "fork", "origin": [{ "kind": FORK_RUN_APPROVAL_GATE_KIND }] },
    ]}))
    .execute(&tdb.pool)
    .await
    .unwrap();
}

async fn event(db: &PostgresDb, run: &str, kind: EventPayload) {
    db.append_event(&EventKind {
        version: 1,
        run: RunId(run.into()),
        kind,
        at: Timestamp(OLD),
    })
    .await
    .unwrap();
}

fn approved(step: &str) -> EventPayload {
    EventPayload::GateApproved {
        step: StepId(step.into()),
        by: "alice".into(),
        via: None,
    }
}

/// The verdict of Gate `ship`, by a person or not.
fn resolved(passed: bool, by: Option<&str>) -> EventPayload {
    EventPayload::GateResolved {
        step: StepId("ship".into()),
        attempt: AttemptId("a1".into()),
        passed,
        reason: None,
        deployment: None,
        by: by.map(str::to_string),
        via: None,
        condition: None,
    }
}

/// A Run for each reason, and some that could be taken for another: a Deploy Run
/// that is pinned too, one that ended a day short of the period, one that waits
/// since long ago, one whose Gate somebody rejected, one that a timer or a
/// condition released, and one approved and then expired.
/// Kills: a Run counted twice or not at all; an age taken from the start of the
/// Run; a waiting Run counted; a verdict taken for an approval; the approval of a
/// fork's Run counted as that of a Gate, or the other way round.
#[tokio::test]
async fn each_old_run_is_counted_once_under_its_reason() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    for id in [
        "free",
        "rejected",
        "timer",
        "deploy",
        "approved",
        "approved-then-expired",
        "both",
        "fork",
        "pinned",
        "logs",
        "logs-going",
        "artifacts",
        "outputs",
    ] {
        run(&tdb, id, "succeeded", OLD).await;
    }
    run(&tdb, "young", "failed", OLD + 2 * DAY).await;
    run(&tdb, "waiting", "suspended", OLD).await;

    event(&db, "rejected", resolved(false, Some("alice"))).await;
    event(&db, "timer", resolved(true, None)).await;
    event(&db, "approved", approved("ship")).await;
    event(&db, "approved-then-expired", approved("ship")).await;
    event(&db, "approved-then-expired", resolved(false, None)).await;
    event(&db, "both", approved("fork")).await;
    event(&db, "both", approved("ship")).await;
    event(&db, "fork", approved("fork")).await;
    sqlx::raw_sql(
        "UPDATE runs SET is_deploy_run = true WHERE id = 'deploy';
         UPDATE runs SET snapshots_pinned_at = 1 WHERE id IN ('deploy', 'pinned');
         INSERT INTO log_chunks
             (run_id, step_id, attempt_id, seq, byte_offset, len, object_key, at, writer_term)
         VALUES ('logs', 's', 'a1', 0, 0, 1, 'k', 1, 1);
         INSERT INTO log_prune_pending (run_id, pruned_at) VALUES ('logs-going', 1);
         INSERT INTO artifacts (run_id, name, size, content_type, object_key, created_at)
         VALUES ('artifacts', 'a', 1, 't', 'k', 1);
         INSERT INTO depot_drain_records (fence_key, run, step, attempt, version, posted_at, record)
         VALUES ('f', 'outputs', 's', 'a1', 1, 1, '{}')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();

    let report = db.run_expiry_report(Timestamp(NOW), PERIOD).await.unwrap();
    let sizes: Vec<&str> = report.table_bytes.iter().map(|(t, _)| t.as_str()).collect();
    assert!(sizes.contains(&"runs") && sizes.contains(&"events"));
    assert!(report.table_bytes.iter().all(|(_, bytes)| *bytes > 0));
    let want = RunExpiryReport {
        old: Some(OldRuns {
            past: 13,
            free: 3,
            deploy: 1,
            approved: 3,
            fork_approved: 1,
            pinned: 1,
            logs: 2,
            artifacts: 1,
            outputs: 1,
        }),
        ended: 14,
        first_ended_at: Some(OLD),
        table_bytes: report.table_bytes.clone(),
    };
    assert_eq!(report, want);

    // A server clock that jumped ahead makes no Run old before its time.
    let ahead = db
        .run_expiry_report(Timestamp(i64::MAX), 100_000 * DAY)
        .await
        .unwrap();
    assert_eq!(ahead.old, Some(OldRuns::default()));
    tdb.cleanup().await;
}

/// The count of old Runs writes here, through a view that calls a function.
/// Postgres refuses that in the report, and what was counted before it is there.
/// Kills: a report in a transaction that may write; one that gives up the sizes
/// with the long count, on the installs that are too large for it.
#[tokio::test]
async fn a_count_that_fails_leaves_the_sizes_and_nothing_written() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    run(&tdb, "old", "succeeded", OLD).await;
    sqlx::raw_sql(
        "CREATE TABLE written (n int);
         CREATE FUNCTION write_row() RETURNS boolean LANGUAGE plpgsql VOLATILE AS
             $$ BEGIN INSERT INTO written VALUES (1); RETURN false; END $$;
         ALTER TABLE artifacts RENAME TO artifacts_aside;
         CREATE VIEW artifacts AS SELECT id AS run_id FROM runs WHERE write_row()",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    let written = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM written")
            .fetch_one(&tdb.pool)
            .await
            .unwrap()
    };
    // Outside the report the same statement writes.
    sqlx::query(PAST_PERIOD)
        .bind(NOW)
        .bind(PERIOD)
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    let before = written().await;
    assert!(before > 0);

    let report = db.run_expiry_report(Timestamp(NOW), PERIOD).await.unwrap();
    assert_eq!(report.old, None);
    assert_eq!((report.ended, report.first_ended_at), (1, Some(OLD)));
    assert!(report
        .table_bytes
        .iter()
        .any(|(table, _)| table == "events"));
    assert_eq!(written().await, before);
    tdb.cleanup().await;
}

/// The report finds the old Runs and the approvals in the indexes made for them,
/// and looks up the rest by Run. Full reads are turned off and the other indexes
/// that would do are dropped, as in `stores::run_rows`: what is shown is that the
/// conditions are those of the indexes.
/// Kills: a condition edited in the statement or in the index alone, so that the
/// report reads every event ever written.
#[tokio::test]
async fn the_report_reads_no_whole_table() {
    let Some((tdb, _)) = migrated().await else {
        return;
    };
    let mut tx = tdb.pool.begin().await.unwrap();
    sqlx::raw_sql(&format!(
        "DROP INDEX runs_created_at_idx;
         DROP INDEX idx_events_run_seq;
         SET LOCAL enable_seqscan = off;
         SET LOCAL enable_bitmapscan = off;
         PREPARE past AS {PAST_PERIOD};
         PREPARE ended AS {ENDED}"
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    for (execute, reads) in [
        (
            "past(7, 7)",
            vec![
                "runs_finished_idx on runs",
                "events_gate_approved_idx on events",
            ],
        ),
        (
            "ended",
            vec!["Index Only Scan using runs_finished_idx on runs"],
        ),
    ] {
        let rows = sqlx::raw_sql(&format!("EXPLAIN EXECUTE {execute}"))
            .fetch_all(&mut *tx)
            .await
            .unwrap();
        let plan: Vec<String> = rows.iter().map(|r| sqlx::Row::get(r, 0)).collect();
        let plan = plan.join("\n");
        for read in reads {
            assert!(plan.contains(read), "no `{read}` in\n{plan}");
        }
        assert!(!plan.contains("Seq Scan"), "{plan}");
    }
    tx.rollback().await.unwrap();
    tdb.cleanup().await;
}
