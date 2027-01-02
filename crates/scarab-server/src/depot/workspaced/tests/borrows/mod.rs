//! `depot repair-records` ([`crate::depot::borrows`]) against a real Postgres: what it
//! leaves out, what it refuses, and what others see while it runs.

mod exact;

use std::collections::BTreeSet;
use std::time::Duration;

use sqlx::postgres::PgConnectOptions;
use sqlx::{ConnectOptions as _, Connection as _, PgConnection, PgPool};

use crate::depot::borrows::{
    borrows, connect, never_needed, swap, End, Faults, Limits, Options, Plan, Servers,
};
use crate::depot::depot_expiry::{
    expire_committed_fences_once, expire_without_the_pass_lock, is_borrowed, report_pass,
};
use crate::depot::edges::MigrationWait;
use crate::depot::workspaced::tests::claim::holder;
use crate::depot::workspaced::tests::expiry::{expiry_drain, expiry_ttls, seed_run};
use crate::depot::workspaced::tests::{swap_db, DepotHarness, TestPg};
use crate::depot::workspaced::PACK_RECLAIM_ADVISORY_LOCK;

/// `trim`, for small graphs: every record with two rows or more can lose one. The
/// test's own pool has no name, so it is an unknown session.
pub(super) fn on() -> Options {
    Options {
        on: true,
        servers_checked: true,
        free_disk_mb: Some(10_000),
        max_wal_mb: 1_000,
        max_mbps: 1_000,
        limits: Limits {
            reduce_above: 1,
            // An earlier session that was dropped lets go of its lock soon.
            pass_wait: Duration::from_secs(10),
            tries: 1,
            pause: Duration::ZERO,
            migration: MigrationWait {
                at_most: Duration::ZERO,
                every: Duration::from_millis(5),
            },
            ..Limits::default()
        },
        faults: Faults::default(),
    }
}

async fn run(pg: &TestPg, options: &Options) -> (End, String) {
    let db = connect(&swap_db(&pg.admin_url, &pg.dbname), options.on)
        .await
        .expect("a session");
    let mut lines = Vec::new();
    let end = borrows(db, options, &mut |line| lines.push(line)).await;
    (end, lines.join("\n"))
}

/// Success records, posted now by the clock that wrote the epoch.
async fn records(db: &PgPool, fences: &[&str]) {
    sqlx::query(
        "INSERT INTO depot_drain_records (fence_key, run, step, attempt, version, posted_at, record) \
         SELECT f, 'r', f, 'a1', 1, EXTRACT(EPOCH FROM now())::bigint, '{}'::jsonb \
         FROM unnest($1::text[]) f",
    )
    .bind(fences)
    .execute(db)
    .await
    .expect("records");
}

pub(super) async fn edges(db: &PgPool, rows: &[(&str, &str)]) {
    for (borrower, owner) in rows {
        sqlx::query(
            "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
             VALUES ($1, $2, 'r', 7)",
        )
        .bind(borrower)
        .bind(owner)
        .execute(db)
        .await
        .expect("an edge");
    }
}

/// Every row, marks and the table's file too: a table that was replaced is not
/// the same.
pub(super) async fn table(db: &PgPool) -> (BTreeSet<(String, String, bool)>, String) {
    let rows: Vec<(String, String, bool)> =
        sqlx::query_as("SELECT borrower_fence, owner_fence, via_chain FROM depot_fence_borrows")
            .fetch_all(db)
            .await
            .expect("read the rows");
    let file = sqlx::query_scalar("SELECT pg_relation_filepath('depot_fence_borrows')")
        .fetch_one(db)
        .await
        .expect("the file");
    (rows.into_iter().collect(), file)
}

pub(super) fn rows(want: &[(&str, &str, bool)]) -> BTreeSet<(String, String, bool)> {
    let mark = [("#complete", "#complete", false)];
    want.iter()
        .chain(&mark)
        .map(|(b, o, via)| (b.to_string(), o.to_string(), *via))
        .collect()
}

/// Wait until `sql` answers TRUE.
async fn until(db: &PgPool, sql: &str) {
    for _ in 0..1_000 {
        let yes: bool = sqlx::query_scalar(sql).fetch_one(db).await.expect("ask");
        if yes {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("never true: {sql}");
}

/// Wait until no other session is connected to the database.
async fn alone(session: &mut PgConnection) {
    for _ in 0..1_000 {
        let alone: bool = sqlx::query_scalar(
            "SELECT count(*) = 1 FROM pg_stat_activity \
             WHERE datname = current_database() AND usename IS NOT NULL",
        )
        .fetch_one(&mut *session)
        .await
        .expect("ask");
        if alone {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("another session stays");
}

/// `pg_locks` lists the whole server, and the table has the same OID in every
/// test's database (`scarab_testkit::postgres`), hence the database here.
const SOMEONE_WAITS_FOR_THE_TABLE: &str = "SELECT EXISTS (SELECT 1 FROM pg_locks \
     WHERE NOT granted AND relation = 'depot_fence_borrows'::regclass \
       AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))";

/// The five of the full graph of [`full`], oldest first.
const FIVE: [&str; 5] = ["a", "b", "c", "d", "e"];

/// Five records that each borrow from all the earlier ones, as before 0.28.1.
async fn full(db: &PgPool) -> Vec<(&'static str, &'static str)> {
    records(db, &FIVE).await;
    let mut all = Vec::new();
    for (n, borrower) in FIVE.into_iter().enumerate() {
        all.extend(FIVE[..n].iter().map(|owner| (borrower, *owner)));
    }
    edges(db, &all).await;
    all
}

const CHAIN: [(&str, &str, bool); 4] = [
    ("b", "a", false),
    ("c", "b", true),
    ("d", "c", true),
    ("e", "d", true),
];

/// Mutations killed: `trim-report` swaps; its session can write; a number that is
/// left out.
#[tokio::test]
async fn report_changes_nothing_and_says_what_on_would_do() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    full(&pg.pool).await;
    let before = table(&pg.pool).await;
    let options = Options {
        on: false,
        servers_checked: false,
        free_disk_mb: None,
        ..on()
    };
    let (end, text) = run(&pg, &options).await;
    assert_eq!((&end, end.exit_code()), (&End::Reported, 0), "{text}");
    assert_eq!(table(&pg.pool).await, before);
    for part in [
        "5 records with 10 rows. 6 rows repeat others; 4 stay.",
        "Proof passed",
        "go back to the file system",
        "WAL: data_checksums ",
        "replication slots",
        "of free disk on the volume with `pg_wal`",
        "An older Scarab MAY BE CONNECTED",
        "Nothing was changed.",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }

    let url = swap_db(&pg.admin_url, &pg.dbname);
    let mut session = connect(&url, false).await.expect("a session");
    let written = sqlx::query("DELETE FROM depot_fence_borrows")
        .execute(&mut session)
        .await;
    assert!(written.is_err(), "the session of `trim-report` can write");
}

/// The chain is left. Then the records are deleted in each of the 120 orders,
/// passing over those that expiry's own check holds: no record that lives ever
/// misses one it needs, and in the end all are gone.
///
/// Mutations killed: a row too many is dropped; a mark, a Run or a time is lost
/// on the way; the row `#complete` is not written again.
#[tokio::test]
async fn whatever_expires_first_every_needed_fence_stays() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    let needs = full(db).await;
    // The row of a borrower that is gone holds nothing and goes too.
    edges(db, &[("gone", "a")]).await;
    let (end, text) = run(&pg, &on()).await;
    assert_eq!(end, End::Swapped, "{text}");
    assert_eq!(table(db).await.0, rows(&CHAIN), "{text}");
    let same: bool = sqlx::query_scalar(
        "SELECT bool_and(run = 'r' AND created_at = 7) FROM depot_fence_borrows \
         WHERE borrower_fence <> '#complete'",
    )
    .fetch_one(db)
    .await
    .expect("read the rows");
    assert!(same, "the rows kept their Run and time");

    let mut session = db.acquire().await.expect("a session");
    for order in orders(&FIVE) {
        let mut tx = session.begin().await.expect("begin");
        let mut living = FIVE.to_vec();
        while !living.is_empty() {
            let before = living.len();
            for fence in &order {
                if !living.contains(fence) || is_borrowed(&mut tx, fence).await.expect("ask") {
                    continue;
                }
                delete(&mut tx, fence).await;
                living.retain(|f| f != fence);
                for (borrower, owner) in &needs {
                    assert!(
                        !living.contains(borrower) || living.contains(owner),
                        "{order:?}: {borrower} lives and {owner} is gone"
                    );
                }
            }
            assert!(living.len() < before, "{order:?}: {living:?} never go");
        }
        tx.rollback().await.expect("roll back");
    }
}

/// As expiry does it.
async fn delete(db: &mut PgConnection, fence: &str) {
    for sql in [
        "DELETE FROM depot_drain_records WHERE fence_key = $1",
        "DELETE FROM depot_fence_borrows WHERE borrower_fence = $1",
    ] {
        let done = sqlx::query(sql).bind(fence).execute(&mut *db).await;
        done.expect("delete");
    }
}

fn orders(of: &[&'static str]) -> Vec<Vec<&'static str>> {
    if of.is_empty() {
        return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for (n, first) in of.iter().enumerate() {
        let rest = [&of[..n], &of[n + 1..]].concat();
        all.extend(orders(&rest).into_iter().map(|mut order| {
            order.insert(0, *first);
            order
        }));
    }
    all
}

/// A second `trim` finds nothing and leaves the table's file alone. When a new
/// record gives it something to do, the marks of the first time stay: those
/// records lose nothing this time, and still need what their owners lead to.
///
/// Mutations killed: `via_chain` says only what this run dropped (red team F1);
/// a swap that drops no row.
#[tokio::test]
async fn a_second_on_keeps_the_marks_of_the_first() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    full(db).await;
    assert_eq!(run(&pg, &on()).await.0, End::Swapped);
    let after = table(db).await;
    let (end, text) = run(&pg, &on()).await;
    assert_eq!(end, End::Nothing, "{text}");
    assert_eq!(table(db).await, after);

    records(db, &["f"]).await;
    edges(db, &[("f", "e"), ("f", "a")]).await;
    assert_eq!(run(&pg, &on()).await.0, End::Swapped);
    let mut want = CHAIN.to_vec();
    want.push(("f", "e", true));
    assert_eq!(table(db).await.0, rows(&want));
}

/// Records with few rows, as 0.28.1 and later write them, lose none and get no
/// mark, although one of the rows repeats others.
#[tokio::test]
async fn a_record_with_few_rows_keeps_them() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    full(db).await;
    let mut options = on();
    options.limits.reduce_above = 3;
    assert_eq!(run(&pg, &options).await.0, End::Swapped);
    let mut want = vec![("b", "a", false), ("e", "d", true)];
    want.extend([("c", "a", false), ("c", "b", false)]);
    want.extend([("d", "a", false), ("d", "b", false), ("d", "c", false)]);
    assert_eq!(table(db).await.0, rows(&want));
}

/// A drain has written its record and rows and commits only when the swap waits
/// for the table. Its rows all stay, also on a database whose transactions are
/// REPEATABLE READ by default. An error record and one from before the epoch
/// keep theirs as well, and nothing is dropped because of a way through them.
///
/// The 501 error records without a row do not count as new.
///
/// Mutations killed: the level is left to the default (red team F2); every
/// record that was not read counts against the limit (red team C3); only the
/// records that were read are written back; error records and old ones count as
/// being on the way.
#[tokio::test]
async fn a_drain_during_the_swap_keeps_its_rows() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    full(db).await;
    records(db, &["error", "old", "x"]).await;
    for sql in [
        "UPDATE depot_drain_records SET record = '{\"error\": \"no\"}' WHERE fence_key = 'error'",
        "UPDATE depot_drain_records SET posted_at = 5 WHERE fence_key = 'old'",
        "INSERT INTO depot_drain_records \
             (fence_key, run, step, attempt, version, posted_at, record) \
         SELECT 'error' || n, run, 'error' || n, attempt, version, posted_at, record \
         FROM depot_drain_records, generate_series(1, 501) n WHERE fence_key = 'error'",
    ] {
        sqlx::query(sql).execute(db).await.expect("another record");
    }
    let through = [
        ("error", "a"),
        ("error", "b"),
        ("old", "a"),
        ("old", "b"),
        ("x", "error"),
        ("x", "old"),
        ("x", "b"),
    ];
    edges(db, &through).await;
    sqlx::query(&format!(
        "ALTER DATABASE {} SET default_transaction_isolation = 'repeatable read'",
        pg.dbname
    ))
    .execute(db)
    .await
    .expect("another default");

    let mut drain = db.begin().await.expect("a drain");
    for sql in [
        "INSERT INTO depot_drain_records \
             (fence_key, run, step, attempt, version, posted_at, record) \
         SELECT 'late', run, 'late', attempt, version, posted_at, '{}'::jsonb \
         FROM depot_drain_records WHERE fence_key = 'a'",
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         SELECT 'late', f, 'r', 7 FROM unnest(ARRAY['a', 'b', 'c']) f",
    ] {
        sqlx::query(sql).execute(&mut *drain).await.expect("drain");
    }
    let options = on();
    let commit = async {
        until(db, SOMEONE_WAITS_FOR_THE_TABLE).await;
        drain.commit().await.expect("commit the drain");
    };
    let ((end, text), ()) = tokio::join!(run(&pg, &options), commit);
    assert_eq!(end, End::Swapped, "{text}");
    let mut want = CHAIN.to_vec();
    want.extend(["a", "b", "c"].map(|owner| ("late", owner, false)));
    want.extend(through.map(|(b, o)| (b, o, false)));
    assert_eq!(table(db).await.0, rows(&want));
}

/// An expiry pass whose lock is gone has a victim at its borrower check when
/// the swap commits. The victim stays: the check sees either the new rows or no
/// row `#complete`. A statement whose snapshot is older than the swap sees the
/// latter for certain, and answers with an error, not with "nobody".
///
/// Mutations killed: expiry's check without the row; the row read by a
/// statement of its own.
#[tokio::test]
async fn a_reader_that_waited_for_the_swap_does_not_see_nobody() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let victim = expiry_drain(&h, "victim", "victim").await;
    seed_run(db, "victim", "succeeded", 3600, false).await;
    full(db).await;
    edges(db, &[("a", victim.as_str()), ("b", victim.as_str())]).await;

    let mut old = db.begin().await.expect("begin");
    for sql in [
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "SELECT count(*) FROM runs",
    ] {
        sqlx::query(sql)
            .execute(&mut *old)
            .await
            .expect("an old snapshot");
    }

    let mut options = on();
    options.faults.before_commit = Some(
        "DO $$ BEGIN WHILE NOT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted \
             AND relation = 'depot_fence_borrows'::regclass \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database())) \
         LOOP PERFORM pg_sleep(0.005); END LOOP; END $$",
    );
    let ttls = expiry_ttls();
    let reader = async {
        until(
            db,
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE granted \
               AND mode = 'AccessExclusiveLock' \
               AND relation = 'depot_fence_borrows'::regclass \
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .await;
        expire_without_the_pass_lock(db, &victim, &ttls).await
    };
    let ((end, text), expired) = tokio::join!(run(&h.pg, &options), reader);
    assert_eq!(end, End::Swapped, "{text}");
    assert!(!matches!(expired, Ok(true)), "the victim is needed");
    let lives: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM depot_drain_records WHERE fence_key = $1)",
    )
    .bind(&victim)
    .fetch_one(db)
    .await
    .expect("look for the victim");
    assert!(lives);

    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM depot_fence_borrows")
        .fetch_one(&mut *old)
        .await
        .expect("count");
    assert_eq!(seen, 0, "the old snapshot is what this test is about");
    let answer = is_borrowed(&mut old, &victim).await;
    let error = answer.expect_err("an empty table is no answer").to_string();
    assert!(error.contains("#complete"), "{error}");
}

/// Without the row `#complete` expiry deletes nothing and says why, and
/// `trim-report` gives no numbers.
#[tokio::test]
async fn expiry_deletes_nothing_without_the_mark() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let fence = holder(&h, "free", b"free", 0).await;
    seed_run(db, "free", "succeeded", 3600, false).await;
    sqlx::query("TRUNCATE depot_fence_borrows")
        .execute(db)
        .await
        .expect("empty the table");
    let pass = expire_committed_fences_once(db, &expiry_ttls(), 100).await;
    let error = pass.expect_err("no pass").to_string();
    assert!(error.contains("#complete"), "{error}");
    assert!(report_pass(db, &expiry_ttls()).await.is_err());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM depot_packs WHERE fence_key = $1")
        .bind(&fence)
        .fetch_one(db)
        .await
        .expect("count");
    assert!(left > 0);
}

/// The session dies between the last row and `COMMIT`. All is as it was, and
/// the next `trim` does it.
#[tokio::test]
async fn a_kill_before_the_commit_changes_nothing() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    full(db).await;
    let before = table(db).await;
    let mut options = on();
    options.faults.before_commit = Some("SELECT pg_terminate_backend(pg_backend_pid())");
    let (end, text) = run(&pg, &options).await;
    assert!(matches!(end, End::Refused(_)), "{text}");
    assert_eq!(table(db).await, before);
    assert_eq!(run(&pg, &on()).await.0, End::Swapped);
    assert_eq!(table(db).await.0, rows(&CHAIN));
}

/// Whatever it cannot be sure of ends `trim` before it writes.
///
/// Mutations killed: each of the checks left out.
#[tokio::test]
async fn on_refuses_what_it_cannot_be_sure_of() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    full(db).await;
    let before = table(db).await;
    let with = |change: fn(&mut Options)| {
        let mut options = on();
        change(&mut options);
        options
    };
    for (options, code, why) in [
        (
            with(|o| o.servers_checked = false),
            2,
            "older Scarab may be connected",
        ),
        (with(|o| o.free_disk_mb = None), 2, "--free-disk-mb"),
        (with(|o| o.free_disk_mb = Some(1_010)), 2, "do not cover"),
        (with(|o| o.limits.fences = 4), 2, "more than 4 records"),
        (with(|o| o.faults.wrong_result = true), 1, "PROOF FAILED"),
    ] {
        let (end, text) = run(&pg, &options).await;
        assert_eq!(end.exit_code(), code, "{why}: {text}");
        assert!(text.contains(why), "{why}: {text}");
        assert!(text.contains("Nothing was changed."), "{text}");
        assert_eq!(table(db).await, before, "{why}");
    }

    // A pass of expiry is at work.
    let mut pass = db.acquire().await.expect("a session").detach();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(PACK_RECLAIM_ADVISORY_LOCK)
        .execute(&mut pass)
        .await
        .expect("hold the lock");
    let mut hasty = on();
    hasty.limits.pass_wait = Duration::ZERO;
    let (end, text) = run(&pg, &hasty).await;
    assert_eq!(end.exit_code(), 2, "{text}");
    assert!(text.contains("did not end"), "{text}");
    pass.close().await.expect("let go");

    // The swap itself, on a session without that lock.
    let url = swap_db(&pg.admin_url, &pg.dbname);
    let mut session = connect(&url, true).await.expect("a session");
    let nothing = Plan {
        records: Vec::new(),
        keep: Vec::new(),
    };
    let end = swap(&mut session, &nothing, &on()).await;
    let Err(End::Refused(why)) = &end else {
        panic!("{end:?}");
    };
    assert!(why.contains("does not hold the lock"), "{why}");
    drop(session);

    for (sql, why) in [
        (
            "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
             VALUES ('#later', '#later', '', 0)",
            "the mark \"#later\"",
        ),
        (
            "UPDATE depot_fence_borrows SET borrower_fence = '#recomputing' \
             WHERE borrower_fence = '#later'",
            "begun to compute these rows anew",
        ),
        (
            "DELETE FROM depot_fence_borrows WHERE borrower_fence LIKE '#%'",
            "no row '#complete'",
        ),
    ] {
        sqlx::query(sql).execute(db).await.expect("change a mark");
        let before = table(db).await;
        let (end, text) = run(&pg, &on()).await;
        assert_eq!(end.exit_code(), 2, "{text}");
        assert!(text.contains(why), "{why}: {text}");
        assert_eq!(table(db).await, before);
    }

    sqlx::query("ALTER TABLE depot_fence_borrows DROP COLUMN via_chain")
        .execute(db)
        .await
        .expect("as before the migration");
    let (end, text) = run(&pg, &on()).await;
    assert_eq!(end.exit_code(), 2, "{text}");
    assert!(text.contains("no server of this version"), "{text}");
}

/// Sessions of another database user count too, also for a user who may not see
/// more of them than the name: one without a name, and one of an older version.
/// One that names itself as something else does not.
///
/// Mutations killed: other users' sessions are only counted, or are left out
/// because their type reads as NULL (red team C5).
#[tokio::test]
async fn sessions_of_other_users_can_be_an_older_server() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let role = format!("{}_reader", pg.dbname);
    for sql in [
        format!("DROP ROLE IF EXISTS {role}"),
        format!("CREATE ROLE {role} LOGIN PASSWORD 'reader'"),
    ] {
        let done = sqlx::query(&sql).execute(&pg.pool).await;
        done.expect("another user");
    }
    let url: PgConnectOptions = swap_db(&pg.admin_url, &pg.dbname).parse().expect("a URL");
    // The pool of the test has no name either.
    pg.pool.close().await;
    let reader = url.clone().username(&role).password("reader");
    let mut reader = reader.connect().await.expect("a session");
    for (name, unknown) in [
        ("", true),
        ("scarab-server/0.0.1", true),
        ("psql", false),
        (crate::base::process::session::NAME, false),
    ] {
        // Postgres takes a moment to end the session that was closed.
        alone(&mut reader).await;
        let named = url.clone().application_name(name);
        let other = named.connect().await.expect("another session");
        let servers = Servers::read(&mut reader).await.expect("read the sessions");
        assert_eq!(
            servers.unknown(),
            unknown,
            "{name:?}: {}",
            servers.refusal()
        );
        other.close().await.expect("close");
    }
    reader.close().await.expect("close");
    let mut admin = url.connect().await.expect("a session");
    sqlx::query(&format!("DROP ROLE {role}"))
        .execute(&mut admin)
        .await
        .expect("drop the other user");
}

/// The Job starts beside the server that migrates: it waits, then goes on.
/// `trim-report` does its work. `trim` looks at the sessions after the wait and
/// refuses, although the operator checked them: that was before the upgrade.
///
/// Mutations killed: no wait; the wait holds up the migration; the word of the
/// operator counts for servers that are still being replaced.
#[tokio::test]
async fn it_waits_for_the_migration_and_goes_on() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let db = &pg.pool;
    full(db).await;
    for on_too in [false, true] {
        for sql in [
            "DELETE FROM depot_fence_borrows WHERE borrower_fence = '#complete'",
            "ALTER TABLE depot_fence_borrows DROP COLUMN via_chain",
        ] {
            let done = sqlx::query(sql).execute(db).await;
            done.expect("as before the migration");
        }
        let mut options = on();
        options.on = on_too;
        options.limits.migration.at_most = Duration::from_secs(60);
        let session = connect(&swap_db(&pg.admin_url, &pg.dbname), on_too)
            .await
            .expect("a session");
        let waits = tokio::sync::Notify::new();
        let mut lines = Vec::new();
        let mut out = |line: String| {
            if line.starts_with("Waiting") {
                waits.notify_one();
            }
            lines.push(line);
        };
        let migrate = async {
            waits.notified().await;
            sqlx::raw_sql(include_str!(
                "../../../../../../scarab-db-postgres/migrations/0165_depot_fence_borrows_complete.sql"
            ))
            .execute(db)
            .await
            .expect("migrate");
        };
        let (end, ()) = tokio::join!(borrows(session, &options, &mut out), migrate);
        let text = lines.join("\n");
        if on_too {
            assert_eq!(end.exit_code(), 2, "{text}");
            assert!(text.contains("run this again once it is over"), "{text}");
        } else {
            assert_eq!(end, End::Reported, "{text}");
        }
    }
}

/// Only a database that one start of this version made needs no repair.
///
/// Mutations killed: an install from before counts as new; so does a new
/// database with copied records, or one without the row of migration 0165.
#[tokio::test]
async fn only_a_database_made_by_this_version_needs_no_repair() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let url = swap_db(&pg.admin_url, &pg.dbname);
    let mut db = connect(&url, true).await.expect("a session");
    // Each a moment after the one before, as one start applies them.
    let made_now =
        "UPDATE _sqlx_migrations SET installed_on = now() + version * interval '1 ms'";
    for (sql, never) in [
        ("SELECT 1", true),
        (
            "UPDATE _sqlx_migrations SET installed_on = now() - interval '1 day' WHERE version < 165",
            false,
        ),
        // A clock that went back between the two.
        (
            "UPDATE _sqlx_migrations SET installed_on = now() - interval '1 day' WHERE version = 165",
            false,
        ),
        (
            "INSERT INTO depot_drain_records \
                 (fence_key, run, step, attempt, version, posted_at, record) \
             VALUES ('old', 'r', 's', 'a1', 1, 7, '{}')",
            false,
        ),
        ("DELETE FROM depot_drain_records", true),
        ("DELETE FROM _sqlx_migrations WHERE version = 165", false),
    ] {
        for sql in [made_now, sql] {
            sqlx::query(sql).execute(&mut db).await.expect(sql);
        }
        assert_eq!(never_needed(&mut db).await.expect("the sign"), never, "{sql}");
    }
}
