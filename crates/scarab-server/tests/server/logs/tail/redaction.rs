//! The ledger and redaction (I1), and failure causes (I10).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use scarab_engine::stores::*;
use scarab_engine::{
    AttemptId, Db, LogRowKind, LogStreamId, LogStreamState, NotStoredReason, StepId, Timestamp,
};
use scarab_server::LogService;
use scarab_testkit::InMemoryObjectStore;

use crate::logs::tail::{
    drive_until, forge_spec, run, running, sealer, stream, until, LiveLog, ReadScript, World,
    ATTEMPT, STEP,
};

// ---------------------------------------------------------------------------
// I1: the ledger and redaction
// ---------------------------------------------------------------------------

/// I1/I7: the stack records every value the launch mounts (the forge token
/// the outer layer minted) in the unit's ledger before the backend is
/// called. Kills: the ledger written after `inner.launch`; a value kind
/// missing from `mounted_secret_values`; the ledger layer not innermost.
#[tokio::test]
async fn the_ledger_is_written_before_the_unit_is_created() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"", true);
    *live.logs_for_launch_check.lock().unwrap() = Some(logs.clone());
    let stack = w.stack(live.clone(), &logs);
    stack.launch(&running(), &forge_spec()).await.unwrap();
    let token = live.launched.lock().unwrap()[0]
        .forge_token
        .as_ref()
        .unwrap()
        .credential
        .as_ref()
        .unwrap()
        .token
        .clone();
    let held = live.ledger_at_launch.lock().unwrap().clone().unwrap();
    assert!(
        held.contains(&token.into_bytes()),
        "the forge token was not in the ledger when the backend launched"
    );
}

/// I1 (2d78464): a re-drive on another replica mints a new token and
/// records a new generation; a tail on this replica holding the old set
/// has its next append refused, reloads, and stores the new token as
/// `***`. Kills: `values_gen` ignored; no reload on `ValuesChanged`.
#[tokio::test]
async fn a_redrive_on_a_peer_is_redacted_before_the_step_can_print_it() {
    let w = World::new().await;
    let (a, b) = (w.logs(), w.logs());
    let live = LiveLog::new(b"", true);
    w.stack(live.clone(), &a)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    let tailer = w.tailer(live.clone(), &a, "replica-a");
    tailer.ensure(&running());
    live.print(b"first line\n");
    until("the first line", || async {
        w.stored(&a, &stream()).await == b"first line\n"
    })
    .await;
    // Replica B re-drives: a new token is minted and recorded.
    w.stack(live.clone(), &b)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    let t2 = live.launched.lock().unwrap()[1]
        .forge_token
        .as_ref()
        .unwrap()
        .credential
        .as_ref()
        .unwrap()
        .token
        .clone();
    live.print(format!("token {t2}\n").as_bytes());
    live.stop();
    until("the stream completes", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    let stored = String::from_utf8(w.stored(&a, &stream()).await).unwrap();
    assert!(!stored.contains(&t2), "{stored}");
    assert!(stored.contains("token ***"), "{stored}");
}

/// I1: a server that starts after a re-drive loads every generation: the
/// token the re-drive replaced is redacted too. Kills: loading only the
/// newest generation.
#[tokio::test]
async fn a_restarted_server_redacts_the_token_a_redrive_replaced() {
    let w = World::new().await;
    let a = w.logs();
    let live = LiveLog::new(b"", true);
    let stack = w.stack(live.clone(), &a);
    stack.launch(&running(), &forge_spec()).await.unwrap();
    stack.launch(&running(), &forge_spec()).await.unwrap();
    let tokens: Vec<String> = live
        .launched
        .lock()
        .unwrap()
        .iter()
        .map(|s| {
            s.forge_token
                .as_ref()
                .unwrap()
                .credential
                .as_ref()
                .unwrap()
                .token
                .clone()
        })
        .collect();
    assert_ne!(tokens[0], tokens[1]);
    // A fresh process: nothing in memory, the same keys.
    let fresh = w.logs();
    let tailer = w.tailer(live.clone(), &fresh, "fresh");
    live.print(format!("{} {}\n", tokens[0], tokens[1]).as_bytes());
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&fresh, &stream()).await, b"*** ***\n");
}

/// I1: a re-launch that fails after its ledger write keeps every value
/// (the running unit may hold either token). Kills: forgetting values on a
/// launch error.
#[tokio::test]
async fn a_failed_relaunch_keeps_the_values_of_the_running_unit() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"", true);
    let stack = w.stack(live.clone(), &logs);
    stack.launch(&running(), &forge_spec()).await.unwrap();
    live.launch_fails.store(true, Ordering::SeqCst);
    stack.launch(&running(), &forge_spec()).await.unwrap_err();
    let tokens: Vec<String> = live
        .launched
        .lock()
        .unwrap()
        .iter()
        .map(|s| {
            s.forge_token
                .as_ref()
                .unwrap()
                .credential
                .as_ref()
                .unwrap()
                .token
                .clone()
        })
        .collect();
    let values = logs.reload_values(&stream()).await.unwrap();
    for t in &tokens {
        assert!(values.values().contains(&t.clone().into_bytes()), "{t}");
    }
}

/// I1 (93b7733, Q3 = B): a unit launched by an earlier version (no ledger
/// row, a Pod without the label) gets one `not_stored` marker and no
/// source byte, however often it is ensured. Kills: any read of a unit
/// with no ledger; the marker repeated.
#[tokio::test]
async fn a_unit_without_a_ledger_stores_one_marker_and_no_bytes() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"token-from-0.6\n", true);
    live.unlabelled.store(true, Ordering::SeqCst);
    let tailer = w.tailer(live.clone(), &logs, "a");
    drive_until(&tailer, &running(), "closed", || async {
        w.state(&stream()).await == Some(LogStreamState::Closed)
    })
    .await;
    for _ in 0..5 {
        tailer.ensure(&running());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let rows = w.rows(&stream()).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, LogRowKind::NotStored);
    assert_eq!(rows[0].reason, Some(NotStoredReason::NoLedger));
    assert_eq!(live.opens(), 0, "no source byte read");
}

/// I1: an ended unit an earlier version launched, which no tail of this
/// version saw run, is closed by the pending-final-read query with one
/// `not_stored` marker (it started) and no source read. Kills: no pending
/// query for units with no ledger.
#[tokio::test]
async fn an_ended_unit_without_a_ledger_is_closed_by_the_pending_query() {
    let w = World::new().await;
    let logs = w.logs();
    // Running when the ledger was added (migration 0099 records it).
    w.db.seed_log_legacy_unit(&stream());
    w.db.mark_attempt_execution_started(
        &run(),
        &StepId(STEP.into()),
        &AttemptId(ATTEMPT.into()),
        Timestamp(5),
    )
    .await
    .unwrap();
    w.end_attempt().await;
    let live = LiveLog::new(b"secret-from-0.6\n", false);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.sweep().await;
    until("closed", || async {
        w.state(&stream()).await == Some(LogStreamState::Closed)
    })
    .await;
    assert_eq!(w.markers(&stream()).await, [LogRowKind::NotStored]);
    assert_eq!(live.opens(), 0);
}

/// I1 (85b29e0 iv): a unit with a ledger whose Pod lacks the label (an
/// earlier version made the Pod) is not read. Kills: the label check
/// removed.
#[tokio::test]
async fn a_pod_without_the_ledger_label_stores_no_bytes() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"s3cr3t-value"]).await;
    let live = LiveLog::new(b"s3cr3t-value\n", true);
    live.unlabelled.store(true, Ordering::SeqCst);
    let tailer = w.tailer(live.clone(), &logs, "a");
    drive_until(&tailer, &running(), "closed", || async {
        w.state(&stream()).await == Some(LogStreamState::Closed)
    })
    .await;
    assert_eq!(w.markers(&stream()).await, [LogRowKind::NotStored]);
    assert!(w.stored(&logs, &stream()).await.is_empty());
}

/// I1 (772c34f): a value that starts with `***` is redacted after a broken
/// read and a retry; nothing classifies a difference by `***`. Kills: a
/// `***`-based classification (the 0.6.x "from now on" path).
#[tokio::test]
async fn a_value_starting_with_stars_is_redacted_after_a_retry() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"***starry-secret"]).await;
    let live = LiveLog::new(b"a ***starry-secret b\n", true);
    live.script(ReadScript {
        fail_after: Some(3),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the first part", || async {
        !w.rows(&stream()).await.is_empty()
    })
    .await;
    live.print(b"c ***starry-secret d\n");
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"a *** b\nc *** d\n");
    assert!(w.markers(&stream()).await.is_empty());
}

/// I1 prefix rule, at the tail: a log whose confirmed end is inside the
/// start of a value stores `***`. Kills: no prefix rule at a confirmed end.
#[tokio::test]
async fn a_confirmed_end_inside_a_value_prefix_stores_stars() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"token-value"]).await;
    let live = LiveLog::new(b"ends in token-va", false);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"ends in ***");
}

/// I1 suffix rule, at the tail: after a rotation the source starts inside
/// a value; its tail of at least 8 bytes is `***` in the part after the
/// `source_restarted` row. Kills: no suffix rule after a restart.
#[tokio::test]
async fn a_part_after_a_restart_starting_inside_a_value_stores_stars() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"ghs_0123456789abcdef"]).await;
    let live = LiveLog::new(b"first\n", true);
    live.script(ReadScript {
        chunk: 64,
        fail_after: Some(1),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("first", || async {
        w.stored(&logs, &stream()).await == b"first\n"
    })
    .await;
    // The read breaks; the kubelet rotates the file meanwhile: the new
    // one starts mid-value.
    live.rotate(b"6789abcdef rest\n");
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.markers(&stream()).await, [LogRowKind::SourceRestarted]);
    assert_eq!(w.stored(&logs, &stream()).await, b"first\n*** rest\n");
}

/// I1 suffix rule on the first part (ADR-0082): the kubelet rotated the
/// file before the first read, so the log starts with the last 12 bytes
/// of a value; they are `***`. The first read is cut into 5-byte chunks
/// and breaks; the second reads the log in one chunk and matches the
/// stored digests, so no `source_restarted` row and no second copy. Kills:
/// the suffix rule only after a restart; a start decided by how the source
/// is cut.
#[tokio::test]
async fn a_first_part_starting_inside_a_value_stores_stars_and_rereads_equal() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"ghs_0123456789abcdef"]).await;
    let live = LiveLog::new(b"456789abcdef rest\n", true);
    live.script(ReadScript {
        chunk: 5,
        fail_after: Some(3),
        ..Default::default()
    });
    live.script(ReadScript {
        chunk: 64,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the first read's part", || async {
        w.stored(&logs, &stream()).await.starts_with(b"*** re")
    })
    .await;
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"*** rest\n");
    assert!(w.markers(&stream()).await.is_empty());
}

/// The lengths of the stored output rows of `s`.
async fn output_lens(w: &World, s: &LogStreamId) -> Vec<u64> {
    w.rows(s)
        .await
        .into_iter()
        .filter(|r| r.is_output())
        .map(|r| r.len)
        .collect()
}

/// ADR-0082 §3: a read that breaks after emitting the `***` of a span
/// that may still grow (`abc` read, `abcdefgh` could follow) stores a row
/// that ends inside the starred run and no byte of the span; the re-read,
/// cut in other chunks, emits the same `***` at the same place, matches
/// the stored digests and appends the rest. Kills: a span's bytes emitted
/// before its end is known; a re-read that differs from the stored part
/// by its cut.
#[tokio::test]
async fn a_read_broken_with_a_span_open_stores_no_byte_of_it_and_rereads_equal() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"abc", b"abcdefgh"]).await;
    let live = LiveLog::new(b"x abcdefgh y\n", true);
    live.script(ReadScript {
        chunk: 7,
        fail_after: Some(1),
        ..Default::default()
    });
    live.script(ReadScript {
        chunk: 3,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the first read's row", || async {
        w.stored(&logs, &stream()).await.starts_with(b"x ***")
    })
    .await;
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"x *** y\n");
    assert_eq!(
        output_lens(&w, &stream()).await,
        [5, 3],
        "the first row ends inside the starred run"
    );
    assert!(w.markers(&stream()).await.is_empty());
}

/// ADR-0082 §3: a read that breaks while the start of the part can still
/// be inside a value (the leading interval is pending) stores nothing; the
/// re-read in other chunks stores `***` for the value's tail, with no
/// `source_restarted` row. Kills: bytes emitted while the lead is pending.
#[tokio::test]
async fn a_read_broken_while_the_lead_is_pending_stores_nothing_and_rereads_equal() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"0123456789abcdefghij"]).await;
    let live = LiveLog::new(b"456789abcdefghij rest\n", true);
    live.script(ReadScript {
        chunk: 4,
        fail_after: Some(2),
        ..Default::default()
    });
    live.script(ReadScript {
        chunk: 5,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    // A broken read is retried when the driver ensures the stream again.
    drive_until(&tailer, &running(), "the second read", || async {
        live.opens() >= 2
    })
    .await;
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"*** rest\n");
    assert_eq!(
        output_lens(&w, &stream()).await,
        [9],
        "the broken read stored no row"
    );
    assert!(w.markers(&stream()).await.is_empty());
}

/// ADR-0082 §3: two values that overlap (`user:hunter2pw` and
/// `hunter2pw-and-more-secret`) are one `***`; a re-read one byte per
/// chunk matches the stored digests. Kills: the 0.7.0 scan, which stored
/// `-and-more-secret` (32c3c10).
#[tokio::test]
async fn overlapping_values_store_one_run_and_reread_one_byte_per_chunk_equal() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"user:hunter2pw", b"hunter2pw-and-more-secret"])
        .await;
    let live = LiveLog::new(b"dsn=user:hunter2pw-and-more-secret\nnext\n", true);
    live.script(ReadScript {
        chunk: 64,
        fail_after: Some(1),
        ..Default::default()
    });
    live.script(ReadScript {
        chunk: 1,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the first read's row", || async {
        !w.rows(&stream()).await.is_empty()
    })
    .await;
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"dsn=***\nnext\n");
    assert!(w.markers(&stream()).await.is_empty());
}

/// ADR-0082 §3, the whole-part interval: a first part that is lines 2-3
/// of a multi-line value (the kubelet rotated the file between its lines)
/// and ends there at a confirmed end stores `***`. Kills: no whole-part
/// interval (both lines stored).
#[tokio::test]
async fn a_first_part_inside_a_multi_line_value_stores_stars() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(
        &logs,
        &[b"-----BEGIN KEY-----\nMIIEvQIBADANBgkq\nhkiG9w0BAQEFAASC\nBKcwggSjAgEAAoIB\n-----END KEY-----\n"],
    )
    .await;
    let live = LiveLog::new(b"MIIEvQIBADANBgkq\nhkiG9w0BAQEFAASC\n", false);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"***");
}

/// ADR-0082 §3: a unit whose values add up to more than 256 KiB gets one
/// `not_stored` (`values_too_large`) marker and no source byte is read;
/// its failure causes are replaced. Kills: a cap that redacts part of a
/// value; reading the source before the size check.
#[tokio::test]
async fn values_over_the_cap_store_one_marker_and_no_bytes() {
    let w = World::new().await;
    let logs = w.logs();
    let big = vec![b'q'; scarab_server::logs::MAX_VALUE_BYTES + 1];
    w.ledger(&logs, &[&big]).await;
    let live = LiveLog::new(b"qqqq and more\n", true);
    let tailer = w.tailer(live.clone(), &logs, "a");
    drive_until(&tailer, &running(), "closed", || async {
        w.state(&stream()).await == Some(LogStreamState::Closed)
    })
    .await;
    let rows = w.rows(&stream()).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, LogRowKind::NotStored);
    assert_eq!(rows[0].reason, Some(NotStoredReason::ValuesTooLarge));
    assert_eq!(live.opens(), 0, "no source byte read");
    assert_eq!(
        logs.redact_text_for_handle("pod-build", "pull failed: qqqq")
            .await,
        scarab_server::logs::CAUSE_NOT_STORED
    );
}

// ---------------------------------------------------------------------------
// I10: failure causes
// ---------------------------------------------------------------------------

/// I10 (RC-5): a failure cause is redacted on a process that neither
/// launched nor tailed the unit: it loads the ledger by handle. Kills: a
/// cache-only redaction.
#[tokio::test]
async fn a_failure_cause_is_redacted_on_a_process_that_neither_launched_nor_tailed() {
    let w = World::new().await;
    let launcher = w.logs();
    w.ledger(&launcher, &[b"s3cr3t-value"]).await;
    let other = w.logs();
    assert_eq!(
        other
            .redact_text_for_handle("pod-build", "pull failed: s3cr3t-value rejected")
            .await,
        "pull failed: *** rejected"
    );
}

/// I10: a cause about a unit with no ledger is replaced by a fixed text.
/// Kills: the 0.6.x union fallback left in.
#[tokio::test]
async fn a_cause_of_a_unit_without_a_ledger_is_replaced() {
    let w = World::new().await;
    let logs = w.logs();
    assert_eq!(
        logs.redact_text_for_handle("pod-unknown", "token abc")
            .await,
        scarab_server::logs::CAUSE_NOT_STORED
    );
}

/// I1 (Q1 = A): a ledger generation in Postgres holds no value in clear,
/// opens only under its own unit and generation, and a load with a
/// generation missing or not openable here is an error, never "fewer
/// values". Kills: a seal without AAD; a load that skips a generation.
#[tokio::test]
async fn ledger_rows_hold_no_plaintext_and_open_only_under_their_unit() {
    let Some(tdb) = crate::common::migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = Arc::new(scarab_db_postgres::PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let db = pg.clone() as Arc<dyn Db>;
    let seal = sealer();
    let logs =
        LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone()).with_sealer(seal.clone());
    let value = |v: &[u8]| scarab_engine::MountedValue {
        kind: scarab_engine::MountedValueKind::Secret,
        value: v.to_vec(),
        repo: None,
        minted: None,
        identity: None,
    };
    logs.record_launch_values(
        &stream(),
        None,
        vec![value(b"plain-secret-1")],
        Timestamp(1),
    )
    .await
    .unwrap();
    logs.record_launch_values(
        &stream(),
        None,
        vec![value(b"plain-secret-2")],
        Timestamp(2),
    )
    .await
    .unwrap();
    let rows = db.log_unit_ledger(&stream()).await.unwrap().unwrap();
    assert_eq!(rows.generations.len(), 2);
    for g in &rows.generations {
        let hay = &g.sealed;
        assert!(
            !hay.windows(14).any(|w| w.starts_with(b"plain-secret")),
            "generation {} holds a value in clear",
            g.gen
        );
        // Under another unit's or generation's AAD it does not open.
        let other = LogStreamId::new(&run(), &StepId("other".into()), &AttemptId(ATTEMPT.into()));
        assert!(seal
            .open(hay, &scarab_server::logs::ledger_aad(&other, g.gen))
            .is_err());
        assert!(seal
            .open(hay, &scarab_server::logs::ledger_aad(&stream(), g.gen + 1))
            .is_err());
    }
    // Both generations load.
    let fresh =
        LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone()).with_sealer(seal.clone());
    assert_eq!(
        fresh.load_values(&stream()).await.unwrap().values().len(),
        2
    );
    // A replica with other keys: a local error, not fewer values.
    let other_keys =
        LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone()).with_sealer(sealer());
    assert!(matches!(
        other_keys.load_values(&stream()).await,
        Err(scarab_server::logs::LedgerError::Local(_))
    ));
    // A generation gone (an accident): a local error.
    sqlx::query("DELETE FROM log_unit_values WHERE gen = 1")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let after = LogService::new(Arc::new(InMemoryObjectStore::new()), db).with_sealer(seal);
    assert!(matches!(
        after.load_values(&stream()).await,
        Err(scarab_server::logs::LedgerError::Local(_))
    ));
    tdb.cleanup().await;
}
