//! `prune_sent_outbox`: which messages go, how the walk goes on, and that a Run
//! whose messages are gone sends no message a second time.

use std::collections::BTreeSet;

use super::*;
use scarab_engine::ports::{ExecState, FailureClass, OutboxPrune};
use scarab_engine::{Scheduler, REFUSAL_STATUS};
use scarab_testkit::{FakeClock, FakeExecutor};

/// A server clock that never decides: the store's own says less.
const AHEAD: Timestamp = Timestamp(i64::MAX);

/// Prune from the oldest message on until the walk ends, `limit` at a time.
async fn prune_all(db: &dyn Db, limit: u32) -> u64 {
    let (mut deleted, mut after) = (0, OutboxId(0));
    loop {
        let pruned = db.prune_sent_outbox(after, AHEAD, 0, limit).await.unwrap();
        deleted += pruned.deleted;
        match pruned.next {
            Some(next) => after = next,
            None => return deleted,
        }
    }
}

/// The messages that stay fill the first windows, and the one that goes is
/// behind them. A message whose row is gone can be written again, and that is
/// how the test sees which one went.
/// Kills: an unsent message, a dead letter, a refusal or a message of a Run that
/// still goes on deleted; a walk that ends at a window that deleted nothing.
async fn only_a_sent_message_of_an_ended_run_goes(db: &dyn Db) {
    let (ended, live) = (RunId("ended".into()), RunId("live".into()));
    for run in [&ended, &live] {
        db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
        db.record_transition(run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
    }
    db.record_transition(&ended, RunStatus::Running, RunStatus::Succeeded)
        .await
        .unwrap();
    let messages = [
        msg(&ended, "launch_step", "unsent"),
        msg(&ended, "launch_step", "dead"),
        msg(&ended, REFUSAL_STATUS, "refusal"),
        msg(&live, "launch_step", "of-a-live-run"),
        msg(&RunId("none".into()), "launch_step", "of-no-run"),
        msg(&ended, "launch_step", "sent"),
    ];
    for m in &messages {
        db.enqueue_outbox(m).await.unwrap();
    }
    for m in db.claim_outbox("test", None, 16, 0).await.unwrap() {
        match m.idempotency_key.as_str() {
            "unsent" => {}
            "dead" => db.dead_letter_outbox(m.id).await.unwrap(),
            _ => db.mark_dispatched(m.id).await.unwrap(),
        }
    }

    assert_eq!(prune_all(db, 2).await, 1);
    for m in &messages {
        db.enqueue_outbox(m).await.unwrap();
    }
    let unsent = db.claim_outbox("test", None, 16, 0).await.unwrap();
    let keys: Vec<&str> = unsent.iter().map(|m| m.idempotency_key.as_str()).collect();
    assert_eq!(keys, ["unsent", "sent"]);
}

contract_test!(sent_outbox_rows, only_a_sent_message_of_an_ended_run_goes);

/// A full window whose messages are all too young ends the walk. One with an old
/// message in it does not, whatever comes first, and neither does one with a
/// message dated after the store's clock.
/// Kills: a pass that reads the whole table each time; a server whose clock was
/// ahead for a while and whose messages keep the walk from all that follow.
async fn the_walk_ends_at_a_window_of_young_messages(db: &dyn Db) {
    const HOUR: i64 = 60 * 60 * 1000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let (young, ahead) = (now - HOUR, now + 240 * HOUR);
    let run = RunId("r".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    let windows = [
        ([young, 0], true),
        ([ahead, ahead], true),
        ([young, young], false),
        ([0, 0], true),
    ];
    for (i, at) in windows.iter().flat_map(|(at, _)| at).enumerate() {
        let m = OutboxMessage {
            at: Timestamp(*at),
            ..msg(&run, "launch_step", &format!("m{i}"))
        };
        db.enqueue_outbox(&m).await.unwrap();
    }
    let ids: Vec<OutboxId> = db
        .claim_outbox("test", None, 16, 0)
        .await
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect();
    for (i, (at, goes_on)) in windows.iter().enumerate() {
        let after = if i == 0 { OutboxId(0) } else { ids[2 * i - 1] };
        let pruned = db
            .prune_sent_outbox(after, AHEAD, 24 * HOUR, 2)
            .await
            .unwrap();
        let next = goes_on.then_some(ids[2 * i + 1]);
        assert_eq!(pruned, OutboxPrune { deleted: 0, next }, "{at:?}");
    }
}

contract_test!(
    sent_outbox_walk,
    the_walk_ends_at_a_window_of_young_messages
);

/// The period counts from the end of the Run, on the earlier of the two clocks.
/// Kills: an age taken from the message or from the start of the Run; a server
/// clock that jumped ahead and deletes what is not due.
#[tokio::test]
async fn the_period_counts_from_the_end_of_the_run() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let now: i64 = sqlx::query_scalar("SELECT (extract(epoch FROM now()) * 1000)::bigint")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    for (run, ended_days_ago) in [("due", 91), ("not-due", 89)] {
        sqlx::query(
            "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, updated_at)
             VALUES ($1, 'succeeded', 1, 1, $2, $3)",
        )
        .bind(run)
        .bind(now - 200 * DAY)
        .bind(now - ended_days_ago * DAY)
        .execute(&tdb.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO outbox (run_id, kind, payload, idempotency_key, created_at, dispatched_at)
             VALUES ($1, 'launch_step', '{}', $1, $2, $2)",
        )
        .bind(run)
        .bind(now - 200 * DAY)
        .execute(&tdb.pool)
        .await
        .unwrap();
    }
    for (server_clock, deletes) in [(now - 10 * DAY, 0), (now + 10 * DAY, 1)] {
        let pruned = db
            .prune_sent_outbox(OutboxId(0), Timestamp(server_clock), 90 * DAY, 10)
            .await
            .unwrap();
        assert_eq!(pruned.deleted, deletes, "at {server_clock}");
    }
    let left: Vec<String> = sqlx::query_scalar("SELECT run_id FROM outbox")
        .fetch_all(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, ["not-due"]);
    tdb.cleanup().await;
}

/// What a person does to a Run between two deletes of its messages.
#[derive(Debug, Clone, Copy)]
enum Round {
    /// Its Step fails, in a Check lane, so the Run succeeds.
    Fail,
    /// A Retry of the failed Step, which succeeds.
    Retry,
    /// A Rerun, another one while its Attempt runs, and a cancel.
    Interrupt,
}

/// A Run ends, all its messages are deleted, and what is done to it next writes
/// messages with keys that it never had: launches, statuses, verdicts of the
/// Check lane, and the stops of an Attempt by a Rerun and by a cancel.
/// Kills: a key without the generation, the intervention or the Attempt in it, so
/// that after a delete a message of an earlier round would be written and sent
/// again.
#[tokio::test]
async fn nothing_done_to_a_run_after_the_delete_repeats_a_key() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let (run, step) = (RunId("r".into()), StepId("lint".into()));
    let spec: StepSpec = serde_json::from_value(serde_json::json!({
        "image": "img", "command": ["x"], "env": [], "check_lane": "advisory"
    }))
    .unwrap();
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(&run, &step, Some(&spec), &[], Timestamp(0))
        .await
        .unwrap();
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    let sched = Scheduler::new(&db, &clock, &exec, "sched").with_outbox_visibility_ms(0);
    let ticks = async || {
        for _ in 0..6 {
            sched.tick(&run).await.unwrap();
        }
    };

    let mut seen = BTreeSet::new();
    let rounds = [
        Round::Fail,
        Round::Retry,
        Round::Interrupt,
        Round::Interrupt,
    ];
    for round in rounds {
        let mut kinds = vec!["launch:", "status:", "lane:"];
        match round {
            Round::Fail => {
                exec.script_outcome(ExecState::Failed {
                    exit_code: Some(1),
                    class: FailureClass::Step,
                    cause: None,
                });
                ticks().await;
            }
            Round::Retry => {
                exec.script_outcome(ExecState::Succeeded);
                scarab_engine::retry_step(&db, &clock, &run, &step, None)
                    .await
                    .unwrap();
                ticks().await;
            }
            Round::Interrupt => {
                kinds.extend(["supersede:", "cancel:"]);
                for _ in 0..2 {
                    scarab_engine::rerun_step(&db, &clock, &run, &step, None)
                        .await
                        .unwrap();
                    // No outcome is scripted, so the Attempt goes on.
                    ticks().await;
                }
                let cancelled = scarab_engine::cancel_run_request(&db, &clock, &run, None, None);
                assert!(cancelled.await.unwrap());
            }
        }
        assert!(db.run_status(&run).await.unwrap().unwrap().is_terminal());
        sqlx::query("UPDATE outbox SET dispatched_at = 1 WHERE dispatched_at IS NULL")
            .execute(&tdb.pool)
            .await
            .unwrap();
        let keys: Vec<String> = sqlx::query_scalar("SELECT idempotency_key FROM outbox")
            .fetch_all(&tdb.pool)
            .await
            .unwrap();
        for kind in kinds {
            let has = keys.iter().any(|k| k.starts_with(kind));
            assert!(has, "{round:?}: no {kind} in {keys:?}");
        }
        assert_eq!(prune_all(&db, 100).await, keys.len() as u64);
        for key in keys {
            assert!(seen.insert(key.clone()), "{round:?} repeats {key}");
        }
    }
    tdb.cleanup().await;
}
