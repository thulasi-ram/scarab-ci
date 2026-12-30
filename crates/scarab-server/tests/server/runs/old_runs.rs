//! What the server does about Runs that ended a while ago: the sweep of their
//! sent messages, on the in-memory store, and the daily report, on Postgres,
//! skipped when `SCARAB_TEST_DATABASE_URL` is unset.

use std::sync::Arc;

use scarab_engine::stores::*;
use scarab_engine::{Clock, OutboxId, OutboxMessage, RunId, RunStatus, Timestamp};
use scarab_server::config::RunExpiry;
use scarab_server::retention::{
    report_run_expiry, spawn_run_expiry, sweep_sent_outbox, RETENTION_LEASE, SENT_OUTBOX_BATCH,
    SENT_OUTBOX_KEPT_MS,
};
use scarab_testkit::{FakeClock, InMemoryDb};

use crate::common::fresh_pg;

const DAY: i64 = 24 * 60 * 60 * 1000;
const NOW: i64 = 1_000 * DAY;

/// More sent messages than one batch looks at, of one old Run.
const SENT: u32 = SENT_OUTBOX_BATCH + 1;

/// A store with [`SENT`] of them, whose clock says [`NOW`].
async fn old_sent_messages() -> Arc<InMemoryDb> {
    let db = Arc::new(InMemoryDb::new());
    db.use_clock(Arc::new(FakeClock::new(NOW)));
    let run = RunId("old".into());
    let ended = Timestamp(NOW - SENT_OUTBOX_KEPT_MS - 1);
    db.create_run(&run, 1, 1, ended).await.unwrap();
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.record_transition(&run, RunStatus::Running, RunStatus::Succeeded)
        .await
        .unwrap();
    for i in 0..SENT {
        db.enqueue_outbox(&OutboxMessage {
            id: OutboxId(0),
            run: run.clone(),
            kind: "launch_step".into(),
            payload: serde_json::Value::Null,
            idempotency_key: format!("m{i}"),
            at: ended,
        })
        .await
        .unwrap();
    }
    for m in db.claim_outbox("test", None, SENT, 0).await.unwrap() {
        db.mark_dispatched(m.id).await.unwrap();
    }
    db
}

/// All go in one sweep, and a replica without the retention lease deletes none.
/// Kills: a sweep that stops after its first batch; two replicas that delete at
/// once.
#[tokio::test]
async fn one_sweep_deletes_all_old_sent_messages() {
    let db = old_sent_messages().await;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(NOW));
    let held = db.lease(RETENTION_LEASE, "replica-b", 60_000).await;
    assert_eq!(held.unwrap().owner, "replica-b");
    let by_a = sweep_sent_outbox(&*db, &clock, "replica-a").await.unwrap();
    assert_eq!(by_a, 0);
    let by_b = sweep_sent_outbox(&*db, &clock, "replica-b").await.unwrap();
    assert_eq!(by_b, u64::from(SENT));
}

/// A clock that the sweep of `replica-a` asks once it has the lease. By then
/// `replica-b` has it.
struct LeaseLost(Arc<InMemoryDb>);

#[async_trait::async_trait]
impl Clock for LeaseLost {
    async fn now(&self) -> Timestamp {
        let db = &self.0;
        db.release_lease(RETENTION_LEASE, "replica-a")
            .await
            .unwrap();
        let taken = db.lease(RETENTION_LEASE, "replica-b", 60_000).await;
        assert_eq!(taken.unwrap().owner, "replica-b");
        Timestamp(NOW)
    }

    async fn sleep(&self, _ms: u64) {}
}

/// A replica that loses the lease during a batch does not start another.
/// Kills: a sweep that asks for the lease once and goes on beside the new holder.
#[tokio::test]
async fn a_sweep_stops_after_the_batch_in_which_it_loses_the_lease() {
    let db = old_sent_messages().await;
    let clock: Arc<dyn Clock> = Arc::new(LeaseLost(db.clone()));
    let deleted = sweep_sent_outbox(&*db, &clock, "replica-a").await.unwrap();
    assert_eq!(deleted, u64::from(SENT_OUTBOX_BATCH));
}

/// One report a day for the whole install, and another at once when the period
/// changes. Mode `off` starts nothing.
/// Kills: a report from each replica or at each restart; an operator who changes
/// the period and waits a day to see what it changes; `off` that still counts; a
/// report claimed by a clock far ahead, which would be the last for years.
#[tokio::test]
async fn old_runs_are_counted_once_a_day_for_a_period() {
    let Some((tdb, db)) = fresh_pg().await else {
        return;
    };
    let clock = Arc::new(FakeClock::new(NOW));
    for (later, days, reports) in [
        (0, 400, true),
        (DAY - 1, 400, false),
        (0, 30, true),
        (1, 400, true),
    ] {
        clock.advance(later);
        let report = report_run_expiry(&db, &*clock, days).await.unwrap();
        assert_eq!(report.is_some(), reports, "{later} ms later, {days} days");
    }
    clock.advance(100_000 * DAY);
    let ahead = report_run_expiry(&db, &*clock, 500).await.unwrap();
    assert!(ahead.is_some());
    let claimed_by_now: bool = sqlx::query_scalar(
        "SELECT last_at <= (extract(epoch FROM now()) * 1000)::bigint FROM periodic_claims
         WHERE name = 'run-expiry-report:500'",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert!(claimed_by_now);
    assert!(spawn_run_expiry(db, clock, RunExpiry::Off, 400).is_none());
    tdb.cleanup().await;
}
