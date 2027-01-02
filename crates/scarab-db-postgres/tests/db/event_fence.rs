//! The fence of `event_log` against real Postgres, with a second session that
//! writes: a reader that goes by the mark never passes a row that commits
//! later. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.
//!
//! Not covered: a prepared transaction (the test Postgres allows none) and a
//! standby.

use crate::common::{migrated_db, wait_until_blocked, TestDb};
use scarab_db_postgres::event_log::{EventLog, EventLogMark, MarkedRows};
use scarab_db_postgres::PostgresDb;
use sqlx::{PgExecutor, PgPool};

async fn world() -> Option<TestDb> {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    Some(tdb)
}

/// Write one Run event at `at`; its number.
async fn write<'e>(exec: impl PgExecutor<'e>, run: &str, at: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO events (run_id, version, at, payload) VALUES ($1, 1, $2, '{}') RETURNING seq",
    )
    .bind(run)
    .bind(at)
    .fetch_one(exec)
    .await
    .unwrap()
}

async fn mark(pool: &PgPool, log: EventLog) -> EventLogMark {
    let mark = EventLogMark::take(pool, log).await.unwrap();
    mark.expect("the log has a row")
}

async fn read(pool: &PgPool, mark: &EventLogMark) -> MarkedRows {
    mark.read(pool, 0, 100).await.unwrap()
}

/// The INSERT is stopped by a trigger, which runs once its number is handed
/// out. Kills: a reader that goes by the highest committed row, and a mark that
/// also waits for whoever started after it (a busy log would never be read).
#[tokio::test]
async fn a_writer_stopped_after_nextval_holds_the_reader_back() {
    let Some(tdb) = world().await else { return };
    let pool = &tdb.pool;
    sqlx::raw_sql(
        "CREATE FUNCTION stop_here() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN PERFORM pg_advisory_xact_lock(1); RETURN NEW; END $$;
         CREATE TRIGGER stop_here BEFORE INSERT ON events
           FOR EACH ROW WHEN (NEW.run_id = 'run-slow') EXECUTE FUNCTION stop_here()",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(1)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let slow = tokio::spawn({
        let pool = pool.clone();
        async move { write(&pool, "run-slow", 1).await }
    });
    wait_until_blocked(pool, "INSERT INTO events%").await;
    let fast = write(pool, "run-fast", 2).await;

    let mark = mark(pool, EventLog::Runs).await;
    assert_eq!(mark.seq(), fast);
    let MarkedRows::Writing(pids) = read(pool, &mark).await else {
        panic!("the slow writer has a lower number and is still open");
    };
    assert!(matches!(pids[..], [Some(_)]), "{pids:?}");

    let mut later = pool.begin().await.unwrap();
    write(&mut *later, "run-later", 3).await;
    gate.rollback().await.unwrap();
    let slow = slow.await.unwrap();
    assert!(slow < fast, "{slow} was handed out before {fast}");
    assert_eq!(read(pool, &mark).await, MarkedRows::Rows(vec![slow, fast]));
    assert_eq!(
        mark.read(pool, slow, 1).await.unwrap(),
        MarkedRows::Rows(vec![fast])
    );
    later.rollback().await.unwrap();
    tdb.cleanup().await;
}

/// Transactions run between the two statements of a mark, and of a read.
/// Kills: either pair in the other order. A mark that lists the writers first
/// takes `second` for the end of the log with nobody to wait for, and a read
/// that takes the rows first finds the writer gone and its row not among them.
#[tokio::test]
async fn the_statements_of_the_fence_run_in_their_order() {
    let Some(tdb) = world().await else { return };
    let pool = &tdb.pool;
    let log = EventLog::Runs;
    let first = write(pool, "run-1", 1).await;
    let mut slow = pool.begin().await.unwrap();
    let mut numbers = (0, 0);
    let between = async {
        let slow = write(&mut *slow, "run-slow", 2).await;
        numbers = (slow, write(pool, "run-fast", 3).await);
    };
    let early = EventLogMark::take_with_pause(pool, log, between).await;
    let early = early.unwrap().expect("the log has a row");
    let (missed, second) = numbers;
    assert!(first < missed && missed < second, "{first} {numbers:?}");
    assert_eq!(early.seq(), first, "`{missed}` is below any later end");

    let late = mark(pool, log).await;
    assert_eq!(late.seq(), second);
    let between = async { slow.commit().await.unwrap() };
    let rows = late.read_with_pause(pool, 0, 100, between).await.unwrap();
    assert!(
        matches!(rows, MarkedRows::Writing(_)),
        "the writer was open when the read began: {rows:?}"
    );
    tdb.cleanup().await;
}

/// Kills: a reader that waits for the missing number of a write that was
/// rolled back.
#[tokio::test]
async fn a_rolled_back_writer_leaves_a_gap_that_is_passed() {
    let Some(tdb) = world().await else { return };
    let pool = &tdb.pool;
    let mut undone = pool.begin().await.unwrap();
    write(&mut *undone, "run-undone", 1).await;
    let kept = write(pool, "run-kept", 2).await;

    let mark = mark(pool, EventLog::Runs).await;
    assert!(matches!(read(pool, &mark).await, MarkedRows::Writing(_)));
    undone.rollback().await.unwrap();
    assert_eq!(read(pool, &mark).await, MarkedRows::Rows(vec![kept]));
    tdb.cleanup().await;
}

/// Kills: one mark for all the logs, which a slow write to any would hold.
#[tokio::test]
async fn a_slow_writer_holds_only_its_own_log() {
    let Some(tdb) = world().await else { return };
    let pool = &tdb.pool;
    let mut slow = pool.begin().await.unwrap();
    write(&mut *slow, "run-slow", 1).await;
    write(pool, "run-fast", 2).await;
    let sign_in: i64 =
        sqlx::query_scalar("INSERT INTO sign_ins (at, kind) VALUES (1, 'refused') RETURNING seq")
            .fetch_one(pool)
            .await
            .unwrap();

    let runs = mark(pool, EventLog::Runs).await;
    assert!(matches!(read(pool, &runs).await, MarkedRows::Writing(_)));
    let sign_ins = mark(pool, EventLog::SignIns).await;
    assert_eq!(read(pool, &sign_ins).await, MarkedRows::Rows(vec![sign_in]));
    slow.rollback().await.unwrap();
    tdb.cleanup().await;
}

/// What a stray statement, a clean-up of one's own and a later removal of one
/// Run get, and that the rollback takes the guard away.
/// Kills: no guard; one that UPDATE, or a DELETE of several Runs at once, gets
/// past; a name that opens the whole table, or stays for the next transaction;
/// a revert that leaves the trigger, or does not run twice.
#[tokio::test]
async fn a_run_event_cannot_be_rewritten() {
    let Some(tdb) = world().await else { return };
    let pool = &tdb.pool;
    for run in ["run-1", "run-1", "run-2"] {
        write(pool, run, 1).await;
    }
    let left = || async {
        let runs = "SELECT string_agg(run_id, ' ' ORDER BY seq) FROM events";
        let left: Option<String> = sqlx::query_scalar(runs).fetch_one(pool).await.unwrap();
        left.unwrap_or_default()
    };
    let naming = |run: &str, sql: &str| format!("SET LOCAL scarab.removing_run = '{run}'; {sql}");
    let one = "DELETE FROM events WHERE run_id = 'run-1'";
    // One connection, so what a transaction named would still be there.
    let mut conn = pool.acquire().await.unwrap();
    for refused in [
        "UPDATE events SET at = 2 WHERE run_id = 'run-1'".to_string(),
        one.to_string(),
        naming("run-2", one),
        naming("run-1", "DELETE FROM events"),
        naming("run-1", "UPDATE events SET at = 2 WHERE run_id = 'run-1'"),
    ] {
        let said = sqlx::raw_sql(&refused).execute(&mut *conn).await;
        let said = said.expect_err(&refused).to_string();
        assert!(said.contains("events is append-only"), "{refused}: {said}");
    }
    assert_eq!(left().await, "run-1 run-1 run-2");

    sqlx::raw_sql(&naming("run-1", one))
        .execute(&mut *conn)
        .await
        .unwrap();
    assert_eq!(left().await, "run-2");
    let later = "DELETE FROM events WHERE run_id = 'run-2'";
    assert!(sqlx::raw_sql(later).execute(&mut *conn).await.is_err());

    for _ in 0..2 {
        sqlx::raw_sql(include_str!("../../rollback/0195_revert.sql"))
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    sqlx::raw_sql(later).execute(&mut *conn).await.unwrap();
    assert_eq!(left().await, "");
    drop(conn);
    PostgresDb::with_pool(pool.clone())
        .migrate()
        .await
        .expect("0195 runs again");
    tdb.cleanup().await;
}

/// A failover to a standby that was behind: the last rows are gone, their
/// numbers are handed out again, and the writers the mark waited for have
/// ended. Kills: a mark that is known by its number only. It would read past
/// row 3, whose new writer is not one of the first.
#[tokio::test]
async fn a_mark_does_not_outlive_numbers_that_are_handed_out_again() {
    let Some(tdb) = world().await else { return };
    let pool = &tdb.pool;
    for at in 1..=3 {
        write(pool, "run-1", at).await;
    }
    let mut lost = pool.begin().await.unwrap();
    assert_eq!(write(&mut *lost, "run-1", 4).await, 4);
    assert_eq!(write(pool, "run-1", 5).await, 5);
    let before = mark(pool, EventLog::Runs).await;
    assert!(matches!(read(pool, &before).await, MarkedRows::Writing(_)));

    lost.rollback().await.unwrap();
    sqlx::raw_sql(
        // A standby that was behind never ran a DELETE, so no trigger saw one.
        "ALTER TABLE events DISABLE TRIGGER events_append_only;
         DELETE FROM events WHERE seq > 2;
         SELECT setval(pg_get_serial_sequence('events', 'seq'), 2)",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut again = pool.begin().await.unwrap();
    assert_eq!(write(&mut *again, "run-2", 13).await, 3);
    write(pool, "run-2", 14).await;
    assert_eq!(write(pool, "run-2", 15).await, before.seq());

    assert_eq!(read(pool, &before).await, MarkedRows::Gone);
    let after = mark(pool, EventLog::Runs).await;
    assert!(matches!(read(pool, &after).await, MarkedRows::Writing(_)));
    again.commit().await.unwrap();
    assert_eq!(
        read(pool, &after).await,
        MarkedRows::Rows(vec![1, 2, 3, 4, 5])
    );
    tdb.cleanup().await;
}

/// The argument of the module needs numbers handed out one by one, upwards.
/// Kills: a migration that gives a log's sequence a cache, where a session
/// keeps low numbers for a later transaction.
#[tokio::test]
async fn every_log_hands_its_numbers_out_in_rising_order() {
    let Some(tdb) = world().await else { return };
    for log in EventLog::ALL {
        let empty = EventLogMark::take(&tdb.pool, log).await.unwrap();
        assert!(empty.is_none(), "{empty:?}");
        let sequence: (i64, i64, bool) = sqlx::query_as(
            "SELECT seqcache, seqincrement, seqcycle FROM pg_sequence
              WHERE seqrelid = pg_get_serial_sequence($1, 'seq')::regclass",
        )
        .bind(log.table())
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        assert_eq!(sequence, (1, 1, false), "{log:?}");
    }
    tdb.cleanup().await;
}
