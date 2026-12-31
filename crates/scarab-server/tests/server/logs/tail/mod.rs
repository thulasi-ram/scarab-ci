//! Log storage and redaction (git-bug 2d78464, 511a769, 93b7733, 772c34f,
//! 85b29e0): the read state machine of [`LogTailer`], the value ledger the
//! executor stack writes before a unit is created, fenced appends, markers
//! as rows, and failure-cause redaction by handle.
//!
//! Hermetic: an in-memory store and object store, a fake executor shaped
//! like a followed Kubernetes log ([`LiveLog`]: every open reads the
//! container's log from its first byte, scripted source states, restarts,
//! `NotLedgerComplete` on open, a read that never returns), and the real
//! executor stack from [`build_executor_stack`]. Each test names the
//! mutation it kills.

mod findings;
mod reads;
mod redaction;
mod revocation;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState, Executor, LogChunks, LogFrom};
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Db, DeployContext, ExecError, ForgeTokenConfig, LogRowKind,
    LogSourceRef, LogSourceState, LogStreamId, LogStreamState, RunId, StepId, StepRun, StepSpec,
    StepStatus, Timestamp,
};
use scarab_forge::ForgePort;
use scarab_server::log_tail::TailTiming;
use scarab_server::{build_executor_stack, LogService, LogTailer, SecretInjectingExecutor};
use scarab_storage::ObjectStore;
use scarab_testkit::{FakeForge, FakeSecrets, InMemoryDb, InMemoryObjectStore};

const RUN: &str = "r1";

const STEP: &str = "build";

const ATTEMPT: &str = "a1";

fn run() -> RunId {
    RunId(RUN.into())
}

fn stream() -> LogStreamId {
    LogStreamId::new(&run(), &StepId(STEP.into()), &AttemptId(ATTEMPT.into()))
}

fn sidecar_stream() -> LogStreamId {
    LogStreamId::new(
        &run(),
        &StepId(format!("{STEP}::service-0")),
        &AttemptId(ATTEMPT.into()),
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn step_run(outcome: AttemptOutcome) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: run(),
        step: StepId(STEP.into()),
        status: if outcome == AttemptOutcome::Running {
            StepStatus::Running
        } else {
            StepStatus::Succeeded
        },
        attempts: vec![Attempt {
            id: AttemptId(ATTEMPT.into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

fn running() -> StepRun {
    step_run(AttemptOutcome::Running)
}

fn spec() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        command: vec![],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}

fn forge_spec() -> StepSpec {
    let mut s = spec();
    s.forge_token = Some(ForgeTokenConfig {
        access: scarab_pipeline::ForgeToken::Read,
        owner: "acme".into(),
        name: "web".into(),
        read_only: false,
        trusted_library: None,
        credential: None,
    });
    s
}

/// Short timings: the state machine's waits in tens of milliseconds.
fn timing() -> TailTiming {
    TailTiming {
        retry_backoff: Duration::from_millis(10),
        final_backoff: Duration::from_millis(10),
        final_backoff_max: Duration::from_millis(40),
        end_wait: Duration::from_millis(300),
        end_poll: Duration::from_millis(10),
        end_skew_ms: 2_000,
        idle: Duration::from_millis(200),
        final_budget_ms: 30 * 60 * 1000,
    }
}

// ---------------------------------------------------------------------------
// LiveLog: a followed Kubernetes log
// ---------------------------------------------------------------------------

/// How one open of the source behaves.
#[derive(Clone, Copy, Default)]
struct ReadScript {
    /// Bytes per chunk (0 = 4).
    chunk: usize,
    /// Fail with a connection error after this many chunks.
    fail_after: Option<usize>,
    /// End cleanly after this many chunks, while the container runs (a
    /// kubelet restart, a dropped apiserver-kubelet connection).
    clean_after: Option<usize>,
    /// Never return a chunk and never end.
    hang: bool,
    /// The open fails: the Pod is gone.
    not_found: bool,
    /// At the `clean_after` end, the status says the container finished
    /// this many ms from now (a glitch: the read ended long before it).
    glitch_finished_in_ms: Option<i64>,
}

/// The container a [`LiveLog`] models.
struct Container {
    log: Vec<u8>,
    running: bool,
    /// A scripted state that overrides the container's.
    state: Option<LogSourceState>,
    /// What `log_source_state` answers while the container runs.
    id: u32,
    finished_at: i64,
}

struct LiveLog {
    container: Arc<Mutex<Container>>,
    scripts: Mutex<VecDeque<ReadScript>>,
    /// The next answers of `log_source_state`, before the container's own.
    states: Mutex<VecDeque<LogSourceState>>,
    opens: AtomicUsize,
    /// The source answers `NotLedgerComplete` (a Pod without the label).
    unlabelled: AtomicBool,
    /// Sidecar sources answer `Restarting` when their container ended.
    restartable: AtomicBool,
    /// What the ledger held for this unit when the backend launched it.
    ledger_at_launch: Mutex<Option<Vec<Vec<u8>>>>,
    launch_fails: AtomicBool,
    logs_for_launch_check: Mutex<Option<Arc<LogService>>>,
    launched: Mutex<Vec<StepSpec>>,
    poll_state: Mutex<ExecState>,
    polls: AtomicUsize,
}

impl LiveLog {
    fn new(log: &[u8], running: bool) -> Arc<Self> {
        Arc::new(Self {
            container: Arc::new(Mutex::new(Container {
                log: log.to_vec(),
                running,
                id: 1,
                finished_at: if running { 0 } else { now_ms() },
                state: None,
            })),
            scripts: Mutex::new(VecDeque::new()),
            states: Mutex::new(VecDeque::new()),
            opens: AtomicUsize::new(0),
            unlabelled: AtomicBool::new(false),
            restartable: AtomicBool::new(false),
            ledger_at_launch: Mutex::new(None),
            launch_fails: AtomicBool::new(false),
            logs_for_launch_check: Mutex::new(None),
            launched: Mutex::new(Vec::new()),
            poll_state: Mutex::new(ExecState::Running),
            polls: AtomicUsize::new(0),
        })
    }
    fn script(&self, s: ReadScript) {
        self.scripts.lock().unwrap().push_back(s);
    }
    fn opens(&self) -> usize {
        self.opens.load(Ordering::SeqCst)
    }
    fn print(&self, more: &[u8]) {
        self.container.lock().unwrap().log.extend_from_slice(more);
    }
    /// The container exits now.
    fn stop(&self) {
        let mut c = self.container.lock().unwrap();
        c.running = false;
        c.finished_at = now_ms();
    }
    /// The container restarts with a new, empty log.
    fn restart(&self) {
        let mut c = self.container.lock().unwrap();
        c.log.clear();
        c.id += 1;
        c.running = true;
    }
    fn set_state(&self, s: Option<LogSourceState>) {
        self.container.lock().unwrap().state = s;
    }
    /// The kubelet rotated the log file: the log is replaced, same
    /// container.
    fn rotate(&self, log: &[u8]) {
        self.container.lock().unwrap().log = log.to_vec();
    }
    fn current_state(&self) -> LogSourceState {
        let c = self.container.lock().unwrap();
        if let Some(s) = c.state.clone() {
            return s;
        }
        if c.running {
            LogSourceState::Running {
                container_id: Some(format!("c{}", c.id)),
            }
        } else {
            LogSourceState::Ended {
                finished_at: Timestamp(c.finished_at),
                container_id: Some(format!("c{}", c.id)),
            }
        }
    }
    fn open(&self) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        if self.unlabelled.load(Ordering::SeqCst) {
            return Err(ExecError::NotLedgerComplete(
                "pod \"p\" has no label".into(),
            ));
        }
        self.opens.fetch_add(1, Ordering::SeqCst);
        let script = self.scripts.lock().unwrap().pop_front().unwrap_or_default();
        if script.not_found {
            return Err(ExecError::Other("pod p not found".into()));
        }
        let id = self.container.lock().unwrap().id;
        Ok(Some(Box::new(Follow {
            container: self.container.clone(),
            id,
            pos: 0,
            script,
            served: 0,
        })))
    }
}

struct Follow {
    container: Arc<Mutex<Container>>,
    /// The container this read follows: a restart ends it.
    id: u32,
    pos: usize,
    script: ReadScript,
    served: usize,
}

#[async_trait]
impl LogChunks for Follow {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ExecError> {
        if self.script.hang {
            std::future::pending::<()>().await;
        }
        loop {
            if self.script.fail_after == Some(self.served) {
                return Err(ExecError::Other("connection reset by peer".into()));
            }
            if self.script.clean_after == Some(self.served) {
                if let Some(ms) = self.script.glitch_finished_in_ms {
                    self.container.lock().unwrap().state = Some(LogSourceState::Ended {
                        finished_at: Timestamp(now_ms() + ms),
                        container_id: Some("c1".into()),
                    });
                }
                return Ok(None);
            }
            {
                let c = self.container.lock().unwrap();
                if c.id != self.id {
                    return Ok(None);
                }
                if self.pos < c.log.len() {
                    let n = if self.script.chunk == 0 {
                        4
                    } else {
                        self.script.chunk
                    };
                    let end = (self.pos + n).min(c.log.len());
                    let chunk = c.log[self.pos..end].to_vec();
                    self.pos = end;
                    self.served += 1;
                    return Ok(Some(chunk));
                }
                if !c.running {
                    return Ok(None);
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

#[async_trait]
impl Executor for LiveLog {
    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        if let Some(logs) = self.logs_for_launch_check.lock().unwrap().clone() {
            let unit = LogStreamId::new(&step.run, &step.step, &step.attempts[0].id);
            // What the ledger holds when the backend is called.
            let held = futures::executor::block_on(logs.reload_values(&unit))
                .map(|v| v.values().to_vec())
                .unwrap_or_default();
            *self.ledger_at_launch.lock().unwrap() = Some(held);
        }
        self.launched.lock().unwrap().push(spec.clone());
        if self.launch_fails.load(Ordering::SeqCst) {
            return Err(ExecError::Launch("the API server is unavailable".into()));
        }
        Ok(ExecHandle(format!("pod-{}", step.step.0)))
    }
    async fn poll(&self, _h: &ExecHandle) -> Result<ExecState, ExecError> {
        self.polls.fetch_add(1, Ordering::SeqCst);
        Ok(self.poll_state.lock().unwrap().clone())
    }
    async fn has_started(&self, _h: &ExecHandle) -> Result<bool, ExecError> {
        Ok(self.poll_state.lock().unwrap().process_ran())
    }
    async fn cancel(&self, _h: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }
    fn unit_handle(&self, step: &StepRun) -> Option<ExecHandle> {
        Some(ExecHandle(format!("pod-{}", step.step.0)))
    }
    async fn torn_down(&self, _h: &ExecHandle) -> Result<bool, ExecError> {
        Ok(true)
    }
    async fn results_delivery_failure(&self, _h: &ExecHandle) -> Result<Option<String>, ExecError> {
        Ok(None)
    }
    async fn workspace_provisioning(
        &self,
        _h: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        Ok(None)
    }
    async fn gate_refusal(&self, _g: &StepRun) -> Result<Option<String>, ExecError> {
        Ok(None)
    }

    async fn plugin_wait_refusal(&self, _g: &StepRun) -> Result<Option<String>, ExecError> {
        Ok(None)
    }
    async fn check_condition(
        &self,
        _gate: &scarab_engine::StepRun,
        _condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        Ok(Default::default())
    }
    async fn infra_condition(
        &self,
        _h: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        Ok(None)
    }
    async fn delete_unit_secrets(&self, _h: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn refresh_identity_tokens(
        &self,
        _step: &scarab_engine::StepRun,
        _spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        Ok(scarab_engine::IdentityRefresh::Gone)
    }
    async fn log_source_state(&self, src: &LogSourceRef) -> Result<LogSourceState, ExecError> {
        let scripted = self.states.lock().unwrap().pop_front();
        let s = scripted.unwrap_or_else(|| self.current_state());
        if self.restartable.load(Ordering::SeqCst) && matches!(src, LogSourceRef::Sidecar { .. }) {
            if let LogSourceState::Ended { .. } = s {
                return Ok(LogSourceState::Restarting);
            }
        }
        Ok(s)
    }
    async fn log_stream(
        &self,
        _step: &StepRun,
        _from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.open()
    }
    async fn sidecar_log_stream(
        &self,
        _step: &StepRun,
        _container: &str,
        _from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.open()
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

/// An object store that counts GETs and records every PUT's bytes per key.
#[derive(Default)]
struct CountingStore {
    inner: InMemoryObjectStore,
    gets: AtomicUsize,
    puts: Mutex<HashMap<String, Vec<Vec<u8>>>>,
}

#[async_trait]
impl ObjectStore for CountingStore {
    async fn put(&self, key: &str, body: Vec<u8>) -> Result<(), scarab_storage::StorageError> {
        self.puts
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default()
            .push(body.clone());
        self.inner.put(key, body).await
    }
    async fn get(&self, key: &str) -> Result<Vec<u8>, scarab_storage::StorageError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(key).await
    }
    async fn delete(&self, key: &str) -> Result<(), scarab_storage::StorageError> {
        self.inner.delete(key).await
    }
    async fn list_objects(
        &self,
        prefix: &str,
    ) -> Result<Vec<scarab_storage::StoredObject>, scarab_storage::StorageError> {
        self.inner.list_objects(prefix).await
    }
}

/// One replica: its log service (with `sealer`) over the shared store.
fn replica(
    db: &Arc<InMemoryDb>,
    store: Arc<dyn ObjectStore>,
    sealer: &Arc<dyn scarab_secrets::Sealer>,
) -> Arc<LogService> {
    Arc::new(LogService::new(store, db.clone() as Arc<dyn Db>).with_sealer(sealer.clone()))
}

fn sealer() -> Arc<dyn scarab_secrets::Sealer> {
    Arc::new(scarab_secrets_postgres::KeySealer::ephemeral())
}

struct World {
    db: Arc<InMemoryDb>,
    store: Arc<CountingStore>,
    sealer: Arc<dyn scarab_secrets::Sealer>,
    forge: Arc<FakeForge>,
}

impl World {
    async fn new() -> Self {
        let db = Arc::new(InMemoryDb::new());
        db.seed_run(&run(), scarab_engine::RunStatus::Running);
        db.create_step_run(&run(), &StepId(STEP.into()), None, &[], Timestamp(0))
            .await
            .unwrap();
        db.record_attempt(&run(), &StepId(STEP.into()), &running().attempts[0].clone())
            .await
            .unwrap();
        db.set_run_deploy_context(
            &run(),
            &DeployContext {
                org: "acme".into(),
                project: "web".into(),
                environment: "prod".into(),
                git_ref: "refs/heads/main".into(),
                locked_out: false,
                environment_id: None,
            },
        )
        .await
        .unwrap();
        Self {
            db,
            store: Arc::new(CountingStore::default()),
            sealer: sealer(),
            forge: Arc::new(FakeForge::new().with_minted_tokens()),
        }
    }

    fn logs(&self) -> Arc<LogService> {
        replica(&self.db, self.store.clone(), &self.sealer)
    }

    /// The production executor stack over `backend`, on replica `logs`.
    fn stack(&self, backend: Arc<LiveLog>, logs: &Arc<LogService>) -> Arc<dyn Executor> {
        let db = self.db.clone() as Arc<dyn Db>;
        let forge = self.forge.clone() as Arc<dyn ForgePort>;
        let secret_logs = logs.clone();
        build_executor_stack(
            backend,
            logs.clone(),
            Arc::new(scarab_testkit::FakeClock::new(now_ms())),
            move |ledger| {
                SecretInjectingExecutor::new(ledger, db, Arc::new(FakeSecrets::new()), secret_logs)
            },
            move |with_secrets, ledger_logs| {
                scarab_server::forge_token::ForgeCredentialExecutor::new(
                    with_secrets,
                    forge,
                    ledger_logs,
                )
            },
        )
    }

    /// Give the unit a ledger holding `values` (as a launch would).
    async fn ledger(&self, logs: &LogService, values: &[&[u8]]) {
        logs.record_launch_values(
            &stream(),
            Some("pod-build"),
            values
                .iter()
                .map(|v| scarab_engine::MountedValue {
                    kind: scarab_engine::MountedValueKind::Secret,
                    value: v.to_vec(),
                    repo: None,
                    minted: None,
                    identity: None,
                })
                .collect(),
            Timestamp(now_ms()),
        )
        .await
        .unwrap();
    }

    fn tailer(&self, exec: Arc<dyn Executor>, logs: &Arc<LogService>, owner: &str) -> LogTailer {
        LogTailer::new(exec, logs.clone(), self.db.clone() as Arc<dyn Db>)
            .with_owner(owner)
            .with_timing(timing())
    }

    async fn rows(&self, s: &LogStreamId) -> Vec<scarab_engine::LogChunkMeta> {
        self.db
            .log_chunks(&s.run, &s.step, &s.attempt)
            .await
            .unwrap()
    }

    async fn state(&self, s: &LogStreamId) -> Option<LogStreamState> {
        self.db.log_stream_row(s).await.unwrap().map(|r| r.state)
    }

    /// The stored output bytes of `s`.
    async fn stored(&self, logs: &LogService, s: &LogStreamId) -> Vec<u8> {
        logs.read_output(&s.run, &s.step, &s.attempt).await.unwrap()
    }

    async fn markers(&self, s: &LogStreamId) -> Vec<LogRowKind> {
        self.rows(s)
            .await
            .into_iter()
            .filter(|r| !r.is_output())
            .map(|r| r.kind)
            .collect()
    }

    /// End the attempt in the store.
    async fn end_attempt(&self) {
        self.db
            .set_attempt_outcome(
                &run(),
                &StepId(STEP.into()),
                &AttemptId(ATTEMPT.into()),
                AttemptOutcome::Succeeded,
            )
            .await
            .unwrap();
    }
}

/// Wait (bounded, real time) for `cond`.
async fn until<F, Fut>(what: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..1500 {
        if cond().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

/// Drive `tailer` like the driver: ensure while `running`, then end passes.
async fn drive_until<F, Fut>(tailer: &LogTailer, step: &StepRun, what: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..1500 {
        if step.attempts[0].outcome == AttemptOutcome::Running {
            tailer.ensure(step);
        }
        tailer.end_pass(true);
        if cond().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}
