//! Review findings (b2): purge, pending reads, read ends, failure causes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState, Executor, LogChunks, LogFrom};
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Db, ExecError, LogRowKind, LogSourceRef, LogSourceState,
    LogStreamId, LogStreamState, NotStoredReason, RunId, StepId, StepRun, StepSpec, Timestamp,
};
use scarab_forge::ForgePort;
use scarab_server::{build_executor_stack, LogTailer, SecretInjectingExecutor};
use scarab_testkit::FakeSecrets;

use crate::logs::tail::reads::GoneSource;
use crate::logs::tail::{
    drive_until, forge_spec, now_ms, replica, run, running, sidecar_stream, spec, step_run, stream,
    timing, until, LiveLog, ReadScript, World, ATTEMPT, STEP,
};

// ---------------------------------------------------------------------------
// Review findings (b2): purge, pending reads, read ends, failure causes
// ---------------------------------------------------------------------------

/// A step with one sidecar: the main container from `main`, the sidecar
/// container `service-0` from `side`. Until `main_ready` is set, opening the
/// main log fails as a Pod still initializing does.
struct TwoSources {
    main: Arc<LiveLog>,
    side: Arc<LiveLog>,
    main_ready: AtomicBool,
}

impl TwoSources {
    fn new(main: Arc<LiveLog>, side: Arc<LiveLog>, main_ready: bool) -> Arc<Self> {
        Arc::new(Self {
            main,
            side,
            main_ready: AtomicBool::new(main_ready),
        })
    }
}

#[async_trait]
impl Executor for TwoSources {
    async fn launch(&self, s: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        self.main.launch(s, spec).await
    }
    async fn poll(&self, h: &ExecHandle) -> Result<ExecState, ExecError> {
        self.main.poll(h).await
    }
    async fn cancel(&self, h: &ExecHandle) -> Result<(), ExecError> {
        self.main.cancel(h).await
    }
    fn unit_handle(&self, s: &StepRun) -> Option<ExecHandle> {
        self.main.unit_handle(s)
    }
    async fn torn_down(&self, h: &ExecHandle) -> Result<bool, ExecError> {
        self.main.torn_down(h).await
    }
    async fn results_delivery_failure(&self, h: &ExecHandle) -> Result<Option<String>, ExecError> {
        self.main.results_delivery_failure(h).await
    }
    async fn workspace_provisioning(
        &self,
        h: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        self.main.workspace_provisioning(h).await
    }
    async fn gate_refusal(&self, g: &StepRun) -> Result<Option<String>, ExecError> {
        self.main.gate_refusal(g).await
    }

    async fn plugin_wait_refusal(&self, g: &StepRun) -> Result<Option<String>, ExecError> {
        self.main.plugin_wait_refusal(g).await
    }
    async fn check_condition(
        &self,
        gate: &scarab_engine::StepRun,
        condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        self.main.check_condition(gate, condition).await
    }
    async fn infra_condition(
        &self,
        h: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        self.main.infra_condition(h).await
    }
    async fn delete_unit_secrets(&self, h: &ExecHandle) -> Result<(), ExecError> {
        self.main.delete_unit_secrets(h).await
    }

    async fn refresh_identity_tokens(
        &self,
        step: &scarab_engine::StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        self.main.refresh_identity_tokens(step, spec).await
    }
    async fn log_source_state(&self, s: &LogSourceRef) -> Result<LogSourceState, ExecError> {
        match s {
            LogSourceRef::Sidecar { .. } => self.side.log_source_state(s).await,
            _ => self.main.log_source_state(s).await,
        }
    }
    async fn log_stream(
        &self,
        _s: &StepRun,
        _f: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        if !self.main_ready.load(Ordering::SeqCst) {
            return Err(ExecError::Other(
                "container \"step\" in pod \"p\" is waiting to start: PodInitializing".into(),
            ));
        }
        self.main.open()
    }
    async fn sidecar_log_stream(
        &self,
        _s: &StepRun,
        _c: &str,
        _f: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.side.open()
    }
}

fn spec_with_sidecar() -> StepSpec {
    let mut s = spec();
    s.services = vec![scarab_pipeline::ServiceSpec {
        image: "postgres:16".into(),
        ..Default::default()
    }];
    s
}

fn tokens_launched(live: &LiveLog) -> Vec<String> {
    live.launched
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
        .collect()
}

/// RT-M2: a failure cause is redacted with the ledger as it is now, not a
/// cached set one generation old. B loads generation 1; A re-drives and
/// records generation 2 with a new token; B redacts a cause that quotes
/// it. Kills: redaction from the process cache.
#[tokio::test]
async fn a_failure_cause_quoting_a_token_minted_after_this_replica_cached_is_redacted() {
    let w = World::new().await;
    let (a, b) = (w.logs(), w.logs());
    let live = LiveLog::new(b"", true);
    w.stack(live.clone(), &a)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    assert_eq!(b.load_values(&stream()).await.unwrap().gen(), 1);
    w.stack(live.clone(), &a)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    let t2 = tokens_launched(&live)[1].clone();
    let cause = format!("clone failed: https://x-access-token:{t2}@github.com/acme/web.git");
    let redacted = b.redact_text_for_handle("pod-build", &cause).await;
    assert!(!redacted.contains(&t2), "{redacted}");
}

/// RT-M1: a short step with a sidecar. The sidecar's log completes while
/// the main container's log has stored nothing yet (its Pod was still
/// initializing at the first open); the unit is settled and revoked. The
/// ledger must not be purged until the main stream is terminal too, so the
/// main log is stored, not replaced by a `not_stored` marker. Kills: a
/// purge that counts only stream rows that exist.
#[tokio::test]
async fn a_short_step_with_a_sidecar_keeps_its_log() {
    let w = World::new().await;
    let logs = w.logs();
    let main = LiveLog::new(b"built\n", true);
    let side = LiveLog::new(b"db up\n", true);
    let exec = TwoSources::new(main.clone(), side.clone(), false);
    let stack = build_executor_stack(
        exec.clone(),
        logs.clone(),
        Arc::new(scarab_testkit::FakeClock::new(now_ms())),
        {
            let (db, l) = (w.db.clone() as Arc<dyn Db>, logs.clone());
            move |ledger| SecretInjectingExecutor::new(ledger, db, Arc::new(FakeSecrets::new()), l)
        },
        {
            let forge = w.forge.clone() as Arc<dyn ForgePort>;
            move |with_secrets, ledger_logs| {
                scarab_server::forge_token::ForgeCredentialExecutor::new(
                    with_secrets,
                    forge,
                    ledger_logs,
                )
            }
        },
    );
    stack
        .launch(&running(), &spec_with_sidecar())
        .await
        .unwrap();
    let tailer = w.tailer(exec.clone(), &logs, "a");
    tailer.ensure(&running());
    tailer.ensure_sidecar(&running(), 0);
    until("the sidecar's line", || async {
        w.stored(&logs, &sidecar_stream()).await == b"db up\n"
    })
    .await;
    assert!(w.db.log_stream_row(&stream()).await.unwrap().is_none());
    // The step exits: the attempt-end poll attempts the revocation, the
    // attempt ends and the unit settles.
    main.stop();
    *main.poll_state.lock().unwrap() = ExecState::Succeeded;
    stack.poll(&ExecHandle("pod-build".into())).await.unwrap();
    w.end_attempt().await;
    w.db.settle_log_units(Timestamp(now_ms())).await.unwrap();
    // The sidecar's container ends: its stream completes first.
    side.stop();
    until("the sidecar completes", || async {
        w.state(&sidecar_stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    // Now the main log can be read.
    exec.main_ready.store(true, Ordering::SeqCst);
    drive_until(
        &tailer,
        &step_run(AttemptOutcome::Succeeded),
        "the main stream is terminal",
        || async {
            w.state(&stream())
                .await
                .is_some_and(|s| s != LogStreamState::Open)
        },
    )
    .await;
    assert!(
        w.markers(&stream()).await.is_empty(),
        "{:?}",
        w.rows(&stream()).await
    );
    assert_eq!(w.state(&stream()).await, Some(LogStreamState::Complete));
    assert_eq!(w.stored(&logs, &stream()).await, b"built\n");
}

/// RT-m3 / REV-m2: a sidecar stream left open when every replica that read
/// it went away, with the main stream already complete, is read by the
/// pending-final-read query of a new process. Kills: a pending query that
/// looks at the main stream only.
#[tokio::test]
async fn a_sidecar_stream_left_open_across_a_restart_is_read() {
    let w = World::new().await;
    let logs = w.logs();
    let main = LiveLog::new(b"built\n", false);
    let side = LiveLog::new(b"db up\n", true);
    side.script(ReadScript {
        chunk: 64,
        fail_after: Some(1),
        ..Default::default()
    });
    let exec = TwoSources::new(main.clone(), side.clone(), true);
    let stack = build_executor_stack(
        exec.clone(),
        logs.clone(),
        Arc::new(scarab_testkit::FakeClock::new(now_ms())),
        {
            let (db, l) = (w.db.clone() as Arc<dyn Db>, logs.clone());
            move |ledger| SecretInjectingExecutor::new(ledger, db, Arc::new(FakeSecrets::new()), l)
        },
        {
            let forge = w.forge.clone() as Arc<dyn ForgePort>;
            move |with_secrets, ledger_logs| {
                scarab_server::forge_token::ForgeCredentialExecutor::new(
                    with_secrets,
                    forge,
                    ledger_logs,
                )
            }
        },
    );
    stack
        .launch(&running(), &spec_with_sidecar())
        .await
        .unwrap();
    // The old process: the main log completes, the sidecar's read breaks
    // after its first line; then the process is gone.
    let old = w.tailer(exec.clone(), &logs, "old");
    old.ensure(&running());
    old.ensure_sidecar(&running(), 0);
    until("the old process's reads", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
            && w.stored(&logs, &sidecar_stream()).await == b"db up\n"
    })
    .await;
    side.print(b"db down\n");
    side.stop();
    w.end_attempt().await;
    w.db.settle_log_units(Timestamp(now_ms())).await.unwrap();
    // A new process reads what the pending query names.
    let fresh = w.tailer(exec.clone(), &logs, "fresh");
    until("the sidecar stream completes", || async {
        fresh.pending_pass().await;
        w.state(&sidecar_stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(
        w.stored(&logs, &sidecar_stream()).await,
        b"db up\ndb down\n"
    );
}

/// REV-m1: a unit cancelled while Pending (it never started) whose first
/// final read failed (the Pod was terminating) and then found the Pod gone
/// gets no marker: the stream row the budget created has no rows. Kills:
/// "has rows" read as "has a stream row".
#[tokio::test]
async fn a_step_cancelled_while_pending_gets_no_marker_after_a_failed_final_read() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    w.end_attempt().await;
    w.db.settle_log_units(Timestamp(now_ms())).await.unwrap();
    let live = LiveLog::new(b"", false);
    live.set_state(Some(LogSourceState::Running { container_id: None }));
    let tailer = w.tailer(Arc::new(GoneSource(live.clone())), &logs, "a");
    until("the final-read budget started", || async {
        tailer.pending_pass().await;
        w.db.log_stream_row(&stream())
            .await
            .unwrap()
            .is_some_and(|r| r.final_since.is_some())
    })
    .await;
    live.set_state(Some(LogSourceState::Gone));
    until("closed", || async {
        tailer.pending_pass().await;
        w.state(&stream()).await == Some(LogStreamState::Closed)
    })
    .await;
    assert!(
        w.rows(&stream()).await.is_empty(),
        "{:?}",
        w.rows(&stream()).await
    );
}

/// REV-m6 (path row 20): a unit an earlier version launched (no ledger
/// row) that started, whose Pod is gone when its final read runs, gets
/// `not_stored` (`no_ledger`), not `incomplete` and not nothing. Kills: the
/// gone branch taken before the no-ledger close.
#[tokio::test]
async fn a_0_6_unit_whose_pod_is_gone_gets_not_stored_not_incomplete() {
    let w = World::new().await;
    let logs = w.logs();
    w.db.mark_attempt_execution_started(
        &run(),
        &StepId(STEP.into()),
        &AttemptId(ATTEMPT.into()),
        Timestamp(5),
    )
    .await
    .unwrap();
    let live = LiveLog::new(b"", false);
    live.set_state(Some(LogSourceState::Gone));
    let tailer = w.tailer(Arc::new(GoneSource(live.clone())), &logs, "a");
    tailer.ensure(&running());
    w.end_attempt().await;
    drive_until(
        &tailer,
        &step_run(AttemptOutcome::Succeeded),
        "closed",
        || async { w.state(&stream()).await == Some(LogStreamState::Closed) },
    )
    .await;
    let rows = w.rows(&stream()).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].kind, LogRowKind::NotStored);
    assert_eq!(rows[0].reason, Some(NotStoredReason::NoLedger));
}

/// REV-m4: a sidecar in a crash loop (its container ended and waits to
/// start again) is not opened again on every driver tick: the read backs
/// off. Kills: `Again` (no wait) on a container waiting to restart.
#[tokio::test]
async fn a_crash_looping_sidecar_is_not_reopened_every_tick() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"crashed\n", false);
    live.restartable.store(true, Ordering::SeqCst);
    let mut t = timing();
    t.retry_backoff = Duration::from_millis(50);
    t.final_backoff = Duration::from_millis(50);
    t.final_backoff_max = Duration::from_millis(400);
    let tailer = LogTailer::new(live.clone(), logs.clone(), w.db.clone() as Arc<dyn Db>)
        .with_owner("a")
        .with_timing(t);
    for _ in 0..20 {
        tailer.ensure_sidecar(&running(), 0);
        tailer.end_pass(true);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(live.opens() <= 5, "{} opens in 20 ticks", live.opens());
    assert_eq!(
        w.stored(&logs, &sidecar_stream()).await,
        b"crashed\n",
        "the ended container's log is stored once"
    );
}

/// RT-m8: a gate attempt (no container, no ledger) that ended gets no log
/// marker from the pending-final-read query.
#[tokio::test]
async fn a_gate_attempt_gets_no_log_marker() {
    let w = World::new().await;
    let logs = w.logs();
    let gate = StepId("approve".into());
    w.db.create_step_run(&run(), &gate, None, &[], Timestamp(0))
        .await
        .unwrap();
    w.db.record_attempt(
        &run(),
        &gate,
        &Attempt {
            id: AttemptId(ATTEMPT.into()),
            started_at: Timestamp(now_ms()),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        },
    )
    .await
    .unwrap();
    w.db.set_attempt_outcome(
        &run(),
        &gate,
        &AttemptId(ATTEMPT.into()),
        AttemptOutcome::Succeeded,
    )
    .await
    .unwrap();
    let live = LiveLog::new(b"", false);
    let tailer = w.tailer(live.clone(), &logs, "a");
    let gate_stream = LogStreamId::new(&run(), &gate, &AttemptId(ATTEMPT.into()));
    for _ in 0..20 {
        tailer.pending_pass().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(w.rows(&gate_stream).await.is_empty());
    assert_eq!(live.opens(), 0);
}

/// REV-M1: a forge that never answers a revocation does not hold the
/// scheduler's tick: the ledger sweep is not part of it. Kills: the sweep
/// awaited inside `tick_cycle`.
#[tokio::test]
async fn a_forge_that_hangs_on_revoke_does_not_hold_the_tick() {
    let w = World::new().await;
    let logs = w.logs();
    let live = LiveLog::new(b"", false);
    w.stack(live.clone(), &logs)
        .launch(&running(), &forge_spec())
        .await
        .unwrap();
    // The attempt ended over an hour ago: its ledger is due a purge, and
    // its minted token was never revoked.
    w.end_attempt().await;
    w.db.settle_log_units(Timestamp(0)).await.unwrap();
    w.forge.hang_revocations(true);
    // Built as the driver builds it: the tailer has no forge.
    let tailer = w.tailer(live.clone(), &logs, "a");
    let db = w.db.clone() as Arc<dyn Db>;
    let clock: Arc<dyn scarab_engine::Clock> = Arc::new(scarab_testkit::FakeClock::new(now_ms()));
    let exec: Arc<dyn Executor> = live.clone();
    let (supervision, health) = (
        scarab_engine::Supervision::new(),
        scarab_engine::TickHealth::new(),
    );
    let identities: Arc<dyn scarab_identity::IdentityStore> =
        Arc::new(scarab_testkit::InMemoryIdentities::new());
    let tick = scarab_server::converged::tick_once(
        &db,
        &clock,
        &exec,
        None,
        None,
        &identities,
        Some(&tailer),
        None,
        "owner",
        30_000,
        3_600_000,
        None,
        "http://scarab.test",
        &supervision,
        &health,
    );
    let _ = tokio::time::timeout(Duration::from_secs(5), tick)
        .await
        .expect("the tick returned while the forge hangs");
}

/// A forge token `token` of acme/web, minted, as a launch records it.
fn minted(token: &str) -> scarab_engine::MountedValue {
    scarab_engine::MountedValue {
        kind: scarab_engine::MountedValueKind::ForgeToken,
        value: token.as_bytes().to_vec(),
        repo: Some(scarab_engine::MountedRepo {
            owner: "acme".into(),
            name: "web".into(),
        }),
        minted: Some(true),
        identity: None,
    }
}

/// REV-M1: 101 units whose revocations fail sit ahead of one that can be
/// revoked. One pass reaches it and purges it; each failing unit is tried
/// once and not again before its backoff. Kills: a pass limited to one
/// page of an unordered query; failing units retried every pass.
#[tokio::test]
async fn a_failed_revoke_backs_off_and_does_not_starve_later_units() {
    let w = World::new().await;
    let logs = w.logs();
    let t0 = 10 * 3_600_000;
    let unit = |step: &str| {
        LogStreamId::new(
            &RunId("r2".into()),
            &StepId(step.into()),
            &AttemptId("a1".into()),
        )
    };
    for i in 0..101 {
        let token = format!("bad-{i}");
        w.forge.fail_revocation_of(token.clone());
        logs.record_launch_values(
            &unit(&format!("s{i:03}")),
            None,
            vec![minted(&token)],
            Timestamp(t0),
        )
        .await
        .unwrap();
    }
    logs.record_launch_values(&unit("zzz"), None, vec![minted("good")], Timestamp(t0))
        .await
        .unwrap();
    w.db.settle_log_units(Timestamp(t0)).await.unwrap();
    let now = Timestamp(t0 + 2 * 3_600_000);
    let pass =
        scarab_server::retention::ledger_sweep::sweep_ledgers(&logs, w.forge.as_ref(), now).await;
    assert_eq!(pass.purged, 1, "{pass:?}");
    assert_eq!(pass.failed, 101, "{pass:?}");
    assert_eq!(w.forge.revoked(), vec!["good".to_string()]);
    assert!(
        w.db.log_unit_ledger(&unit("zzz"))
            .await
            .unwrap()
            .unwrap()
            .unit
            .purged
    );
    assert_eq!(w.forge.revoke_tries().len(), 102, "each unit tried once");
    // Inside their backoff: no unit is tried again.
    let pass = scarab_server::retention::ledger_sweep::sweep_ledgers(
        &logs,
        w.forge.as_ref(),
        Timestamp(now.0 + 1_000),
    )
    .await;
    assert_eq!(pass, Default::default());
    assert_eq!(w.forge.revoke_tries().len(), 102);
}

/// REV-M1: a revocation the forge never answers is cut off at the
/// per-unit timeout; the pass ends and the unit backs off. Kills: a revoke
/// awaited without a bound.
#[tokio::test(start_paused = true)]
async fn a_revocation_that_never_answers_is_cut_off_and_backs_off() {
    let w = World::new().await;
    let logs = w.logs();
    let u = LogStreamId::new(
        &RunId("r2".into()),
        &StepId("s".into()),
        &AttemptId("a1".into()),
    );
    logs.record_launch_values(&u, None, vec![minted("t")], Timestamp(0))
        .await
        .unwrap();
    w.db.settle_log_units(Timestamp(0)).await.unwrap();
    w.forge.hang_revocations(true);
    let now = Timestamp(2 * 3_600_000);
    let started = tokio::time::Instant::now();
    let pass =
        scarab_server::retention::ledger_sweep::sweep_ledgers(&logs, w.forge.as_ref(), now).await;
    assert_eq!(pass.failed, 1);
    let took = started.elapsed();
    let limit = scarab_server::retention::ledger_sweep::LEDGER_REVOKE_TIMEOUT;
    assert!(
        took >= limit && took < limit + Duration::from_secs(1),
        "{took:?}"
    );
    let row = w.db.log_unit_ledger(&u).await.unwrap().unwrap().unit;
    assert!(!row.purged);
    assert_eq!(
        row.revoke_retry_at,
        Some(now.0 + scarab_engine::LEDGER_REVOKE_BACKOFF_MS)
    );
}

/// REV-m7: the tailer's per-stream state falls back to nothing once the
/// units it read have ended and been read to their end, and the ledger
/// layer forgets a handle once its unit ends (a unit an earlier version
/// launched, with no unit row, is remembered while it runs so it is asked
/// for once). Kills: sets that only grow.
#[tokio::test]
async fn the_tailer_forgets_streams_of_runs_that_ended() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"hi\n", true);
    let tailer = w.tailer(live.clone(), &logs, "a");
    drive_until(&tailer, &running(), "the first line", || async {
        w.stored(&logs, &stream()).await == b"hi\n"
    })
    .await;
    assert!(tailer.tracked_streams() > 0);
    live.stop();
    w.end_attempt().await;
    drive_until(
        &tailer,
        &step_run(AttemptOutcome::Succeeded),
        "complete",
        || async { w.state(&stream()).await == Some(LogStreamState::Complete) },
    )
    .await;
    until("the tailer's state is empty", || async {
        tailer.end_pass(true);
        tailer.tracked_streams() == 0
    })
    .await;

    let ledger = scarab_server::RedactionLedgerExecutor::new(
        live.clone(),
        logs.clone(),
        Arc::new(scarab_testkit::FakeClock::new(now_ms())),
    );
    let h = ledger.launch(&running(), &spec()).await.unwrap();
    let old = ExecHandle("pod-from-0-6".into());
    *live.poll_state.lock().unwrap() = ExecState::Running;
    ledger.poll(&h).await.unwrap();
    ledger.poll(&old).await.unwrap();
    ledger.poll(&old).await.unwrap();
    assert_eq!(ledger.remembered_handles(), 2);
    *live.poll_state.lock().unwrap() = ExecState::Succeeded;
    ledger.poll(&h).await.unwrap();
    ledger.cancel(&old).await.unwrap();
    assert_eq!(ledger.remembered_handles(), 0);
}

/// REV-m12: a ledger generation sealed under a key that is no longer the
/// active one counts toward the rotation metric (it cannot be rewrapped),
/// one under the active key does not, and a purged unit's do not. Kills:
/// a boot sweep that counts `secrets` rows only.
#[tokio::test]
async fn ledger_rows_under_an_old_key_keep_the_rotation_metric_above_zero() {
    use scarab_secrets_postgres::{KeySealer, MasterKeySet};
    let w = World::new().await;
    let (old, new) = ([1u8; 32], [2u8; 32]);
    let before = KeySealer::new(MasterKeySet::single(old));
    let after = KeySealer::new(MasterKeySet::new(vec![new, old]).unwrap());
    let logs_before = replica(
        &w.db,
        w.store.clone(),
        &(Arc::new(before) as Arc<dyn scarab_secrets::Sealer>),
    );
    let logs_after = replica(
        &w.db,
        w.store.clone(),
        &(Arc::new(after.clone()) as Arc<dyn scarab_secrets::Sealer>),
    );
    let secret = |v: &[u8]| scarab_engine::MountedValue {
        kind: scarab_engine::MountedValueKind::Secret,
        value: v.to_vec(),
        repo: None,
        minted: None,
        identity: None,
    };
    let (u1, u2) = (
        LogStreamId::new(&run(), &StepId("one".into()), &AttemptId("a1".into())),
        LogStreamId::new(&run(), &StepId("two".into()), &AttemptId("a1".into())),
    );
    logs_before
        .record_launch_values(&u1, None, vec![secret(b"s1")], Timestamp(0))
        .await
        .unwrap();
    logs_after
        .record_launch_values(&u2, None, vec![secret(b"s2")], Timestamp(0))
        .await
        .unwrap();
    // Every replica opens both: the old key is still in the set.
    assert!(logs_after.reload_values(&u1).await.is_ok());
    let count = || scarab_server::logs::ledger_rows_under_nonactive_key(w.db.as_ref(), &after);
    assert_eq!(
        count().await.unwrap(),
        1,
        "the generation under the old key"
    );
    assert!(w.db.purge_log_unit(&u1, 1).await.unwrap());
    assert_eq!(count().await.unwrap(), 0);
}

/// RT-M3: a stream one replica completed is read by a peer with its own
/// lease (the first one's lease ended), whose source is gone: the peer
/// stores nothing, no `incomplete` either, and the stream stays complete.
/// Kills: a read that closes a stream without checking that it is
/// terminal; a store that takes a marker on a terminal stream.
#[tokio::test]
async fn a_complete_stream_gets_no_marker_from_a_peer() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    let live = LiveLog::new(b"done\n", false);
    let a = w.tailer(live.clone(), &logs, "a");
    a.ensure(&running());
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    let rows = w.rows(&stream()).await;
    let resource = scarab_engine::LogLease::Tail.resource(&stream());
    // A's read is over; let its lease go so the peer can claim it.
    until("a gave up its lease", || async {
        a.tracked_streams() > 0 && w.db.release_lease(&resource, "a").await.is_ok()
    })
    .await;
    w.end_attempt().await;
    live.set_state(Some(LogSourceState::Gone));
    let peer_logs = w.logs();
    let b = w.tailer(Arc::new(GoneSource(live.clone())), &peer_logs, "b");
    // The peer reads the stream (its read claims the lease, then holds it
    // for its done margin); the probe runs once the peer's read is over.
    until("the peer read the stream", || async {
        b.ensure(&running());
        b.end_pass(true);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let probe = w.db.lease(&resource, "probe", 1).await.unwrap();
        probe.owner == "b"
    })
    .await;
    for _ in 0..20 {
        b.end_pass(true);
        b.pending_pass().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(w.rows(&stream()).await, rows, "the peer appended a row");
    assert_eq!(w.state(&stream()).await, Some(LogStreamState::Complete));
}

/// RT-M3: a final read of an ended unit (no live read ran here) whose
/// first open never returns a byte or an end is aborted by the idle rule
/// once the state says `Ended`, and re-opened; the second read completes
/// the stream. Virtual time. Kills: a final read with no idle rule.
#[tokio::test(start_paused = true)]
async fn a_hung_final_read_is_reopened() {
    let w = World::new().await;
    let logs = w.logs();
    w.ledger(&logs, &[]).await;
    w.end_attempt().await;
    let live = LiveLog::new(b"all\n", false);
    live.script(ReadScript {
        hang: true,
        ..Default::default()
    });
    let tailer = w.tailer(live.clone(), &logs, "a");
    // Settle the unit and run the pending-final-read query.
    tailer.sweep().await;
    until("complete", || async {
        w.state(&stream()).await == Some(LogStreamState::Complete)
    })
    .await;
    assert_eq!(live.opens(), 2, "the hung read was re-opened once");
    assert_eq!(w.stored(&logs, &stream()).await, b"all\n");
}
