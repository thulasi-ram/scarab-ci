//! How a read ends (I2), one writer with markers out of band and bounded
//! cost (I3-I5), terminal is final and global (I6), and liveness (I9).

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState, Executor, LogChunks, LogFrom};
use scarab_engine::stores::*;
use scarab_engine::{
    AttemptOutcome, Db, ExecError, LogRowKind, LogSourceRef, LogSourceState, LogStreamState,
    StepRun, StepSpec, Timestamp,
};
use scarab_server::log_tail::SMALL_LOG_BYTES;
use scarab_server::logs::LogService;
use scarab_server::LogTailer;

use crate::logs::tail::{
    drive_until, now_ms, replica, running, sealer, sidecar_stream, spec, step_run, stream, timing,
    until, LiveLog, ReadScript, World,
};

// ---------------------------------------------------------------------------
// I2: how a read ends
// ---------------------------------------------------------------------------

/// I2 (93b7733): a clean end while the container still runs (a dropped
/// apiserver-kubelet connection) is not a complete log: held bytes are
/// dropped, the stream stays open and the next read stores the rest.
/// Kills: `complete` on a clean end without asking the state.
#[tokio::test]
async fn a_clean_end_while_running_stores_no_held_bytes_and_rereads() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"token-value"]).await;
    let live = LiveLog::new(b"line 1\nhalf tok", true);
    live.script(ReadScript {
        chunk: 64,
        clean_after: Some(1),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("line 1", || async {
        w.stored(&logs, &stream()).await == b"line 1\nhalf "
    })
    .await;
    assert_eq!(w.state(&stream()).await, Some(LogStreamState::Open));
    live.print(b"en-value done\n");
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"line 1\nhalf *** done\n");
}

/// I2: the common race at a real exit — the read ends before the status
/// says `terminated`. The read keeps its position and polls; one source
/// open for a log that is not small. Kills: a re-read on every unconfirmed
/// clean end, and reading a large log twice.
#[tokio::test]
async fn a_clean_end_before_the_status_turns_terminated_completes_without_a_reread() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let log = "all of it\n".repeat(SMALL_LOG_BYTES / 10 + 1).into_bytes();
    let live = LiveLog::new(&log, true);
    live.script(ReadScript {
        chunk: 4096,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("stored", || async { !w.rows(&stream()).await.is_empty() }).await;
    // The container exits; the status still says running for a moment.
    live.set_state(Some(LogSourceState::Running {
        container_id: Some("c1".into()),
    }));
    live.stop();
    tokio::time::sleep(Duration::from_millis(60)).await;
    live.set_state(None);
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(live.opens(), 1);
    assert_eq!(w.stored(&logs, &stream()).await, log);
}

/// I2: a clean end long before the container's reported finish is a
/// glitch: re-read; the re-read is opened after `Ended`, so its end is
/// confirmed without the clock. Kills: skipping the `finished_at` check.
#[tokio::test]
async fn a_glitch_end_followed_by_exit_is_reread() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"one\n", true);
    live.script(ReadScript {
        clean_after: Some(1),
        glitch_finished_in_ms: Some(60_000),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("a second open", || {
        tailer.ensure(&running());
        async { live.opens() >= 2 }
    })
    .await;
    live.print(b"two\n");
    live.stop();
    live.set_state(None);
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"one\ntwo\n");
    assert!(w.markers(&stream()).await.is_empty());
}

/// I2: a read that ended with no byte just before the container finished,
/// inside the clock tolerance, is no proof of a silent container: a Step that
/// prints a line and exits at once would lose it. It is read again at once.
/// Kills: `complete` on an empty read opened while the container ran.
#[tokio::test]
async fn an_empty_read_that_ended_as_the_container_did_is_read_again() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"the only line\n", false);
    live.set_state(Some(LogSourceState::Running {
        container_id: Some("c1".into()),
    }));
    live.script(ReadScript {
        clean_after: Some(0),
        glitch_finished_in_ms: Some(500),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"the only line\n");
    assert_eq!(live.opens(), 2);
}

/// The same for a log cut off after its first line: the second read adds the
/// rest once. `half tok` is held at the first end, since a value may follow.
/// Kills: a second read of an empty log only.
#[tokio::test]
async fn a_short_read_that_ended_as_the_container_did_is_read_again() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"token-value"]).await;
    let live = LiveLog::new(b"building\nhalf token-value, error: disk full\n", false);
    live.set_state(Some(LogSourceState::Running {
        container_id: Some("c1".into()),
    }));
    live.script(ReadScript {
        chunk: 17,
        clean_after: Some(1),
        glitch_finished_in_ms: Some(500),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(
        w.stored(&logs, &stream()).await,
        b"building\nhalf ***, error: disk full\n"
    );
    assert!(w.markers(&stream()).await.is_empty());
    assert_eq!(live.opens(), 2);
}

/// A first read of `bye t` that ended `finished_in_ms` before its container,
/// whose log then never opens again. Its Pod goes a moment later if `gone`,
/// else it stays.
async fn short_read_then_no_log(
    w: &World,
    logs: &Arc<LogService>,
    finished_in_ms: i64,
    gone: bool,
) -> Arc<LiveLog> {
    w.ledger(logs, &[b"token-value"]).await;
    let live = LiveLog::new(b"bye t", false);
    let container_id = Some("c1".to_string());
    let ended = LogSourceState::Ended {
        finished_at: Timestamp(now_ms() + finished_in_ms),
        container_id: container_id.clone(),
    };
    live.states.lock().unwrap().extend([
        LogSourceState::Running { container_id },
        ended.clone(),
        ended.clone(),
        ended.clone(),
    ]);
    live.set_state(Some(if gone { LogSourceState::Gone } else { ended }));
    live.script(ReadScript::default());
    for _ in 0..200 {
        live.script(ReadScript {
            not_found: true,
            ..Default::default()
        });
    }
    live
}

/// I2: the container of a cancelled Step, or of a service at teardown, is
/// removed between a short read and the one after it, and its Pod a moment
/// later; an evicted Pod stays. The log is complete with the bytes the first
/// read held back, and not `incomplete`: nothing says a byte is missing.
/// Kills: giving the first read up unless the Pod is already gone.
#[tokio::test]
async fn a_short_read_stays_complete_when_its_log_does_not_open_again() {
    for gone in [true, false] {
        let w = World::new().await;
        let logs = w.logs();
        let live = short_read_then_no_log(&w, &logs, 0, gone).await;
        let tailer = w.tailer(live.clone(), &logs, "a");
        tailer.ensure(&running());
        until("complete", || async {
            w.state(&stream()).await == Some(LogStreamState::Complete)
        })
        .await;
        assert!(live.opens() > 2, "the log is tried again");
        assert_eq!(w.stored(&logs, &stream()).await, b"bye ***");
        assert!(w.markers(&stream()).await.is_empty());
    }
}

/// The same when the container finished long after the read ended: the read
/// was cut off, so its log is not shown as complete. Kills: taking any short
/// read for the whole log.
#[tokio::test]
async fn a_short_read_known_to_be_cut_off_is_marked_when_the_pod_is_gone() {
    let w = World::new().await;
    let logs = w.logs();
    let live = short_read_then_no_log(&w, &logs, 60_000, true).await;
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the second open", || async { live.opens() >= 2 }).await;
    until("closed", || {
        tailer.end_pass(true);
        async { w.state(&stream()).await == Some(LogStreamState::Closed) }
    })
    .await;
    assert_eq!(w.markers(&stream()).await, [LogRowKind::Incomplete]);
}

/// I2: a read opened after the container ended completes on its clean end
/// whatever the clocks say. Kills: the clock check on such a read.
#[tokio::test]
async fn a_read_opened_after_ended_completes_without_a_clock() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"done\n", false);
    live.set_state(Some(LogSourceState::Ended {
        finished_at: Timestamp(now_ms() + 3_600_000),
        container_id: Some("c1".into()),
    }));
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(live.opens(), 1);
}

/// I2: a sidecar that crashes and restarts keeps its new output: its
/// stream is not completed by the container's end; the next read stores a
/// `source_restarted` row and the new container's log. Kills: `complete`
/// on a restartable container's end.
#[tokio::test]
async fn a_sidecar_that_restarts_keeps_its_new_output() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"db up\n", true);
    live.restartable.store(true, Ordering::SeqCst);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure_sidecar(&running(), 0);
    until("first", || async {
        w.stored(&logs, &sidecar_stream()).await == b"db up\n"
    })
    .await;
    live.stop();
    tokio::time::sleep(Duration::from_millis(50)).await;
    live.restart();
    live.print(b"db up again\n");
    until("the new container's log", || {
        tailer.ensure_sidecar(&running(), 0);
        async { w.stored(&logs, &sidecar_stream()).await == b"db up\ndb up again\n" }
    })
    .await;
    assert_eq!(w.state(&sidecar_stream()).await, Some(LogStreamState::Open));
    assert_eq!(
        w.markers(&sidecar_stream()).await,
        [LogRowKind::SourceRestarted]
    );
}

/// I2: the held bytes of a restarting sidecar's ended container are
/// emitted with the prefix rule, not dropped. Kills: held bytes dropped on
/// `Restarting`.
#[tokio::test]
async fn a_restarting_sidecar_emits_the_held_bytes_of_the_ended_container() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"token-value"]).await;
    let live = LiveLog::new(b"bye t", true);
    live.restartable.store(true, Ordering::SeqCst);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure_sidecar(&running(), 0);
    until("the open", || async { live.opens() >= 1 }).await;
    live.stop();
    until("the held bytes", || async {
        w.stored(&logs, &sidecar_stream()).await == b"bye ***"
    })
    .await;
}

/// I2/I9: a live read that hangs (no byte, no end) of a unit that ended is
/// aborted once the state says `Ended`, and the final read re-opens and
/// completes. Kills: no abort after the unit ends.
#[tokio::test]
async fn a_hung_read_of_an_ended_unit_is_aborted_and_read_again() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"all\n", true);
    live.script(ReadScript {
        hang: true,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the hung open", || async { live.opens() == 1 }).await;
    live.stop();
    // The unit leaves Running: the driver stops ensuring it.
    drive_until(
        &tailer,
        &step_run(AttemptOutcome::Succeeded),
        "complete",
        || async { w.state(&stream()).await == Some(LogStreamState::Complete) },
    )
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"all\n");
    assert_eq!(live.opens(), 2);
}

/// I2 (85b29e0): a unit that settled while no server ran is read by the
/// pending-final-read query. Kills: no pending query.
#[tokio::test]
async fn a_unit_settled_while_no_server_ran_is_read() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"s3cr3t"]).await;
    w.end_attempt().await;
    let live = LiveLog::new(b"printed s3cr3t\n", false);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.sweep().await;
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&logs, &stream()).await, b"printed ***\n");
}

// ---------------------------------------------------------------------------
// I3, I4, I5: one writer, markers out of band, bounded cost
// ---------------------------------------------------------------------------

/// I3 (B-1): two reads in one lease term (a broken read and its retry)
/// never PUT different bytes to one key, and every row's body hashes to
/// its digest. Kills: a counter-based object key.
#[tokio::test]
async fn two_reads_in_one_term_never_rewrite_a_body() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"aaaa\nbbbb\n", true);
    live.script(ReadScript {
        fail_after: Some(2),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("first rows", || async {
        !w.rows(&stream()).await.is_empty()
    })
    .await;
    live.print(b"cccc\n");
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    for (key, bodies) in w.store.puts.lock().unwrap().iter() {
        assert!(bodies.windows(2).all(|b| b[0] == b[1]), "{key} rewritten");
    }
    for row in w.rows(&stream()).await.iter().filter(|r| r.is_output()) {
        let body = logs.read_chunk(row).await.unwrap();
        assert_eq!(
            Some(scarab_server::logs::sha256(&body)),
            row.digest,
            "row {} body",
            row.seq
        );
    }
    assert_eq!(w.stored(&logs, &stream()).await, b"aaaa\nbbbb\ncccc\n");
}

/// I4 (772c34f): a step that prints the marker texts, old and new, changes
/// nothing about how its log is stored: a broken read and a retry add no
/// `source_restarted` row. Kills: marker recognition from bodies.
#[tokio::test]
async fn printed_marker_texts_change_nothing() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let printed: &[u8] = b"\nscarab: the log source restarted; earlier lines may repeat\n\
        [scarab] the log source restarted; lines before this point may be missing or repeat\n";
    let live = LiveLog::new(printed, true);
    live.script(ReadScript {
        chunk: 64,
        fail_after: Some(1),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("first rows", || async {
        !w.rows(&stream()).await.is_empty()
    })
    .await;
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert!(w.markers(&stream()).await.is_empty());
    assert_eq!(w.stored(&logs, &stream()).await, printed);
}

/// I5: a retry verifies the stored part by digests: at most one body GET
/// (the row the source ends inside). Kills: verify by fetching bodies.
#[tokio::test]
async fn a_retry_reads_no_stored_bodies() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let big: Vec<u8> = (0..40_000u32)
        .flat_map(|i| format!("line {i}\n").into_bytes())
        .collect();
    let live = LiveLog::new(&big, true);
    live.script(ReadScript {
        chunk: 8 * 1024,
        fail_after: Some(60),
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("two rows", || async { w.rows(&stream()).await.len() >= 2 }).await;
    let gets_before = w.store.gets.load(Ordering::SeqCst);
    live.stop();
    drive_until(&tailer, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert!(
        w.store.gets.load(Ordering::SeqCst) - gets_before <= 1,
        "the retry fetched stored bodies"
    );
    assert_eq!(w.stored(&logs, &stream()).await, big);
}

/// I5: a value set evicted from the process cache loads again from the
/// ledger with every value. Kills: an eviction that loses values.
#[tokio::test]
async fn an_evicted_cache_entry_reloads_from_the_ledger() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[b"kept-value"]).await;
    logs.forget_values(&stream());
    let set = logs.load_values(&stream()).await.unwrap();
    assert_eq!(set.values(), &[b"kept-value".to_vec()]);
}

// ---------------------------------------------------------------------------
// I6: terminal is final, and global
// ---------------------------------------------------------------------------

/// I6: a stream completed by one replica takes no marker from a peer that
/// reads it later, and three replicas store one copy. Kills: the state
/// check removed.
#[tokio::test]
async fn three_replicas_store_one_copy() {
    let w = World::new().await;
    let reps: Vec<_> = (0..3).map(|_| w.logs()).collect();
    w.ledger(&reps[0], &[]).await;
    let live = LiveLog::new(b"once\n", false);
    let tailers: Vec<_> = reps
        .iter()
        .enumerate()
        .map(|(i, l)| w.tailer(live.clone(), l, &format!("r{i}")))
        .collect();
    for _ in 0..50 {
        for t in &tailers {
            t.ensure(&running());
            t.end_pass(true);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&reps[0], &stream()).await, b"once\n");
    assert!(w.markers(&stream()).await.is_empty());
}

/// I6: a replica that cannot open the ledger's seal (it lacks the key)
/// never writes a terminal marker; a replica with the key stores the log.
/// Kills: a terminal marker from a local error.
#[tokio::test]
async fn a_replica_that_cannot_open_the_seal_never_closes_a_stream() {
    let w = World::new().await;
    let a = w.logs();
    w.ledger(&a, &[b"s3cr3t"]).await;
    // B has other keys.
    let b = replica(&w.db, w.store.clone(), &sealer());
    let live = LiveLog::new(b"x s3cr3t\n", false);
    let tb = w.tailer(live.clone(), &b, "b");
    for _ in 0..40 {
        tb.ensure(&running());
        tb.end_pass(true);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(w.rows(&stream()).await.is_empty(), "B wrote a row");
    assert_ne!(w.state(&stream()).await, Some(LogStreamState::Closed));
    let ta = w.tailer(live.clone(), &a, "a");
    tokio::time::sleep(Duration::from_millis(50)).await; // B's short lease lapses
    drive_until(&ta, &running(), "complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(w.stored(&a, &stream()).await, b"x ***\n");
}

/// I6: a unit that never started (cancelled while Pending: its Pod is
/// gone) gets no marker; its stream is closed. Kills: `incomplete` without
/// `started_at`.
#[tokio::test]
async fn a_unit_that_never_started_gets_no_marker() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    w.end_attempt().await;
    let live = LiveLog::new(b"", false);
    live.set_state(Some(LogSourceState::Gone));
    // The source cannot be opened: the Pod is gone.
    let tailer = w.tailer(
        Arc::new(GoneSource(live.clone())) as Arc<dyn Executor>,
        &logs,
        "a",
    );
    tailer.sweep().await;
    until("closed", || async {
        w.state(&stream()).await == Some(LogStreamState::Closed)
    })
    .await;
    assert!(w.rows(&stream()).await.is_empty());
}

/// A [`LiveLog`] whose source cannot be opened (`NotFound`).
pub(super) struct GoneSource(pub(super) Arc<LiveLog>);

#[async_trait]
impl Executor for GoneSource {
    async fn launch(&self, s: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        self.0.launch(s, spec).await
    }
    async fn poll(&self, h: &ExecHandle) -> Result<ExecState, ExecError> {
        self.0.poll(h).await
    }
    async fn cancel(&self, h: &ExecHandle) -> Result<(), ExecError> {
        self.0.cancel(h).await
    }
    fn unit_handle(&self, s: &StepRun) -> Option<ExecHandle> {
        self.0.unit_handle(s)
    }
    async fn torn_down(&self, h: &ExecHandle) -> Result<bool, ExecError> {
        self.0.torn_down(h).await
    }
    async fn results_delivery_failure(&self, h: &ExecHandle) -> Result<Option<String>, ExecError> {
        self.0.results_delivery_failure(h).await
    }
    async fn workspace_provisioning(
        &self,
        h: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        self.0.workspace_provisioning(h).await
    }
    async fn gate_refusal(&self, g: &StepRun) -> Result<Option<String>, ExecError> {
        self.0.gate_refusal(g).await
    }

    async fn plugin_wait_refusal(&self, g: &StepRun) -> Result<Option<String>, ExecError> {
        self.0.plugin_wait_refusal(g).await
    }
    async fn check_condition(
        &self,
        gate: &scarab_engine::StepRun,
        condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        self.0.check_condition(gate, condition).await
    }
    async fn infra_condition(
        &self,
        h: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        self.0.infra_condition(h).await
    }
    async fn delete_unit_secrets(&self, h: &ExecHandle) -> Result<(), ExecError> {
        self.0.delete_unit_secrets(h).await
    }

    async fn refresh_identity_tokens(
        &self,
        step: &scarab_engine::StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        self.0.refresh_identity_tokens(step, spec).await
    }
    async fn log_source_state(&self, s: &LogSourceRef) -> Result<LogSourceState, ExecError> {
        self.0.log_source_state(s).await
    }
    async fn log_stream(
        &self,
        _s: &StepRun,
        _f: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        Err(ExecError::Other("pods \"p\" not found: NotFound".into()))
    }
}

/// I6: a cancel before any poll saw the unit run still records its start
/// (the decorator asks once first), so its Gone end gets `incomplete`. It
/// never polls: on k8s a poll of an ended unit saves its workspace, and the
/// scheduler's cycle would wait for that (git-bug f234f79).
#[tokio::test]
async fn a_cancel_before_the_first_poll_still_records_the_start() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"", true);
    let stack = w.stack(live.clone(), &logs);
    let h = stack.launch(&running(), &spec()).await.unwrap();
    stack.cancel(&h).await.unwrap();
    assert_eq!(live.polls.load(Ordering::SeqCst), 0, "a cancel polled");
    let ledger = w.db.log_unit_ledger(&stream()).await.unwrap().unwrap();
    assert!(ledger.unit.started_at.is_some());
}

// ---------------------------------------------------------------------------
// I9: liveness
// ---------------------------------------------------------------------------

/// I9: a stream of an ended unit whose source cannot be read is closed
/// once the durable budget is spent, with `incomplete` (it started).
/// Kills: a budget that is not durable.
#[tokio::test]
async fn a_stream_of_an_ended_unit_is_terminal_within_the_budget() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    w.db.mark_log_unit_started(&stream(), Timestamp(1))
        .await
        .unwrap();
    w.end_attempt().await;
    let live = LiveLog::new(b"", false);
    // Running forever: the source is not Gone, and the open fails.
    live.set_state(Some(LogSourceState::Running { container_id: None }));
    let mut t = timing();
    t.final_budget_ms = 50;
    let tailer = LogTailer::new(
        Arc::new(GoneSource(live.clone())),
        logs.clone(),
        w.db.clone() as Arc<dyn Db>,
    )
    .with_owner("a")
    .with_timing(t);
    for _ in 0..200 {
        tailer.sweep().await;
        if w.state(&stream()).await == Some(LogStreamState::Closed) {
            break;
        }
        // `sweep` runs at most every 30 s: read through the pending pass.
        tailer.pending_pass().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(w.state(&stream()).await, Some(LogStreamState::Closed));
    assert_eq!(w.markers(&stream()).await, [LogRowKind::Incomplete]);
}

/// I9: a final read in a cancelled unit's grace period whose container is
/// silent and still running is not re-opened: one open. Kills: re-open on
/// `Running`.
#[tokio::test]
async fn a_silent_container_in_grace_is_not_reread() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"", true);
    let tailer = w.tailer(live.clone(), &logs, "a");
    tailer.ensure(&running());
    until("the open", || async { live.opens() == 1 }).await;
    for _ in 0..10 {
        tailer.end_pass(true);
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert_eq!(live.opens(), 1, "a running silent container is not re-read");
    live.stop();
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert!(w.markers(&stream()).await.is_empty());
}
