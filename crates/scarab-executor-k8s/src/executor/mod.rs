//! [`K8sExecutor`]: the Kubernetes client wiring and the engine's `Executor`
//! port over it.

pub(crate) mod attach;
pub(crate) mod attempt_watch;
pub(crate) mod debug;
pub(crate) mod exec;
pub(crate) mod launch;
pub(crate) mod logs;
pub(crate) mod managed;
pub(crate) mod port;
pub(crate) mod sandbox_check;
pub(crate) mod workspace;

use crate::placement::{PlacementConfig, UpstreamNodes};
use crate::pod::credential_server::DEFAULT_CREDENTIAL_SERVER_IMAGE;
use crate::pod::workspace::DEFAULT_STEP_TIMEOUT_SECS;
use crate::pod::{ResultsEgress, WorkspaceFetch};
use crate::status::DEFAULT_UNSCHEDULABLE_GRACE_SECS;
use k8s_openapi::api::core::v1::Pod;
use kube::api::Api;
use scarab_engine::ExecError;
use scarab_storage::Cas;
use std::sync::Arc;

/// Default graceful-cancel window: SIGTERM, then SIGKILL after this many seconds.
const CANCEL_GRACE_SECS: i64 = 30;

/// How many ended Steps a server saves at once. A save runs inside `poll` and
/// can take as long as the storage is slow, so this stays below the number of
/// launches the server drives at once: launching and polling the other Steps
/// always has room. A Step without a turn answers `Settling` and is polled
/// again.
const MAX_SAVES: usize = 8;

/// A Kubernetes-backed executor. Holds an optional client so the composition
/// root can construct it without contacting an API server.
pub struct K8sExecutor {
    /// For request/response calls. From [`connect`](Self::connect) it has a
    /// read timeout ([`KUBE_READ_TIMEOUT`]), so a call the API server never
    /// answers fails instead of holding the scheduler driver (git-bug
    /// afa9f07).
    client: Option<kube::Client>,
    /// For exec/attach sessions, which can stay quiet for minutes: the same
    /// connection settings with no read timeout.
    stream_client: Option<kube::Client>,
    /// For followed log reads: the same connection settings with a read
    /// timeout of [`LOG_FOLLOW_READ_TIMEOUT`] from
    /// [`connect`](Self::connect), so a follow whose connection went
    /// half-open errors instead of waiting for ever.
    log_client: Option<kube::Client>,
    namespace: String,
    results_egress: Option<ResultsEgress>,
    /// The image of the credential server a Step Pod runs when the Step
    /// reads a cloud identity through it (ADR-0090).
    credential_server_image: String,
    /// Global default step deadline in seconds (ADR-0047), applied when a step
    /// declares no `timeout:`. Default 1h.
    default_step_timeout_secs: u32,
    /// How long a step Pod the scheduler calls Unschedulable stays
    /// `Pending` before it fails (git-bug 1166c30): stamped on each Pod as
    /// [`ANNOTATION_UNSCHEDULABLE_GRACE`] and read by the verdict.
    unschedulable_grace_secs: u32,
    /// Whether a `rootless-buildkit` Step's Pod lets BuildKit use its process
    /// sandbox (git-bug dfa1b5f): `hostUsers: false`, `procMount: Unmasked`
    /// on the step container, and `/etc/subuid` inside the Pod's ids. Default
    /// on; the operator turns it off for a cluster without user namespaces
    /// for Pods. See [`crate::pod::process_sandbox::with_buildkit_process_sandbox`].
    buildkit_process_sandbox: bool,
    /// The workspace CAS (ADR-0029/0045). When wired, every step Pod gets the
    /// `/workspace` machinery: an init container that **fetches** the merged
    /// `needs` snapshots straight from the workspace service (ADR-0061 s3-feed),
    /// and an egress sidecar the control plane snapshots back into the CAS after
    /// the step exits. `None` = no workspace flow (tests / object-store-less dev).
    workspace_cas: Option<Arc<dyn Cas>>,
    /// The workspace service a Step Pod fetches its inputs from (ADR-0061
    /// s3-feed). Required for any Step with `needs:` once the workspace flow is
    /// on — there is no control-plane feed path any more.
    workspace_fetch: Option<WorkspaceFetch>,
    /// The Depot drain handle: the same workspace service `workspace_cas`
    /// uses as its warm tier, held concretely because the drain-record read
    /// (`drain_record`) is a client capability, not a `Cas` port method.
    /// When wired, `drive_workspace` reads the in-Pod drain's record through
    /// this client — a success record already means the drain's packs are
    /// durable (ADR-0067 part 4) — before annotating the Pod and releasing
    /// the sidecar. `None` = no Depot (object-store-only dev): the drain
    /// ingests straight into `workspace_cas`, which IS the cold store then —
    /// durability is direct.
    workspace_depot: Option<Arc<scarab_workspace_client::WorkspaceClient>>,
    /// The artifact blob store (ADR-0052). When wired (and the workspace
    /// flow is on), every step Pod gets a `/scarab/artifacts` emptyDir that
    /// is harvested post-step: matching files upload as object blobs and the
    /// metadata rides a Pod annotation the orchestrator persists.
    artifact_store: Option<Arc<dyn scarab_storage::ObjectStore>>,
    /// Operator placement config (ADR-0055): baseline + PlacementProfile registry.
    placement: PlacementConfig,
    /// In-process FALLBACK anchors for the drain escalation clock (ticket
    /// 66c93be): Pod name — a pure function of the `{run, step, attempt}`
    /// fence, see [`pod_name`] — → first observed drain-failure epoch ms.
    /// Consulted ONLY when the durable
    /// [`ANNOTATION_WS_DRAIN_FIRST_FAILURE`] anchor can neither be read nor
    /// written (revoked patch RBAC, broken admission webhook): without it the
    /// annotation write fails on EVERY poll, `drain_failure_verdict` sees no
    /// anchor, and the verdict stays `Transient` forever — the Depot outage
    /// presents as a step-budget timeout, the exact disguise 4cf03d7 forbids.
    ///
    /// Accepted tradeoff: this map is in-memory, so a control-plane restart
    /// resets the fallback clock. That can only DELAY escalation, never
    /// fabricate it — strictly better than never escalating. Entries are
    /// dropped when a drain succeeds or the Attempt escalates, and
    /// [`select_drain_anchor`] prunes strays older than 2× the escalation
    /// window on every invocation, so the map cannot grow unbounded.
    ///
    /// The residual hole, stated honestly (ticket 66c93be): a restart
    /// MID-outage restarts this clock, so escalation via the fallback can
    /// take up to ~2× the window instead of 1× — a bounded delay. But a
    /// CRASHLOOPING control plane (each life shorter than the window) with
    /// permanently broken patch RBAC re-seeds the clock every life and NEVER
    /// escalates: for that intersection the disguise 4cf03d7 forbids is still
    /// possible. The fallback narrows the hole to exactly that intersection;
    /// it does not close it. Closing it needs a durable anchor that survives
    /// both failures at once, which is what the annotation already is —
    /// everywhere except under the RBAC outage itself.
    ws_drain_fallback_anchors: std::sync::Mutex<std::collections::HashMap<String, i64>>,
    /// One turn for each ended Step whose workspace and artifacts are being
    /// saved ([`MAX_SAVES`]).
    saves: tokio::sync::Semaphore,
    /// Held while an archive of artifacts larger than
    /// [`exec::SMALL_CAPTURE_BYTES`] is in this process's memory, so there is
    /// one at a time.
    large_capture: tokio::sync::Mutex<()>,
    /// The nodes steps' upstreams ran on (GH 287), read once per upstream.
    upstream_nodes: UpstreamNodes,
}

impl K8sExecutor {
    pub fn new(namespace: impl Into<String>) -> Self {
        Self {
            client: None,
            stream_client: None,
            log_client: None,
            namespace: namespace.into(),
            results_egress: None,
            credential_server_image: DEFAULT_CREDENTIAL_SERVER_IMAGE.to_string(),
            default_step_timeout_secs: DEFAULT_STEP_TIMEOUT_SECS,
            unschedulable_grace_secs: DEFAULT_UNSCHEDULABLE_GRACE_SECS,
            buildkit_process_sandbox: true,
            workspace_cas: None,
            workspace_fetch: None,
            workspace_depot: None,
            artifact_store: None,
            placement: PlacementConfig::default(),
            ws_drain_fallback_anchors: std::sync::Mutex::new(std::collections::HashMap::new()),
            saves: tokio::sync::Semaphore::new(MAX_SAVES),
            large_capture: tokio::sync::Mutex::new(()),
            upstream_nodes: UpstreamNodes::default(),
        }
    }

    pub fn with_client(namespace: impl Into<String>, client: kube::Client) -> Self {
        Self {
            stream_client: Some(client.clone()),
            log_client: Some(client.clone()),
            client: Some(client),
            namespace: namespace.into(),
            results_egress: None,
            credential_server_image: DEFAULT_CREDENTIAL_SERVER_IMAGE.to_string(),
            default_step_timeout_secs: DEFAULT_STEP_TIMEOUT_SECS,
            unschedulable_grace_secs: DEFAULT_UNSCHEDULABLE_GRACE_SECS,
            buildkit_process_sandbox: true,
            workspace_cas: None,
            workspace_fetch: None,
            workspace_depot: None,
            artifact_store: None,
            placement: PlacementConfig::default(),
            ws_drain_fallback_anchors: std::sync::Mutex::new(std::collections::HashMap::new()),
            saves: tokio::sync::Semaphore::new(MAX_SAVES),
            large_capture: tokio::sync::Mutex::new(()),
            upstream_nodes: UpstreamNodes::default(),
        }
    }

    /// Set the operator placement config (ADR-0055): the baseline stamped on every
    /// step Pod and the named PlacementProfile registry steps select from.
    pub fn with_placement(mut self, placement: PlacementConfig) -> Self {
        self.placement = placement;
        self
    }

    /// Enable artifact collection (ADR-0052): harvest `/scarab/artifacts`
    /// post-step into `store` (requires the workspace flow — the harvest runs
    /// in its egress leg).
    pub fn with_artifact_store(mut self, store: Arc<dyn scarab_storage::ObjectStore>) -> Self {
        self.artifact_store = Some(store);
        self
    }

    /// Enable the workspace CAS flow (ADR-0029/0045): give each step Pod a
    /// `/workspace` its `needs` snapshots are fetched into, and snapshot it back
    /// after the step exits.
    ///
    /// This wires the **drain** half. A Step with `needs:` additionally requires
    /// [`with_workspace_service`](Self::with_workspace_service) — the feed half
    /// now happens inside the Pod (ADR-0061 s3-feed), not on the control plane.
    pub fn with_workspace_cas(mut self, cas: Arc<dyn Cas>) -> Self {
        self.workspace_cas = Some(cas);
        self
    }

    /// Point Step Pods at the workspace service for their inputs (ADR-0061
    /// s3-feed): the `scarab-workspace-init` container becomes the Scarab-owned
    /// fetcher, and no workspace bytes cross the Kubernetes API server.
    pub fn with_workspace_service(mut self, fetch: WorkspaceFetch) -> Self {
        self.workspace_fetch = Some(fetch);
        self
    }

    /// Wire the Depot drain handle: the in-Pod drain then ingests WARM-first
    /// against `depot`'s service (one walk, `/have` durable-dedup, packs at
    /// the drain — ADR-0067 part 4) and this side reads the drain record back
    /// through it before annotating the Pod and releasing the sidecar.
    /// Without this the drain writes `workspace_cas` directly, which is only
    /// correct when that handle IS the durable store (no workspace service
    /// configured).
    pub fn with_workspace_depot(
        mut self,
        depot: Arc<scarab_workspace_client::WorkspaceClient>,
    ) -> Self {
        self.workspace_depot = Some(depot);
        self
    }

    /// Enable result capture via the per-Pod egress sidecar (ADR-0042).
    pub fn with_results_egress(mut self, egress: ResultsEgress) -> Self {
        self.results_egress = Some(egress);
        self
    }

    /// The credential server image (ADR-0090), instead of
    /// [`DEFAULT_CREDENTIAL_SERVER_IMAGE`].
    pub fn with_credential_server_image(mut self, image: impl Into<String>) -> Self {
        self.credential_server_image = image.into();
        self
    }

    /// Override the global default step deadline (ADR-0047).
    pub fn with_default_step_timeout_secs(mut self, secs: u32) -> Self {
        self.default_step_timeout_secs = secs;
        self
    }

    /// How long a step Pod may stay Unschedulable before it fails
    /// (git-bug 1166c30). A cluster autoscaler (Karpenter, Cluster
    /// Autoscaler) marks every Pod that needs a new node Unschedulable until
    /// the node joins; `0` fails such a Pod at once.
    pub fn with_unschedulable_grace_secs(mut self, secs: u32) -> Self {
        self.unschedulable_grace_secs = secs;
        self
    }

    /// Whether a `rootless-buildkit` Step's Pod lets BuildKit use its process
    /// sandbox (git-bug dfa1b5f). `true`, the default, needs user namespaces
    /// for Pods; `false` keeps the Pod of 0.11.1 and earlier. On a cluster
    /// without them a build Step with `true` fails at once, without a retry,
    /// with a message naming the setting that turns it off, when Scarab
    /// recognises why: the API server would store its Pod without
    /// `hostUsers: false` and the launch refuses it before or after the
    /// create (`crate::pod::process_sandbox::process_sandbox_refusal`), the
    /// API server refuses the Pod (`crate::pod::process_sandbox::api_refusal`),
    /// or the node's Events say it cannot create it
    /// (`crate::status::user_namespace_sandbox_failure`). Otherwise (a node
    /// error it does not recognise, or no grant to read Events) the Pod waits
    /// out the start deadline and the step fails as never started, which is
    /// retried as an infrastructure failure. With `true` build Pods are made
    /// for the sandbox ([`scarab_engine::Executor::buildkit_process_sandbox`]); a build whose
    /// library does not confirm it is named on its Run.
    pub fn with_buildkit_process_sandbox(mut self, on: bool) -> Self {
        self.buildkit_process_sandbox = on;
        self
    }

    /// Connect a client from the ambient kube config (respects `KUBECONFIG`) —
    /// the dev harness points that at its kind cluster, never a prod context.
    pub async fn connect(namespace: impl Into<String>) -> Result<Self, ExecError> {
        let config = kube::Config::infer()
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Self::from_config(namespace, config, LOG_FOLLOW_READ_TIMEOUT)
    }

    /// The three clients over `config`: requests with
    /// [`KUBE_READ_TIMEOUT`], exec sessions with none, followed log reads
    /// with `log_read_timeout`.
    fn from_config(
        namespace: impl Into<String>,
        config: kube::Config,
        log_read_timeout: std::time::Duration,
    ) -> Result<Self, ExecError> {
        let client_with = |read_timeout: Option<std::time::Duration>| {
            let mut c = config.clone();
            c.read_timeout = read_timeout;
            kube::Client::try_from(c).map_err(|e| ExecError::Other(e.to_string()))
        };
        let mut executor = Self::with_client(namespace, client_with(Some(KUBE_READ_TIMEOUT))?);
        executor.stream_client = Some(client_with(None)?);
        executor.log_client = Some(client_with(Some(log_read_timeout))?);
        Ok(executor)
    }

    fn pods(&self) -> Result<Api<Pod>, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        Ok(Api::namespaced(client, &self.namespace))
    }

    /// Pods through the client with no read timeout, for exec/attach
    /// sessions.
    fn stream_pods(&self) -> Result<Api<Pod>, ExecError> {
        let client = self.stream_client.clone().ok_or(ExecError::Unavailable)?;
        Ok(Api::namespaced(client, &self.namespace))
    }

    /// [`stream_pods`](Self::stream_pods), or `pods` when there is no
    /// stream client.
    fn stream_pods_or(&self, pods: &Api<Pod>) -> Api<Pod> {
        self.stream_pods().unwrap_or_else(|_| pods.clone())
    }

    /// Start the attempt watch ([`attempt_watch`], GH 287): `wake` is told
    /// each Attempt whose step Pod's step container exited, whose phase
    /// ended, or that was deleted. `None` without a client. The task runs
    /// until aborted.
    pub fn spawn_attempt_watch(
        &self,
        wake: impl FnMut(attempt_watch::AttemptFence) + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<()>> {
        // The stream client has no read timeout; the watch bounds its own
        // reads (`WATCH_READ_BOUND`).
        let pods = self.stream_pods().ok()?;
        Some(tokio::spawn(attempt_watch::watch_attempts(pods, wake)))
    }

    /// Pods through the client for followed log reads
    /// ([`LOG_FOLLOW_READ_TIMEOUT`]).
    fn log_pods(&self) -> Result<Api<Pod>, ExecError> {
        let client = self.log_client.clone().ok_or(ExecError::Unavailable)?;
        Ok(Api::namespaced(client, &self.namespace))
    }
}

// ---------------------------------------------------------------------------
// Shared services (ADR-0058): a Run-scoped standalone Pod + a k8s Service named
// for the `{run, name}`, which opt-in Pods reach as `<name>:<port>` through a
// hosts entry + a NetworkPolicy scoping reachability to opt-in Pods.
// These builders are pure (no client), so they are unit-tested against the typed
// specs with no live cluster; the `Executor` impl creates/deletes them.
// ---------------------------------------------------------------------------

/// Treat a delete that 404s (already gone) as success — teardown is idempotent.
fn ignore_missing<T>(r: Result<T, kube::Error>) -> Result<(), ExecError> {
    match r {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(()),
        Err(e) => Err(ExecError::Other(e.to_string())),
    }
}

/// How long a kube API request may wait for the next bytes of its response
/// before it fails (git-bug afa9f07). Kubernetes ends an ordinary request
/// after 60 seconds on its side; a response that stops arriving for this
/// long will not arrive. Log tails and exec sessions do not use it.
pub const KUBE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a followed log read may wait for its next bytes before it
/// fails. A step that prints nothing for this long costs one read opened
/// again; a connection that went half-open (a node or a load balancer
/// dropped it without a reset) is noticed within this time instead of
/// never, while the step runs. kube 4.0 has no TCP keepalive setting, so
/// this read timeout is the only way to notice a dead connection.
pub const LOG_FOLLOW_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5 * 60);
