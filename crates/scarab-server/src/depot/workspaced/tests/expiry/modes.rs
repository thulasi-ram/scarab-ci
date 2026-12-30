//! What `SCARAB_DEPOT_EXPIRY` makes of rows that are past their retention.

use std::time::Duration;

use crate::base::config::{Config, DepotExpiry};
use crate::base::metrics;
use crate::depot::depot_expiry::{report_pass, spawn_expiry, ExpiryReport, RetentionRegistry};
use crate::depot::workspaced::tests::expiry::{
    expire_now, expiry_drain, expiry_rows_of, expiry_ttls, seed_run,
};
use crate::depot::workspaced::tests::{depot_config, swap_db, DepotHarness};
use crate::depot::workspaced::PACK_RECLAIM_ADVISORY_LOCK;
use crate::serve::boot::{retention_config, spawn_depot_expiry};

/// Every row of every table that expiry writes, as one digest.
async fn digest(db: &sqlx::PgPool) -> Vec<String> {
    let mut digests = Vec::new();
    for table in [
        "depot_packs",
        "depot_pack_members",
        "depot_drain_records",
        "depot_fence_borrows",
        "depot_fence_writes",
        "step_runs",
        "attempts",
    ] {
        let sql = format!(
            "SELECT md5(COALESCE(string_agg(t::text, '|' ORDER BY t::text), '')) FROM {table} t"
        );
        digests.push(
            sqlx::query_scalar(&sql)
                .fetch_one(db)
                .await
                .expect("digest a table"),
        );
    }
    digests
}

/// Wait for something a spawned loop does.
async fn eventually<F: std::future::Future<Output = bool>>(what: &str, done: impl Fn() -> F) {
    for _ in 0..1_000 {
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never happened: {what}");
}

/// Past their retention: a record nothing holds, a pack from before borrow
/// tracking without a record, and a record that a living one borrows from.
/// `report` counts all three, says that two could go, and changes no row. `on`
/// then deletes exactly those two.
///
/// Mutations killed: `report` runs the deleting pass; `report` leaves out the
/// recordless arm, the held records or the floor; `report` deletes in either arm.
#[tokio::test]
async fn report_mode_counts_and_deletes_nothing() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let free = expiry_drain(&h, "free", "free").await;
    let bare = expiry_drain(&h, "bare", "bare").await;
    let held = expiry_drain(&h, "held", "held").await;
    let young = expiry_drain(&h, "young", "young").await;
    for run in ["free", "bare", "held"] {
        seed_run(db, run, "succeeded", 3600, false).await;
    }
    for (sql, fence) in [
        (
            "DELETE FROM depot_drain_records WHERE fence_key = $1",
            &bare,
        ),
        (
            "UPDATE depot_packs SET created_at = 5 WHERE fence_key = $1",
            &bare,
        ),
    ] {
        sqlx::query(sql)
            .bind(fence)
            .execute(db)
            .await
            .expect("lose the record");
    }
    sqlx::query(
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         VALUES ($1, $2, 'young', 0)",
    )
    .bind(&young)
    .bind(&held)
    .execute(db)
    .await
    .expect("an edge");
    let (packs, bytes): (i64, i64) = sqlx::query_as(
        "SELECT count(*), sum(bytes)::bigint FROM depot_packs WHERE fence_key IN ($1, $2)",
    )
    .bind(&free)
    .bind(&bare)
    .fetch_one(db)
    .await
    .expect("measure what can go");
    let before = digest(db).await;

    let report = report_pass(db, &expiry_ttls()).await.expect("a report");
    let want = ExpiryReport {
        past_ttl: 3,
        ready: 2,
        ready_packs: packs,
        ready_bytes: bytes,
        borrowed: 1,
    };
    assert_eq!(report, want);
    assert_eq!(
        report.to_string(),
        format!(
            "depot expiry (report): 3 stored outputs are past their retention; 2 could go now \
             ({packs} packs, {bytes} bytes); 1 are held, 1 of them by a newer output. \
             Nothing was deleted. More can go after these: what only they needed."
        )
    );

    // A Run from before borrow tracking that is still open holds the pack
    // without a record, as it does in mode `on`.
    seed_run(db, "open", "running", 3600, false).await;
    let floor = report_pass(db, &expiry_ttls()).await.expect("a report");
    assert_eq!((floor.past_ttl, floor.ready, floor.borrowed), (3, 1, 1));
    seed_run(db, "open", "succeeded", 3600, false).await;

    // As the server starts it.
    let every = Duration::from_millis(1);
    let task = spawn_expiry(db.clone(), expiry_ttls(), DepotExpiry::Report, 100, every);
    eventually("the report", || async {
        metrics::depot_expiry_report() == Some((3, 2))
    })
    .await;
    task.expect("report runs a task").abort();
    let mut text = String::new();
    metrics::render(&mut text);
    for line in [
        "scarab_depot_expiry_mode{mode=\"report\"} 1",
        "scarab_depot_expiry_past_ttl_records 3",
        "scarab_depot_expiry_ready_records 2",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}: {text}");
    }
    assert_eq!(digest(db).await, before, "report changed a row");

    assert_eq!(expire_now(db, &expiry_ttls()).await, 2);
    for (fence, gone) in [
        (&free, true),
        (&bare, true),
        (&held, false),
        (&young, false),
    ] {
        assert_eq!(expiry_rows_of(db, fence).await.0 == 0, gone, "{fence}");
    }
}

/// `off` starts nothing; `on` deletes the same record.
///
/// Mutation killed: `off` runs a pass.
#[tokio::test]
async fn off_runs_no_pass() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let fence = expiry_drain(&h, "free", "free").await;
    seed_run(db, "free", "succeeded", 3600, false).await;

    let every = Duration::from_millis(1);
    let off = spawn_expiry(db.clone(), expiry_ttls(), DepotExpiry::Off, 100, every);
    assert!(off.is_none());
    let on = spawn_expiry(db.clone(), expiry_ttls(), DepotExpiry::On, 100, every);
    eventually("the deletion", || async {
        expiry_rows_of(db, &fence).await == (0, 0, 0, 0)
    })
    .await;
    on.expect("on runs a task").abort();
}

/// The server starts expiry in the mode its configuration names. With `report`
/// the rows are counted and stay, with `off` nothing starts, and with `on` the
/// same rows go.
///
/// Mutation killed: the server's start passes a mode of its own.
#[tokio::test]
async fn the_configured_mode_reaches_the_loop() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let fence = expiry_drain(&h, "free", "free").await;
    // Past the 14 days the configuration keeps packs for.
    seed_run(db, "free", "succeeded", 15 * 24 * 3600, false).await;
    let before = digest(db).await;
    let url = swap_db(&h.pg.admin_url, &h.pg.dbname);
    let start = |depot_expiry| {
        let config = Config {
            depot_expiry,
            ..depot_config(h.tmp.path(), h.tmp.path())
        };
        let profiles = RetentionRegistry::from_config(&config).unwrap();
        spawn_depot_expiry(&config, profiles, &url).expect("start expiry")
    };

    let report = start(DepotExpiry::Report).expect("report runs a task");
    eventually("the report", || async {
        metrics::depot_expiry_report() == Some((1, 1))
    })
    .await;
    report.abort();
    assert!(start(DepotExpiry::Off).is_none());
    assert_eq!(digest(db).await, before, "nothing may go yet");

    let on = start(DepotExpiry::On).expect("on runs a task");
    eventually("the deletion", || async {
        expiry_rows_of(db, &fence).await == (0, 0, 0, 0)
    })
    .await;
    on.abort();
}

/// A fence without a record that has a staged pack beside its committed one is
/// refused by the victim transaction. Neither `report` nor the nomination
/// counts it. Without the staged pack both do.
///
/// Mutation killed: the recordless arm looks at committed packs alone.
#[tokio::test]
async fn a_recordless_fence_with_a_staged_pack_is_not_counted() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    sqlx::query(
        "INSERT INTO depot_packs (pack_key, fence_key, kind, bytes, committed, created_at) \
         VALUES ('done', 'f', 'body', 7, TRUE, 5), ('staged', 'f', 'body', 7, FALSE, 5)",
    )
    .execute(db)
    .await
    .expect("two packs of one fence");
    let report = report_pass(db, &expiry_ttls()).await.expect("a report");
    assert_eq!((report.past_ttl, report.ready), (0, 0));
    assert_eq!(expire_now(db, &expiry_ttls()).await, 0);

    sqlx::query("DELETE FROM depot_packs WHERE pack_key = 'staged'")
        .execute(db)
        .await
        .expect("the reclaimer takes the staged pack");
    let report = report_pass(db, &expiry_ttls()).await.expect("a report");
    assert_eq!(
        (report.past_ttl, report.ready, report.ready_bytes),
        (1, 1, 7)
    );
    assert_eq!(expire_now(db, &expiry_ttls()).await, 1);
}

/// While another session holds the pass lock, the loop deletes nothing and
/// counts each pass it left out. It goes on when the lock is free.
///
/// Mutation killed: a held lock that no number shows.
#[tokio::test]
async fn a_held_pass_lock_is_counted() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let db = &h.state.db;
    let fence = expiry_drain(&h, "free", "free").await;
    seed_run(db, "free", "succeeded", 3600, false).await;
    let mut holder = db.acquire().await.expect("a session").detach();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(PACK_RECLAIM_ADVISORY_LOCK)
        .execute(&mut holder)
        .await
        .expect("hold the lock");

    let before = metrics::depot_expiry_lock_busy();
    let every = Duration::from_millis(1);
    let on = spawn_expiry(db.clone(), expiry_ttls(), DepotExpiry::On, 100, every);
    eventually("two passes that found the lock held", || async {
        metrics::depot_expiry_lock_busy() >= before + 2
    })
    .await;
    assert!(expiry_rows_of(db, &fence).await.0 > 0, "nothing went");
    sqlx::Connection::close(holder).await.expect("let go");
    eventually("the deletion", || async {
        expiry_rows_of(db, &fence).await == (0, 0, 0, 0)
    })
    .await;
    on.expect("on runs a task").abort();
}

/// The server's days and those of a profile, for logs and for artifacts, are four
/// different numbers.
///
/// Mutations killed: the days for logs and those for artifacts exchanged; a sweeper
/// that is not given the profiles.
#[test]
fn the_sweeper_gets_the_periods_of_logs_and_of_artifacts() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("retention.yaml");
    let audit = "profiles: [{ name: audit, log_ttl_days: 60, artifact_ttl_days: 20 }]";
    std::fs::write(&file, audit).expect("write the profiles");
    let config = Config {
        retention_config_file: Some(file.to_string_lossy().into_owned()),
        ..depot_config(dir.path(), dir.path())
    };
    let profiles = RetentionRegistry::from_config(&config).expect("the profiles");
    let sweeper = retention_config(&config, &profiles);
    let days = |ms: i64| ms / (24 * 60 * 60 * 1000);
    let of = |profile| {
        (
            days(sweeper.logs.of(profile)),
            days(sweeper.artifacts.of(profile)),
        )
    };
    assert_eq!((of(None), of(Some("audit"))), ((30, 90), (60, 20)));
}
